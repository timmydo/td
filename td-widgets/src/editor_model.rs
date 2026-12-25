//! Editor-owned transactions. Validation finishes before document/history
//! mutation, including global budgets and undo replay admission.

use crate::editor_error::{Error, Result};
use crate::{editor_fill as fill, editor_text as text};
use core::ops::{Bound, Range};
use td_std::collections::{BTreeMap, VecDeque};
use td_std::sync::Arc;
use td_std::{
    string::{String, ToString},
    vec::Vec,
};

pub type TabId = u64;

/// A tab at one revision, bound to the `Editor` that minted it. Its fields
/// are read-only outside this crate, so a point cannot be retargeted:
/// ```compile_fail,E0616
/// fn retarget(point: &mut td_widgets::editor_model::RevisionPoint) {
///     point.revision = 1;
/// }
/// ```
pub struct RevisionPoint {
    owner: Arc<()>,
    pub(crate) tab: TabId,
    pub(crate) revision: u64,
}

impl RevisionPoint {
    /// The tab this point names.
    pub fn tab(&self) -> TabId {
        self.tab
    }
    /// The revision this point was minted at.
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

pub(crate) const MAX_TABS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub file_bytes: usize,
    pub text_bytes: usize,
    pub tabs: usize,
    pub history_bytes: usize,
    pub transactions: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file_bytes: text::MAX_FILE_BYTES,
            text_bytes: 64 * 1024 * 1024,
            tabs: MAX_TABS,
            history_bytes: 64 * 1024 * 1024,
            transactions: 4096,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Selection {
    pub anchor: usize,
    pub caret: usize,
}

impl Selection {
    pub fn range(self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }
}

#[derive(Debug)]
struct Transaction {
    serial: u64,
    at: usize,
    removed: String,
    inserted: String,
    before: Selection,
    after: Selection,
    old_state: u64,
    new_state: u64,
}

impl Transaction {
    fn replacement(&self, redo: bool) -> &str {
        if redo {
            &self.inserted
        } else {
            &self.removed
        }
    }

    fn bytes(&self) -> usize {
        self.removed.len() + self.inserted.len()
    }
}

impl Command {
    /// Whether the command only looks at a document: what a directory
    /// listing or a read-only document admits.
    pub fn views(&self) -> bool {
        matches!(
            self,
            Command::Select(_) | Command::Move { .. } | Command::GoToLine(_) | Command::Find { .. }
        )
    }
}

#[derive(Debug)]
pub struct Document {
    directory: bool,
    /// A document shown, not edited: a host embedding the view to read
    /// an article or a message sets it, and the dispatcher then admits
    /// only selection, motion, go-to-line and find, as for a directory.
    read_only: bool,
    /// Whether filling may rewrap the text. A host holding text whose
    /// line breaks are its own, a vault entry's, clears it, and the
    /// dispatcher then refuses Fill Paragraph and turning Auto Fill on.
    fillable: bool,
    text: String,
    format: text::Format,
    newlines: usize,
    selection: Selection,
    revision: u64,
    state: u64,
    saved: Option<u64>,
    undo: VecDeque<Transaction>,
    redo: VecDeque<Transaction>,
    auto_fill: bool,
    fill_column: usize,
}

impl Document {
    pub fn directory(&self) -> bool {
        self.directory
    }
    pub fn read_only(&self) -> bool {
        self.read_only
    }
    /// Whether filling may rewrap the text.
    pub fn fillable(&self) -> bool {
        self.fillable
    }
    /// Whether the dispatcher admits only the commands a reader needs.
    pub fn viewing(&self) -> bool {
        self.directory || self.read_only
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn format(&self) -> text::Format {
        self.format
    }
    pub fn selection(&self) -> Selection {
        self.selection
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn dirty(&self) -> bool {
        self.saved != Some(self.state)
    }
    pub fn auto_fill(&self) -> bool {
        self.auto_fill
    }
    pub fn fill_column(&self) -> usize {
        self.fill_column
    }
    pub fn history_depth(&self) -> (usize, usize) {
        (self.undo.len(), self.redo.len())
    }
}

// A document's text and every transaction's text are zeroed whenever they
// are freed: a close, a discard, a reload's replacement, history eviction
// or redo truncation, a lock's clear, or the editor's own drop.
impl Drop for Document {
    fn drop(&mut self) {
        wipe(&mut self.text);
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        wipe(&mut self.removed);
        wipe(&mut self.inserted);
    }
}

/// Zeroes a string's whole buffer, spare capacity included, and leaves it
/// empty; `black_box` over the buffer keeps the stores from being elided as
/// dead before the free. Buffers the string left behind as it grew are out
/// of reach, so this is best effort, not erasure.
pub(crate) fn wipe(text: &mut String) {
    let mut bytes = core::mem::take(text).into_bytes();
    let capacity = bytes.capacity();
    bytes.clear();
    bytes.resize(capacity, 0);
    core::hint::black_box(bytes.as_slice());
}

/// Worker completion. Only directory views can authorize in-place navigation;
/// an editable document can never be replaced through this path.
pub struct Open<'a> {
    /// The directory tab navigated from, replaced in place; none opens a
    /// new tab.
    pub source: Option<RevisionPoint>,
    /// The file's bytes, or the directory's listing.
    pub bytes: &'a [u8],
    /// Whether the result is a directory view, read-only.
    pub directory: bool,
    /// Whether the path names no file yet: an empty, unsaved document.
    pub missing: bool,
    /// A tab already showing the path, switched to instead of a load.
    pub existing: Option<TabId>,
}

/// A save adapter captures this alongside bytes, then acknowledges only
/// after writing those bytes. Fields are private to prevent invented states.
#[derive(Clone, Debug)]
pub struct SavePoint {
    owner: Arc<()>,
    tab: TabId,
    state: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Motion {
    Left,
    Right,
    Home,
    End,
    WordLeft,
    WordRight,
    DocumentStart,
    DocumentEnd,
}

#[derive(Debug)]
pub enum Command {
    Select(Selection),
    Insert(String),
    /// Delete a captured clipboard range without changing the selection first.
    CutRange(Range<usize>),
    Type(char),
    Backspace,
    Delete,
    Undo,
    Redo,
    Move {
        motion: Motion,
        extend: bool,
    },
    FillParagraph,
    AutoFill(bool),
    FillColumn(usize),
    GoToLine(usize),
    Find {
        needle: String,
        backward: bool,
        wrap: bool,
    },
    ReplaceAll {
        needle: String,
        replacement: String,
    },
}

#[derive(Debug)]
pub struct Editor {
    identity: Arc<()>,
    tabs: BTreeMap<TabId, Document>,
    active: Option<TabId>,
    next_tab: u64,
    next_state: u64,
    next_transaction: u64,
    limits: Limits,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            identity: Arc::new(()),
            tabs: BTreeMap::new(),
            active: None,
            next_tab: 1,
            next_state: 1,
            next_transaction: 1,
            limits: Limits::default(),
        }
    }
}

impl Editor {
    /// Callers may lower budgets for tests or a constrained embedding.
    pub fn with_limits(limits: Limits) -> Result<Self> {
        let cap = Limits::default();
        if limits.file_bytes == 0
            || limits.file_bytes > cap.file_bytes
            || limits.text_bytes == 0
            || limits.text_bytes > cap.text_bytes
            || limits.tabs == 0
            || limits.tabs > cap.tabs
            || limits.history_bytes > cap.history_bytes
            || limits.transactions > cap.transactions
        {
            return Err(Error::InvalidArgument);
        }
        Ok(Self {
            limits,
            ..Self::default()
        })
    }

    pub fn active(&self) -> Option<TabId> {
        self.active
    }
    pub fn tabs(&self) -> impl Iterator<Item = (TabId, &Document)> {
        self.tabs.iter().map(|(&id, doc)| (id, doc))
    }
    pub fn document(&self, id: TabId) -> Result<&Document> {
        self.tabs.get(&id).ok_or(Error::MissingTab)
    }
    fn document_mut(&mut self, id: TabId) -> Result<&mut Document> {
        self.tabs.get_mut(&id).ok_or(Error::MissingTab)
    }
    pub fn total_text_bytes(&self) -> usize {
        self.tabs.values().map(|doc| doc.text.len()).sum()
    }
    pub fn history_usage(&self) -> (usize, usize) {
        self.tabs
            .values()
            .flat_map(|doc| doc.undo.iter().chain(doc.redo.iter()))
            .fold((0, 0), |(bytes, count), tx| (bytes + tx.bytes(), count + 1))
    }

    pub fn new_tab(&mut self) -> Result<TabId> {
        self.add(
            text::Decoded {
                text: String::new(),
                format: text::Format::default(),
            },
            true,
        )
    }
    pub fn load_bytes(&mut self, bytes: &[u8]) -> Result<TabId> {
        if bytes.len() > self.limits.file_bytes {
            return Err(Error::Limit);
        }
        self.add(text::decode(bytes)?, true)
    }
    pub(crate) fn missing_file(&mut self) -> Result<TabId> {
        self.add(text::decode(b"")?, false)
    }
    fn add(&mut self, decoded: text::Decoded, saved: bool) -> Result<TabId> {
        if self.tabs.len() >= self.limits.tabs
            || self.total_text_bytes() + decoded.text.len() > self.limits.text_bytes
        {
            return Err(Error::Limit);
        }
        let next_tab = self.next_tab.checked_add(1).ok_or(Error::Exhausted)?;
        let next_state = self.next_state.checked_add(1).ok_or(Error::Exhausted)?;
        let id = self.next_tab;
        let state = self.next_state;
        let newlines = decoded.text.bytes().filter(|&b| b == b'\n').count();
        self.tabs.insert(
            id,
            Document {
                directory: false,
                read_only: false,
                fillable: true,
                text: decoded.text,
                format: decoded.format,
                newlines,
                selection: Selection::default(),
                revision: 0,
                state,
                saved: saved.then_some(state),
                undo: VecDeque::new(),
                redo: VecDeque::new(),
                auto_fill: false,
                fill_column: 72,
            },
        );
        self.next_tab = next_tab;
        self.next_state = next_state;
        self.active = Some(id);
        Ok(id)
    }

    pub fn select_tab(&mut self, id: TabId) -> Result<()> {
        self.document(id)?;
        self.active = Some(id);
        Ok(())
    }
    pub fn next_tab(&mut self, backward: bool) -> Result<()> {
        let active = self.active.ok_or(Error::MissingTab)?;
        let id = if backward {
            self.tabs
                .range(..active)
                .next_back()
                .or_else(|| self.tabs.iter().next_back())
        } else {
            self.tabs
                .range((
                    core::ops::Bound::Excluded(active),
                    core::ops::Bound::Unbounded,
                ))
                .next()
                .or_else(|| self.tabs.iter().next())
        }
        .map(|(&id, _)| id)
        .ok_or(Error::MissingTab)?;
        self.select_tab(id)
    }

    /// Direct dirty close is refused. The dialog adapter owns explicit discard;
    /// there is deliberately no bool that lets a replay caller skip consent.
    /// A lock's `Event::Clear` is the one permitless discard, and it closes
    /// every document at once.
    pub fn close_tab(&mut self, id: TabId, revision: u64) -> Result<()> {
        let doc = self.checked(id, revision)?;
        if doc.dirty() {
            return Err(Error::Dirty);
        }
        self.remove_tab(id);
        Ok(())
    }

    /// A point binding this editor, `tab` and `revision`, refused unless
    /// the tab is at that revision now.
    pub fn revision_point(&self, tab: TabId, revision: u64) -> Result<RevisionPoint> {
        self.checked(tab, revision)?;
        Ok(RevisionPoint {
            owner: self.identity.clone(),
            tab,
            revision,
        })
    }

    /// Whether `point` was minted by this editor and its tab is still at
    /// its revision.
    pub fn check_revision(&self, point: &RevisionPoint) -> Result<()> {
        if !Arc::ptr_eq(&self.identity, &point.owner) {
            return Err(Error::InvalidArgument);
        }
        self.checked(point.tab, point.revision)?;
        Ok(())
    }

    pub(crate) fn discard_tab(&mut self, point: RevisionPoint) -> Result<()> {
        self.check_revision(&point)?;
        self.remove_tab(point.tab);
        Ok(())
    }

    pub(crate) fn reload_bytes(
        &mut self,
        point: RevisionPoint,
        bytes: &[u8],
        missing: bool,
    ) -> Result<()> {
        self.check_revision(&point)?;
        if bytes.len() > self.limits.file_bytes {
            return Err(Error::Limit);
        }
        if missing && !bytes.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let decoded = text::decode(bytes)?;
        let old = self.document(point.tab)?;
        if self.total_text_bytes() - old.text.len() + decoded.text.len() > self.limits.text_bytes {
            return Err(Error::Limit);
        }
        let revision = old.revision.checked_add(1).ok_or(Error::Exhausted)?;
        let next_state = self.next_state.checked_add(1).ok_or(Error::Exhausted)?;
        let state = self.next_state;
        let newlines = decoded.text.bytes().filter(|&b| b == b'\n').count();
        let replacement = Document {
            directory: false,
            read_only: old.read_only,
            fillable: old.fillable,
            text: decoded.text,
            format: decoded.format,
            newlines,
            selection: Selection::default(),
            revision,
            state,
            saved: (!missing).then_some(state),
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            auto_fill: old.auto_fill,
            fill_column: old.fill_column,
        };
        *self.document_mut(point.tab)? = replacement;
        self.next_state = next_state;
        Ok(())
    }

    /// Closing the active tab shows the one after it, else the one before.
    fn remove_tab(&mut self, id: TabId) {
        self.tabs.remove(&id);
        if self.active == Some(id) {
            let after = (Bound::Excluded(id), Bound::Unbounded);
            self.active = self
                .tabs
                .range(after)
                .next()
                .or_else(|| self.tabs.range(..id).next_back())
                .map(|(&next, _)| next);
        }
    }

    pub(crate) fn open(&mut self, open: Open<'_>) -> Result<TabId> {
        if let Some(point) = &open.source {
            self.check_revision(point)?;
            if !self.document(point.tab)?.directory {
                return Err(Error::InvalidArgument);
            }
        }
        if let Some(existing) = open.existing {
            self.document(existing)?;
            if let Some(point) = open.source {
                if point.tab == existing {
                    return Err(Error::InvalidArgument);
                }
                self.remove_tab(point.tab);
            }
            self.active = Some(existing);
            return Ok(existing);
        }
        let tab = if let Some(point) = open.source {
            let tab = point.tab;
            self.reload_bytes(point, open.bytes, open.missing)?;
            self.active = Some(tab);
            tab
        } else if open.missing {
            self.missing_file()?
        } else {
            self.load_bytes(open.bytes)?
        };
        self.document_mut(tab)?.directory = open.directory;
        Ok(tab)
    }

    /// Marks a document read-only, or editable again; its text, history
    /// and selection are untouched.
    pub fn set_read_only(&mut self, id: TabId, read_only: bool) -> Result<()> {
        self.document_mut(id)?.read_only = read_only;
        Ok(())
    }

    /// Lets filling rewrap a document, or not; clearing it also turns Auto
    /// Fill off. Its text, history and selection are untouched.
    pub fn set_fillable(&mut self, id: TabId, fillable: bool) -> Result<()> {
        let doc = self.document_mut(id)?;
        doc.fillable = fillable;
        doc.auto_fill &= fillable;
        Ok(())
    }

    /// Forgets every document; dropping each zeroes its text and history
    /// as far as their buffers reach. Tab IDs keep counting, and the editor
    /// takes a new identity, so every `RevisionPoint` minted before is
    /// stale.
    pub(crate) fn clear(&mut self) {
        self.tabs.clear();
        self.active = None;
        self.identity = Arc::new(());
    }

    pub fn save_snapshot(&self, id: TabId) -> Result<(SavePoint, Vec<u8>)> {
        let doc = self.document(id)?;
        if doc.directory {
            return Err(Error::Unavailable);
        }
        Ok((
            SavePoint {
                owner: self.identity.clone(),
                tab: id,
                state: doc.state,
            },
            text::encode(&doc.text, doc.format)?,
        ))
    }
    pub fn acknowledge_saved(&mut self, point: SavePoint) -> Result<()> {
        if !Arc::ptr_eq(&self.identity, &point.owner) {
            return Err(Error::InvalidArgument);
        }
        self.document_mut(point.tab)?.saved = Some(point.state);
        Ok(())
    }

    /// No state of this document is known to be what is on disk.
    pub fn forget_saved(&mut self, id: TabId) -> Result<()> {
        self.document_mut(id)?.saved = None;
        Ok(())
    }

    fn checked(&self, id: TabId, revision: u64) -> Result<&Document> {
        let doc = self.document(id)?;
        if doc.revision != revision {
            return Err(Error::StaleRevision);
        }
        Ok(doc)
    }

    pub fn dispatch(&mut self, id: TabId, revision: u64, command: Command) -> Result<()> {
        let doc = self.checked(id, revision)?;
        if doc.viewing() && !command.views() {
            return Err(Error::Unavailable);
        }
        if !doc.fillable && matches!(command, Command::FillParagraph | Command::AutoFill(true)) {
            return Err(Error::Unavailable);
        }
        match command {
            Command::Select(selection) => {
                if !doc.text.is_char_boundary(selection.anchor)
                    || !doc.text.is_char_boundary(selection.caret)
                {
                    return Err(Error::InvalidPosition);
                }
                self.document_mut(id)?.selection = selection;
            }
            Command::Insert(value) => {
                let insert = text::insertion(&value)?;
                let range = doc.selection.range();
                let at = range.start + insert.len();
                self.edit(
                    id,
                    fill::Edit {
                        range,
                        insert,
                        anchor: at,
                        caret: at,
                    },
                )?;
            }
            Command::CutRange(range) => {
                if range.start > range.end {
                    return Err(Error::InvalidPosition);
                }
                if range.is_empty() {
                    return Err(Error::InvalidArgument);
                }
                let at = range.start;
                self.edit(
                    id,
                    fill::Edit {
                        range,
                        insert: String::new(),
                        anchor: at,
                        caret: at,
                    },
                )?;
            }
            Command::Type(scalar) => {
                if doc.auto_fill && matches!(scalar, ' ' | '\t') {
                    let edit =
                        fill::auto_fill(&doc.text, doc.selection.range(), scalar, doc.fill_column)?;
                    self.edit(id, edit)?;
                } else {
                    self.dispatch(id, revision, Command::Insert(scalar.to_string()))?;
                }
            }
            Command::Backspace | Command::Delete => {
                let mut range = doc.selection.range();
                if range.is_empty() {
                    if matches!(command, Command::Backspace) {
                        range.start = previous(&doc.text, range.start)?;
                    } else {
                        range.end = following(&doc.text, range.end)?;
                    }
                }
                let at = range.start;
                self.edit(
                    id,
                    fill::Edit {
                        range,
                        insert: String::new(),
                        anchor: at,
                        caret: at,
                    },
                )?;
            }
            Command::Undo => self.replay_history(id, false)?,
            Command::Redo => self.replay_history(id, true)?,
            Command::Move { motion, extend } => {
                let caret = if !extend && !doc.selection.range().is_empty() {
                    match motion {
                        Motion::Left => doc.selection.range().start,
                        Motion::Right => doc.selection.range().end,
                        _ => destination(&doc.text, doc.selection.caret, motion)?,
                    }
                } else {
                    destination(&doc.text, doc.selection.caret, motion)?
                };
                let anchor = if extend { doc.selection.anchor } else { caret };
                self.document_mut(id)?.selection = Selection { anchor, caret };
            }
            Command::FillParagraph => {
                let edit = fill::paragraph(
                    &doc.text,
                    doc.selection.anchor,
                    doc.selection.caret,
                    doc.fill_column,
                )?;
                self.edit(id, edit)?;
            }
            Command::AutoFill(enabled) => self.document_mut(id)?.auto_fill = enabled,
            Command::FillColumn(column) => {
                if !(20..=240).contains(&column) {
                    return Err(Error::InvalidArgument);
                }
                self.document_mut(id)?.fill_column = column;
            }
            Command::GoToLine(line) => {
                let caret = if line == 1 {
                    0
                } else {
                    let index = line.checked_sub(2).ok_or(Error::InvalidArgument)?;
                    doc.text
                        .match_indices('\n')
                        .nth(index)
                        .map(|(at, _)| at + 1)
                        .ok_or(Error::InvalidPosition)?
                };
                self.document_mut(id)?.selection = Selection {
                    anchor: caret,
                    caret,
                };
            }
            Command::Find {
                needle,
                backward,
                wrap,
            } => {
                if needle.is_empty() || needle.len() > self.limits.file_bytes {
                    return Err(Error::InvalidArgument);
                }
                let range = doc.selection.range();
                let matched = if backward {
                    doc.text
                        .get(..range.start)
                        .and_then(|s| s.rfind(&needle))
                        .or_else(|| wrap.then(|| doc.text.rfind(&needle)).flatten())
                } else {
                    doc.text
                        .get(range.end..)
                        .and_then(|s| s.find(&needle))
                        .map(|n| range.end + n)
                        .or_else(|| wrap.then(|| doc.text.find(&needle)).flatten())
                };
                let at = matched.ok_or(Error::Unavailable)?;
                self.document_mut(id)?.selection = Selection {
                    anchor: at,
                    caret: at + needle.len(),
                };
            }
            Command::ReplaceAll {
                needle,
                replacement,
            } => {
                if needle.is_empty() || needle.len() > self.limits.file_bytes {
                    return Err(Error::InvalidArgument);
                }
                let replacement = text::insertion(&replacement)?;
                let count = doc.text.matches(&needle).count();
                if count == 0 {
                    return Ok(());
                }
                let size = doc
                    .text
                    .len()
                    .checked_sub(count * needle.len())
                    .and_then(|n| {
                        count
                            .checked_mul(replacement.len())
                            .and_then(|extra| n.checked_add(extra))
                    })
                    .ok_or(Error::Limit)?;
                if size > self.limits.file_bytes {
                    return Err(Error::Limit);
                }
                let insert = doc.text.replace(&needle, &replacement);
                let caret = insert.len();
                self.edit(
                    id,
                    fill::Edit {
                        range: 0..doc.text.len(),
                        insert,
                        anchor: caret,
                        caret,
                    },
                )?;
            }
        }
        Ok(())
    }

    fn admission(&self, id: TabId, range: Range<usize>, insert: &str) -> Result<usize> {
        let doc = self.document(id)?;
        let removed = doc.text.get(range.clone()).ok_or(Error::InvalidPosition)?;
        let len = doc.text.len() - removed.len() + insert.len();
        let newlines = doc.newlines - removed.bytes().filter(|&b| b == b'\n').count()
            + insert.bytes().filter(|&b| b == b'\n').count();
        let size = text::encoded_len(len, newlines, doc.format)?;
        if size > self.limits.file_bytes
            || self.total_text_bytes() - doc.text.len() + len > self.limits.text_bytes
        {
            return Err(Error::Limit);
        }
        let first = if range.start != 0 {
            doc.text.chars().next()
        } else {
            insert
                .chars()
                .next()
                .or_else(|| doc.text.get(range.end..).and_then(|s| s.chars().next()))
        };
        if first == Some('\u{feff}') {
            return Err(Error::InvalidText);
        }
        Ok(newlines)
    }

    fn edit(&mut self, id: TabId, edit: fill::Edit) -> Result<()> {
        let newlines = self.admission(id, edit.range.clone(), &edit.insert)?;
        let doc = self.document(id)?;
        let removed = doc
            .text
            .get(edit.range.clone())
            .ok_or(Error::InvalidPosition)?;
        for point in [edit.anchor, edit.caret] {
            if !result_boundary(&doc.text, edit.range.clone(), &edit.insert, point) {
                return Err(Error::InvalidPosition);
            }
        }
        if removed == edit.insert {
            self.document_mut(id)?.selection = Selection {
                anchor: edit.anchor,
                caret: edit.caret,
            };
            return Ok(());
        }
        // Keep a single replacement span, but do not charge unchanged ends
        // of a paragraph or Replace All result to the undo budget.
        let prefix: usize = removed
            .chars()
            .zip(edit.insert.chars())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum();
        let old_tail = removed.get(prefix..).ok_or(Error::InvalidPosition)?;
        let new_tail = edit.insert.get(prefix..).ok_or(Error::InvalidPosition)?;
        let suffix: usize = old_tail
            .chars()
            .rev()
            .zip(new_tail.chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum();
        let removed = removed
            .get(prefix..removed.len() - suffix)
            .ok_or(Error::InvalidPosition)?;
        let inserted = edit
            .insert
            .get(prefix..edit.insert.len() - suffix)
            .ok_or(Error::InvalidPosition)?
            .to_string();
        let range = (edit.range.start + prefix)..(edit.range.end - suffix);
        let revision = doc.revision.checked_add(1).ok_or(Error::Exhausted)?;
        let next_state = self.next_state.checked_add(1).ok_or(Error::Exhausted)?;
        let next_transaction = self
            .next_transaction
            .checked_add(1)
            .ok_or(Error::Exhausted)?;
        let tx = Transaction {
            serial: self.next_transaction,
            at: range.start,
            removed: removed.to_string(),
            inserted,
            before: doc.selection,
            after: Selection {
                anchor: edit.anchor,
                caret: edit.caret,
            },
            old_state: doc.state,
            new_state: self.next_state,
        };
        let doc = self.document_mut(id)?;
        // Only the validated replacement range reaches String::replace_range.
        doc.text.replace_range(range, &tx.inserted);
        doc.newlines = newlines;
        doc.selection = tx.after;
        doc.revision = revision;
        doc.state = tx.new_state;
        doc.redo.clear();
        doc.undo.push_back(tx);
        self.next_state = next_state;
        self.next_transaction = next_transaction;
        self.trim_history();
        Ok(())
    }

    fn trim_history(&mut self) {
        loop {
            let (bytes, count) = self.history_usage();
            if bytes <= self.limits.history_bytes && count <= self.limits.transactions {
                break;
            }
            let oldest = self
                .tabs
                .iter()
                .filter_map(|(&id, doc)| {
                    doc.undo
                        .front()
                        .into_iter()
                        .chain(doc.redo.back())
                        .map(|tx| (tx.serial, id))
                        .min()
                })
                .min();
            let Some((serial, id)) = oldest else {
                break;
            };
            let Some(doc) = self.tabs.get_mut(&id) else {
                break;
            };
            if doc.undo.front().is_some_and(|tx| tx.serial == serial) {
                doc.undo.pop_front();
            } else {
                // Removing the next redo step invalidates its later steps.
                doc.redo.clear();
            }
        }
    }

    fn replay_history(&mut self, id: TabId, redo: bool) -> Result<()> {
        let doc = self.document(id)?;
        let Some(tx) = (if redo { &doc.redo } else { &doc.undo }).back() else {
            return Ok(());
        };
        let remove = if redo { &tx.removed } else { &tx.inserted };
        let range = tx.at..(tx.at + remove.len());
        if doc.text.get(range.clone()) != Some(remove.as_str()) {
            return Err(Error::InvalidPosition);
        }
        let newlines = self.admission(id, range.clone(), tx.replacement(redo))?;
        let revision = doc.revision.checked_add(1).ok_or(Error::Exhausted)?;
        let doc = self.document_mut(id)?;
        let (source, destination) = if redo {
            (&mut doc.redo, &mut doc.undo)
        } else {
            (&mut doc.undo, &mut doc.redo)
        };
        // Keep the step on its original stack until admission succeeds.
        let tx = source.pop_back().ok_or(Error::InvalidPosition)?;
        doc.text.replace_range(range, tx.replacement(redo));
        doc.selection = if redo { tx.after } else { tx.before };
        doc.state = if redo { tx.new_state } else { tx.old_state };
        doc.newlines = newlines;
        doc.revision = revision;
        destination.push_back(tx);
        Ok(())
    }
}

fn result_boundary(text: &str, range: Range<usize>, insert: &str, point: usize) -> bool {
    if point <= range.start {
        return text.is_char_boundary(point);
    }
    let new_end = range.start + insert.len();
    if point < new_end {
        return insert.is_char_boundary(point - range.start);
    }
    range
        .end
        .checked_add(point - new_end)
        .is_some_and(|old| text.is_char_boundary(old))
}

fn previous(text: &str, at: usize) -> Result<usize> {
    Ok(text
        .get(..at)
        .ok_or(Error::InvalidPosition)?
        .char_indices()
        .next_back()
        .map_or(0, |(at, _)| at))
}
fn following(text: &str, at: usize) -> Result<usize> {
    Ok(text
        .get(at..)
        .ok_or(Error::InvalidPosition)?
        .chars()
        .next()
        .map_or(at, |c| at + c.len_utf8()))
}
fn destination(text: &str, at: usize, motion: Motion) -> Result<usize> {
    match motion {
        Motion::Left => previous(text, at),
        Motion::Right => following(text, at),
        Motion::Home => Ok(text::line(text, at)?.start),
        Motion::End => Ok(text::line(text, at)?.end),
        Motion::DocumentStart => Ok(0),
        Motion::DocumentEnd => Ok(text.len()),
        Motion::WordLeft => {
            let mut pos = at;
            let mut word = false;
            for (index, c) in text
                .get(..at)
                .ok_or(Error::InvalidPosition)?
                .char_indices()
                .rev()
            {
                if word && !c.is_alphanumeric() {
                    break;
                }
                word |= c.is_alphanumeric();
                pos = index;
            }
            Ok(pos)
        }
        Motion::WordRight => {
            let mut pos = at;
            let mut word = false;
            for (index, c) in text.get(at..).ok_or(Error::InvalidPosition)?.char_indices() {
                if word && !c.is_alphanumeric() {
                    break;
                }
                word |= c.is_alphanumeric();
                pos = at + index + c.len_utf8();
            }
            Ok(pos)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn closing_the_active_tab_shows_its_neighbour() {
        let mut editor = Editor::default();
        let [first, second, third, last] = [(); 4].map(|()| editor.new_tab().unwrap());
        let mut close = |tab: TabId| {
            editor.close_tab(tab, 0).unwrap();
            editor.active()
        };
        // The last tab, active as it was opened last, has none after it.
        assert_eq!(close(last), Some(third));
        // Another than the active one leaves that where it is.
        assert_eq!(close(first), Some(third));
        assert_eq!(close(third), Some(second));
        let next = editor.new_tab().unwrap();
        editor.select_tab(second).unwrap();
        editor.close_tab(second, 0).unwrap();
        assert_eq!(editor.active(), Some(next));
        editor.close_tab(next, 0).unwrap();
        assert_eq!(editor.active(), None);
    }

    #[test]
    fn admitted_reload_preserves_identity_preferences_and_other_tabs() {
        let mut editor = Editor::default();
        let tab = editor.load_bytes(b"old").unwrap();
        editor
            .dispatch(tab, 0, Command::Insert("edit".into()))
            .unwrap();
        editor.dispatch(tab, 1, Command::AutoFill(true)).unwrap();
        editor.dispatch(tab, 1, Command::FillColumn(40)).unwrap();
        let (old_save, _) = editor.save_snapshot(tab).unwrap();
        let other = editor.load_bytes(b"other").unwrap();
        let point = editor.revision_point(tab, 1).unwrap();
        editor
            .reload_bytes(point, b"\xef\xbb\xbfnew\r\n", false)
            .unwrap();
        assert_eq!(editor.active(), Some(other));
        assert_eq!(editor.document(other).unwrap().text(), "other");
        let doc = editor.document(tab).unwrap();
        assert_eq!(doc.text(), "new\n");
        assert_eq!(doc.revision(), 2);
        assert_eq!(doc.selection(), Selection::default());
        assert_eq!(doc.history_depth(), (0, 0));
        assert!(doc.auto_fill() && doc.fill_column() == 40 && !doc.dirty());
        assert_eq!(editor.save_snapshot(tab).unwrap().1, b"\xef\xbb\xbfnew\r\n");
        editor.acknowledge_saved(old_save).unwrap();
        assert!(editor.document(tab).unwrap().dirty());
        let point = editor.revision_point(tab, 2).unwrap();
        editor.reload_bytes(point, b"", true).unwrap();
        let doc = editor.document(tab).unwrap();
        assert!(doc.text().is_empty() && doc.dirty());
        assert_eq!(doc.revision(), 3);
        assert_eq!(doc.format(), text::Format::default());
    }

    #[test]
    fn a_reload_keeps_the_read_only_mark() {
        let mut editor = Editor::default();
        let tab = editor.load_bytes(b"old").unwrap();
        editor.set_read_only(tab, true).unwrap();
        let point = editor.revision_point(tab, 0).unwrap();
        editor.reload_bytes(point, b"new", false).unwrap();
        assert!(editor.document(tab).unwrap().read_only());
        assert_eq!(
            editor.dispatch(tab, 1, Command::Type('x')),
            Err(Error::Unavailable)
        );
        editor.set_read_only(tab, false).unwrap();
        editor.dispatch(tab, 1, Command::Type('x')).unwrap();
        assert_eq!(editor.document(tab).unwrap().text(), "xnew");
        assert_eq!(editor.set_read_only(99, true), Err(Error::MissingTab));
    }

    #[test]
    fn failed_reload_is_atomic_for_text_limits_identity_and_counter_exhaustion() {
        let mut editor = Editor::with_limits(Limits {
            text_bytes: 5,
            file_bytes: 8,
            ..Limits::default()
        })
        .unwrap();
        let tab = editor.load_bytes(b"old").unwrap();
        editor.load_bytes(b"xy").unwrap();
        for (bytes, missing, error) in [
            (b"four".as_slice(), false, Error::Limit),
            (b"123456789", false, Error::Limit),
            (b"x", true, Error::InvalidArgument),
        ] {
            let before = format!("{editor:?}");
            let point = editor.revision_point(tab, 0).unwrap();
            assert_eq!(editor.reload_bytes(point, bytes, missing), Err(error));
            assert_eq!(format!("{editor:?}"), before);
        }
        let before = format!("{editor:?}");
        let point = editor.revision_point(tab, 0).unwrap();
        assert!(editor.reload_bytes(point, b"\xff", false).is_err());
        assert_eq!(format!("{editor:?}"), before);
        let mut foreign = Editor::default();
        foreign.new_tab().unwrap();
        let point = foreign.revision_point(tab, 0).unwrap();
        assert_eq!(
            editor.reload_bytes(point, b"new", false),
            Err(Error::InvalidArgument)
        );
        assert_eq!(format!("{editor:?}"), before);
        let stale = editor.revision_point(tab, 0).unwrap();
        editor.document_mut(tab).unwrap().revision = 1;
        let before = format!("{editor:?}");
        assert_eq!(
            editor.reload_bytes(stale, b"new", false),
            Err(Error::StaleRevision)
        );
        assert_eq!(format!("{editor:?}"), before);
        for state_exhaustion in [true, false] {
            if state_exhaustion {
                editor.next_state = u64::MAX;
            } else {
                editor.next_state = 3;
                editor.document_mut(tab).unwrap().revision = u64::MAX;
            }
            let before = format!("{editor:?}");
            let point = editor
                .revision_point(tab, editor.document(tab).unwrap().revision())
                .unwrap();
            assert_eq!(
                editor.reload_bytes(point, b"new", false),
                Err(Error::Exhausted)
            );
            assert_eq!(format!("{editor:?}"), before);
        }
    }
}
