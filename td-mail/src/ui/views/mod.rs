//! The client's views, and the scene each shows.
//!
//! A view keeps its state, its keys and its backend traffic, and describes
//! what it shows as a `Scene`: the window's title, an action bar whose
//! labels stand for keys, an optional text entry, a body that is a list of
//! rows, a text or a draft to edit, and the status row. The session
//! (`super`) lays the scene out with the toolkit's widgets and its editor
//! document pane, and hands the view its keys, a press on a row and the
//! wheel's travel over a list; scrolling a text is the pane's, which a
//! view asks for with `ViewAction::Scroll`. A draft's pane takes every
//! chord, and what it asks of its host (a save, a close) reaches the view
//! through `View::request`, with the draft in hand.

pub mod compose;
pub mod drafts;
pub mod email_list;
pub mod email_view;
pub mod mailbox_list;
pub mod retention_preview;
pub mod rules_preview;
pub mod thread_view;
pub mod unified_inbox;

/// Maximum background refresh prefix of a message list, or one configured
/// page if larger. Keep deep pages stable while the reader is using them.
const REFRESH_MAX: u32 = 1000;

use super::input::Key;
use crate::backend::{BackendResponse, PictureUnavailable};
use std::borrow::Cow;
use std::sync::OnceLock;
use std::time::SystemTime;
use td_civil::Zone;

/// Replies reach every view on an account, including views opened after
/// the sender closed. Only the sender may consume a mutation's answer.
fn next_write_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A message in the deleted folder is deleted for good after this
/// question, since nothing brings it back.
const DESTROY_ASK: &str = "Delete this message for good? | y:delete n/Esc:keep it";
const DESTROY_LABELS: &[&str] = &["Delete for good", "Keep"];
const DESTROY_KEYS: &[Key] = &[Key::Char('y'), Key::Escape];
const DESTROY_ELSEWHERE: &str = "Only messages in the deleted folder can be deleted for good";
/// The row chosen is no longer the message the question was about.
const DESTROY_CHANGED: &str = "Nothing was deleted: the list changed while it was asked";

/// The id of the folder the settings name `folder`, if the message is in it.
fn held_folder<'a>(
    email: &'a crate::jmap::types::Email,
    folder: &str,
    mailboxes: &[crate::jmap::types::Mailbox],
) -> Option<&'a str> {
    let held = |id: &str| {
        let entry = email.mailbox_ids.get_key_value(id);
        entry.map(|(id, _)| id.as_str())
    };
    mailboxes
        .iter()
        .filter(|mailbox| mailbox.name.eq_ignore_ascii_case(folder))
        .find_map(|mailbox| held(&mailbox.id))
        .or_else(|| crate::rules::resolve_mailbox_id(folder, mailboxes).and_then(|id| held(&id)))
}

/// What `key` answers a question that deletes: yes, no, or nothing yet,
/// for a key meant for something else.
fn deletes(key: Key) -> Option<bool> {
    match key {
        Key::Char('y' | 'Y') => Some(true),
        Key::Escape | Key::Enter | Key::Char('n' | 'N' | 'q') => Some(false),
        _ => None,
    }
}

fn mutation_label(action: &crate::backend::EmailMutationAction) -> &'static str {
    use crate::backend::EmailMutationAction::*;
    match action {
        MarkRead => "Mark read",
        MarkUnread => "Mark unread",
        SetFlagged(_) => "Flag update",
        Move => "Move",
        Destroy => "Delete for good",
    }
}

enum PendingWriteOp {
    Flag {
        email_id: String,
        old_flagged: bool,
    },
    Seen {
        email_id: String,
        old_seen: bool,
    },
    Move {
        email: Box<crate::jmap::types::Email>,
        from_index: usize,
    },
}

impl PendingWriteOp {
    fn take(
        writes: &mut std::collections::HashMap<u64, Self>,
        op_id: u64,
        id: &str,
    ) -> Option<Self> {
        let expected = match writes.get(&op_id)? {
            Self::Flag { email_id, .. } | Self::Seen { email_id, .. } => email_id,
            Self::Move { email, .. } => &email.id,
        };
        if expected != id {
            return None;
        }
        writes.remove(&op_id)
    }
}

/// The system zone, read once. `td_civil_std::local_zone` opens and parses `/etc/localtime`,
/// and this is called from a render path. Tests run in UTC on any host.
fn zone() -> &'static Zone {
    static ZONE: OnceLock<Zone> = OnceLock::new();
    ZONE.get_or_init(|| {
        if cfg!(test) {
            return Zone::utc();
        }
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut scratch =
            td_alloc::filled_vec(&admission, td_civil::tzif::MAX_BYTES, 0).unwrap_or_default();
        td_civil_std::local_zone(&mut scratch)
    })
}

fn local_civil(time: SystemTime) -> td_civil::Civil {
    let duration = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    zone().to_local(secs).0
}

/// The server's `stamp`, which is in UTC, in `zone` as `form` writes it;
/// one that is no time is shown as it came.
fn stamp_in<'a>(zone: &Zone, stamp: &'a str, form: fn(&td_civil::Civil) -> String) -> Cow<'a, str> {
    match td_civil::parse_rfc3339(stamp) {
        Some(unix) => Cow::Owned(form(&zone.to_local(unix).0)),
        None => Cow::Borrowed(stamp),
    }
}

/// The local day a message arrived on; empty when the server gave none.
fn received_day(email: &crate::jmap::types::Email) -> Cow<'_, str> {
    let stamp = email.received_at.as_deref().unwrap_or_default();
    stamp_in(zone(), stamp, td_civil::format_ymd)
}

/// The local date and time of the server's `stamp`.
fn local_stamp(stamp: &str) -> Cow<'_, str> {
    stamp_in(zone(), stamp, td_civil::format_ymd_hms)
}

pub fn format_system_time(time: SystemTime) -> String {
    td_civil::format_hms(&local_civil(time))
}

/// The local date and time of `time`.
pub fn format_system_date_time(time: SystemTime) -> String {
    td_civil::format_ymd_hms(&local_civil(time))
}

/// One row of a list: its label, the note at its right, and whether it is
/// marked (unread, or otherwise wanting the eye).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    pub meta: String,
    pub marked: bool,
}

/// A text entry above the body: what is typed, and what the empty field
/// says. The caret is at the text's end.
pub struct Entry<'a> {
    pub placeholder: &'static str,
    pub text: &'a str,
}

/// What fills the body of the window.
pub enum Body<'a> {
    /// `total` rows, `row(index)` naming each, the cursor on `selected`.
    List {
        total: usize,
        selected: usize,
        row: Box<dyn Fn(usize) -> Row + 'a>,
    },
    /// A text in the read-only document pane: `text(columns)` wrapped for
    /// the pane's columns, reloaded only when `key` or the columns change.
    Text {
        key: String,
        text: Box<dyn Fn(usize) -> String + 'a>,
    },
    /// A message's HTML as a styled page (`ui::page`), which the view
    /// lays out itself (`View::lay_out_page`) in the body the frame
    /// gives it.
    Page,
    /// A draft in the editable pane: `text()` loaded once for `key`, and
    /// then the pane's, edited in place. While `focused`, every chord
    /// is the pane's; the view's keys are then the bar's labels.
    Edit {
        key: String,
        text: Box<dyn Fn() -> String + 'a>,
        focused: bool,
    },
}

impl Body<'static> {
    /// A message in the pane: a loading note, an error, an empty list's
    /// word.
    pub fn message(text: String) -> Self {
        let key = format!("message:{text}");
        Body::Text {
            key,
            text: Box::new(move |columns| wrap_text(&text, columns)),
        }
    }
}

/// What a view shows this frame.
pub struct Scene<'a> {
    pub title: String,
    /// The action bar's labels, and the key each stands for, in order.
    pub labels: &'static [&'static str],
    pub keys: &'static [Key],
    pub entry: Option<Entry<'a>>,
    pub body: Body<'a>,
    pub status: Cow<'a, str>,
}

/// How a view moves the pane its text is shown in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    Lines(isize),
    Pages(isize),
    /// One of the pane's own chords: an arrow, Home or End move its caret
    /// and the view follows.
    Chord(&'static str),
}

/// The reading keys over a text body: j, k and the wheel a line, Space
/// and the page keys a page, the arrows, Home and End the pane's own.
pub fn text_scroll(key: Key) -> Option<Scroll> {
    Some(match key {
        Key::Char('j') | Key::ScrollDown => Scroll::Lines(1),
        Key::Char('k') | Key::ScrollUp => Scroll::Lines(-1),
        Key::PageDown | Key::Char(' ') => Scroll::Pages(1),
        Key::PageUp => Scroll::Pages(-1),
        Key::Up => Scroll::Chord("Up"),
        Key::Down => Scroll::Chord("Down"),
        Key::Home => Scroll::Chord("Home"),
        Key::End => Scroll::Chord("End"),
        _ => return None,
    })
}

pub enum ViewAction {
    Continue,
    Push(Box<dyn View>),
    /// Push a view bound to the account at this place in the session's
    /// accounts, as a message the unified inbox opens is.
    PushFor(usize, Box<dyn View>),
    Pop,
    Quit,
    /// Retain the draft and edit it in the pane.
    Compose(crate::compose::ComposeDraft),
    /// Ask for the shown account's connection again, and fetch its
    /// folders once it is decided.
    Reconnect,
    /// Write the server and address the setup form was given into the
    /// configuration for the placeholder account, and open it again.
    SetUpAccount {
        account: String,
        server: String,
        username: String,
    },
    Scroll(Scroll),
    /// A request of the pane's kind, served as the pane's own are: the
    /// session answers the clipboard's, and hands the view the rest
    /// through `View::request`.
    Request(&'static str),
    /// Open the finder over the body for a file to attach to the view's
    /// draft; what is chosen, or that nothing was, reaches the view
    /// through `View::attach`.
    ChooseAttachment,
    /// List the retained drafts and the sent ones beside them.
    Drafts,
    /// Open the window's key list, as `?` asks.
    ShowKeys,
}

pub trait View {
    /// What the view shows.
    fn scene(&self) -> Scene<'_>;
    /// A key, a press on a row or the wheel's travel; `page` is the rows
    /// the body shows, which the page keys move by.
    fn handle_key_in(&mut self, admission: &td_alloc::Alloc, key: Key, page: usize) -> ViewAction;
    #[cfg(test)]
    fn handle_key(&mut self, key: Key, page: usize) -> ViewAction {
        let admission = td_alloc::Alloc::UNLIMITED;
        self.handle_key_in(&admission, key, page)
    }
    /// A key list also names the underlying view during a modal picker.
    /// Only advertise the view when those keys actually reach it.
    fn desktop_view(&self) -> Option<&'static str> {
        self.keys().map(|table| table.id)
    }
    fn desktop_row_available(&self) -> bool {
        false
    }
    fn desktop_filter(&mut self, _query: String) -> bool {
        false
    }

    /// The view's keys, which the key list shows first.
    fn keys(&self) -> Option<&'static crate::keybindings::Table> {
        None
    }
    /// A request the pane raised from a chord, or a bar label stood
    /// for, with the draft the pane shows: `save`, `close-tab`, `quit`,
    /// or one the view ignores.
    fn request(&mut self, _name: &str, _draft: &mut super::frame::Draft<'_>) -> ViewAction {
        ViewAction::Continue
    }
    /// Writes the view's `draft` where it survives the window ending
    /// without a close, once typing has paused at `now`, or at once
    /// without a `now`, as the window ends: whether what the view shows
    /// changed.
    fn keep(&mut self, _now: Option<u64>, _draft: &mut super::frame::Draft<'_>) -> bool {
        false
    }
    /// The file the finder a `ChooseAttachment` opened was closed on,
    /// to attach to the draft the pane holds for the view; none when it
    /// was closed without one.
    fn attach(
        &mut self,
        _chosen: Option<&std::path::Path>,
        _draft: &mut super::frame::Draft<'_>,
    ) -> ViewAction {
        ViewAction::Continue
    }
    /// Lays out the view's message as its pages for the body `rect` the
    /// frame gives a `Body::Page`, or lets them go when it gives none
    /// (`ui::page`).
    fn lay_out_page(
        &mut self,
        _rect: Option<td_ui::raster::Rect>,
        _scale: td_ui::raster::Scale,
        _faces: Option<&td_ui::prose::Faces>,
    ) {
    }
    /// The view's pages, for a view whose body can be a page.
    fn page(&self) -> Option<&super::page::Held> {
        None
    }
    fn page_mut(&mut self) -> Option<&mut super::page::Paged> {
        None
    }
    /// Handle a response from the backend thread.
    /// Returns true if the view consumed the response and should re-render.
    fn on_response(&mut self, response: &BackendResponse) -> bool;
    /// A picture part's answer come for message `email_id`, taken from
    /// `answer` by the view awaiting it, its body moved, not copied, to
    /// the page thread (`ui::pictures`): whether it changed what the view
    /// shows.
    fn on_picture(
        &mut self,
        _email_id: &str,
        _blob_id: &str,
        _answer: &mut Option<Result<Vec<u8>, PictureUnavailable>>,
    ) -> bool {
        false
    }
    /// A press at a window point on the view's page: whether it was on an
    /// attachment's picture, which the view then opens as its attachment
    /// list opens one.
    fn open_picture_at(&mut self, _x: i64, _y: i64) -> bool {
        false
    }
    /// Takes what the page thread has answered the view: whether it
    /// changed what the view shows (`ui::worker`).
    fn poll_work(&mut self) -> bool {
        false
    }
    /// Whether the view has asked the page thread for work not yet come.
    fn working(&self) -> bool {
        false
    }
    /// The page thread's work waited for and taken: whether there was any.
    #[cfg(test)]
    fn settle_work(&mut self) -> bool {
        false
    }
    /// The page thread's work waited for, nothing taken.
    #[cfg(test)]
    fn wait_work(&self) {}
    /// A response from the account at `account`'s backend: a view bound
    /// to one account takes it as its own; one over every account (the
    /// unified inbox) tells the accounts apart.
    fn on_account_response(&mut self, _account: usize, response: &BackendResponse) -> bool {
        self.on_response(response)
    }
    /// Says that a change made elsewhere failed; the text given back when
    /// the view has no place for it.
    fn write_failed(&mut self, text: String) -> Option<String> {
        Some(text)
    }
    /// Check for a pending action triggered by an async response.
    fn take_pending_action(&mut self) -> Option<ViewAction> {
        None
    }
    /// Trigger a background sync after the UI has been idle.
    /// Returns true if this changed view state and should re-render.
    fn trigger_idle_sync(&mut self) -> bool {
        false
    }
    /// A folder prompt can depend on the displayed listing.
    fn accepts_folder_refresh(&self) -> bool {
        true
    }
    /// Start a pending pushed refresh when this view is shown and ready.
    fn refresh_changed_emails(&mut self) -> bool {
        false
    }
    /// Called when this view becomes the top of the stack again after a child
    /// view was popped (e.g. returning from a folder). Lets a view refresh
    /// state that may have changed while it was hidden. Returns true if it
    /// changed state and should re-render.
    fn on_reveal(&mut self) -> bool {
        false
    }
    /// Opens the folder `id` as the view's own open would, for the
    /// account tree; none from a view that lists no folders.
    fn open_folder(&mut self, _admission: &td_alloc::Alloc, _id: &str) -> Option<ViewAction> {
        None
    }
    /// Whether the view is waiting on the backend for what it holds, so
    /// the window's close request is put to it rather than taken.
    fn waiting(&self) -> bool {
        false
    }
    /// Whether the draft's file holds text the person has not saved, which
    /// the view's close puts right.
    fn ahead(&self) -> bool {
        false
    }
    /// Whether the view's draft is not to change: read-only in the pane
    /// while the view waits on the backend for it, and once the server
    /// has taken it, so the file retired is the file sent.
    fn held(&self) -> bool {
        false
    }
}

/// A view on the stack with what the frame keeps for it: the first row
/// its list shows, the first scalar its entry shows, and its document
/// in the pane.
pub struct Slot {
    pub view: Box<dyn View>,
    /// The account the view is bound to, whose answers alone reach it;
    /// none for a view over every account.
    pub account: Option<usize>,
    pub first: usize,
    pub entry_first: usize,
    pub text: Option<super::frame::Shown>,
}

pub struct ViewStack {
    slots: Vec<Slot>,
}

impl ViewStack {
    pub fn new(initial: Box<dyn View>, account: Option<usize>) -> Self {
        ViewStack {
            slots: vec![Slot {
                view: initial,
                account,
                first: 0,
                entry_first: 0,
                text: None,
            }],
        }
    }

    pub fn handle_key(
        &mut self,
        admission: &td_alloc::Alloc,
        key: Key,
        page: usize,
    ) -> Option<ViewAction> {
        self.slots
            .last_mut()
            .map(|slot| slot.view.handle_key_in(admission, key, page))
    }

    /// `response` to every view of its account: whether what the top one
    /// shows changed. A change that failed and is no view's of the stack,
    /// as one made from a message closed since, is said by the topmost
    /// view with a status row for it; nothing is undone on its account.
    pub fn handle_response(&mut self, account: usize, response: &BackendResponse) -> bool {
        let top = self.slots.len().saturating_sub(1);
        let mut needs_render = false;
        let mut taken = false;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.account.is_some_and(|bound| bound != account) {
                continue;
            }
            if slot.view.on_account_response(account, response) {
                taken = true;
                needs_render |= idx == top;
            }
        }
        if let (
            false,
            BackendResponse::EmailMutation {
                action,
                result: Err(e),
                ..
            },
        ) = (taken, response)
        {
            let admission = td_alloc::Alloc::UNLIMITED;
            let label = mutation_label(action);
            let mut said =
                td_alloc::format_in(&admission, format_args!("{label} failed: {e}")).ok();
            for (idx, slot) in self.slots.iter_mut().enumerate().rev() {
                let Some(text) = said.take() else {
                    break;
                };
                if slot.account.is_some_and(|bound| bound != account) {
                    said = Some(text);
                    continue;
                }
                said = slot.view.write_failed(text);
                needs_render |= said.is_none() && idx == top;
            }
        }
        needs_render
    }

    /// A picture part's answer from the account at `account`, given to
    /// the first view bound to it that awaits it: each view asks once, so
    /// each awaiting view has an answer of its own coming.
    pub fn picture_fetched(
        &mut self,
        account: usize,
        email_id: &str,
        blob_id: &str,
        result: Result<Vec<u8>, PictureUnavailable>,
    ) -> bool {
        let top = self.slots.len().saturating_sub(1);
        let mut answer = Some(result);
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if answer.is_none() {
                break;
            }
            if slot.account.is_some_and(|bound| bound != account) {
                continue;
            }
            if slot.view.on_picture(email_id, blob_id, &mut answer) && idx == top {
                return true;
            }
        }
        false
    }

    /// Takes the page thread's answers for every view: whether the top
    /// one changed.
    pub fn poll_work(&mut self) -> bool {
        let top = self.slots.len().saturating_sub(1);
        let mut changed = false;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.view.poll_work() && idx == top {
                changed = true;
            }
        }
        changed
    }

    /// Every view's page-thread work waited for and taken: whether there
    /// was any.
    #[cfg(test)]
    pub fn settle_work(&mut self) -> bool {
        let mut any = false;
        for slot in &mut self.slots {
            any |= slot.view.settle_work();
        }
        any
    }

    /// Every view's page-thread work waited for, nothing taken.
    #[cfg(test)]
    pub fn wait_work(&self) {
        for slot in &self.slots {
            slot.view.wait_work();
        }
    }

    /// `View::keep` for every view that holds a document in `pane`:
    /// whether what the top one shows changed.
    pub fn keep_drafts(&mut self, now: Option<u64>, pane: &mut super::frame::Pane) -> bool {
        let top = self.slots.len().saturating_sub(1);
        let mut changed = false;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            let tab = slot.text.as_ref().map(super::frame::Shown::tab);
            let mut draft = super::frame::Draft::new(pane, tab);
            changed |= slot.view.keep(now, &mut draft) && idx == top;
        }
        changed
    }

    /// Whether any view awaits the page thread.
    pub fn working(&self) -> bool {
        self.slots.iter().any(|slot| slot.view.working())
    }

    pub fn apply_account_access(&mut self, access: &[bool]) {
        for slot in &mut self.slots {
            for (account, value) in access.iter().enumerate() {
                if slot.account.is_none_or(|bound| bound == account) {
                    slot.view
                        .on_account_response(account, &BackendResponse::AccountReadOnly(*value));
                }
            }
        }
    }

    pub fn accepts_folder_refresh(&self, account: usize) -> bool {
        self.top_account() != Some(account)
            || self
                .current()
                .is_none_or(|view| view.accepts_folder_refresh())
    }

    pub fn current_mut(&mut self) -> Option<&mut Box<dyn View>> {
        self.slots.last_mut().map(|slot| &mut slot.view)
    }

    pub fn current(&self) -> Option<&dyn View> {
        self.slots.last().map(|slot| slot.view.as_ref())
    }

    pub fn top(&self) -> Option<&Slot> {
        self.slots.last()
    }

    pub fn top_mut(&mut self) -> Option<&mut Slot> {
        self.slots.last_mut()
    }

    /// A view over the top one, bound to the same account.
    pub fn push(&mut self, view: Box<dyn View>) {
        let account = self.top().and_then(|slot| slot.account);
        self.push_for(account, view);
    }

    pub fn push_for(&mut self, account: Option<usize>, view: Box<dyn View>) {
        self.slots.push(Slot {
            view,
            account,
            first: 0,
            entry_first: 0,
            text: None,
        });
    }

    /// The top view, popped; none for the last, which is not.
    pub fn pop(&mut self) -> Option<Slot> {
        if self.slots.len() > 1 {
            self.slots.pop()
        } else {
            None
        }
    }

    pub fn into_slots(self) -> Vec<Slot> {
        self.slots
    }

    /// Every view but the root, popped, for their documents to close.
    pub fn pop_to_root(&mut self) -> Vec<Slot> {
        self.slots.split_off(self.slots.len().min(1))
    }

    /// The account the root view is bound to; none over every account.
    pub fn root_account(&self) -> Option<usize> {
        self.slots.first().and_then(|slot| slot.account)
    }

    /// The account the top view is bound to; none over every account.
    pub fn top_account(&self) -> Option<usize> {
        self.slots.last().and_then(|slot| slot.account)
    }

    /// The root view.
    pub fn root_mut(&mut self) -> Option<&mut Box<dyn View>> {
        self.slots.first_mut().map(|slot| &mut slot.view)
    }

    /// Whether a view on the stack edits a draft.
    pub fn has_draft(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot.view.scene().body, Body::Edit { .. }))
    }

    pub fn depth(&self) -> usize {
        self.slots.len()
    }
}

/// `text` with each line wrapped at `columns` scalars, broken at the last
/// space that fits or, failing one, at the column; a line that fits, and
/// every line at no columns, is itself.
pub fn wrap_text(text: &str, columns: usize) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 32);
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut remaining = line;
        loop {
            // The scalar past the columns, if there is one: a line of
            // any length is walked once, not counted whole per piece.
            let past = if columns == 0 {
                None
            } else {
                remaining.char_indices().nth(columns)
            };
            let Some((end, _)) = past else {
                out.push_str(remaining);
                break;
            };
            let head = remaining.get(..end).unwrap_or_default();
            let tail = remaining.get(end..).unwrap_or_default();
            // A space just past the columns is the break itself; the
            // spaces leading the line are its indentation, not a break.
            let indented = |space: usize| {
                head.get(..space)
                    .is_some_and(|piece| piece.chars().any(|c| c != ' '))
            };
            let (piece, rest) = match tail.strip_prefix(' ') {
                Some(rest) => (head, rest),
                None => match head.rfind(' ').filter(|&space| indented(space)) {
                    Some(space) => (
                        remaining.get(..space).unwrap_or_default(),
                        remaining.get(space + 1..).unwrap_or_default(),
                    ),
                    // A link is not broken: the line runs to the end of
                    // its word and the pane's soft wrap shows the rest,
                    // so the link a Control-press follows is the whole
                    // one.
                    None => {
                        // Only a piece a scheme starts in can split a link.
                        // The run a scheme starts is kept whole or ends at a
                        // stop, so no run is walked again piece by piece.
                        let bytes = remaining.as_bytes();
                        let scheme = (0..end).any(|at| {
                            bytes.get(at..).is_some_and(|rest| {
                                rest.starts_with(b"http://") || rest.starts_with(b"https://")
                            })
                        });
                        let link = scheme
                            .then(|| td_ui::links::around(remaining, end))
                            .flatten()
                            .filter(|link| link.start < end);
                        match link {
                            Some(link) => {
                                let word = remaining
                                    .get(link.end..)
                                    .and_then(|after| after.find(' '))
                                    .map_or(remaining.len(), |space| link.end + space);
                                let rest = remaining.get(word..).unwrap_or_default();
                                (
                                    remaining.get(..word).unwrap_or_default(),
                                    rest.strip_prefix(' ').unwrap_or(rest),
                                )
                            }
                            None => (head, tail),
                        }
                    }
                },
            };
            out.push_str(piece);
            // A link that ends the line is the line's end.
            if piece.len() == remaining.len() {
                break;
            }
            out.push('\n');
            remaining = rest;
        }
    }
    out
}

/// How a folder is shown, on one line: behind those around it, as two in
/// different places may have one name.
pub fn folder_path(
    folder: &crate::jmap::types::Mailbox,
    all: &[crate::jmap::types::Mailbox],
) -> String {
    let path = folder.path(all, &td_alloc::Alloc::UNLIMITED);
    strip_newlines(&path.unwrap_or_default())
}

/// `s` on one line: a newline or a tab is a space.
pub fn strip_newlines(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zone file of one fixed offset, as `/etc/localtime` holds one.
    fn fixed(offset: i32, footer: &str) -> Zone {
        let mut file = Vec::new();
        for _ in 0..2 {
            file.extend_from_slice(b"TZif3");
            file.extend_from_slice(&[0; 15]);
            for count in [0u32, 0, 0, 0, 1, 4] {
                file.extend_from_slice(&count.to_be_bytes());
            }
            file.extend_from_slice(&offset.to_be_bytes());
            file.extend_from_slice(b"\0\0LMT\0");
        }
        file.extend_from_slice(format!("\n{footer}\n").as_bytes());
        Zone::from_tzif(&file).expect("a zone")
    }

    /// The server's stamps are in UTC: mail either side of midnight is on
    /// the day it was here, and a stamp that is no time is left as it came.
    #[test]
    fn a_message_s_day_and_time_are_the_local_ones() {
        let west = fixed(-8 * 3600, "PST8");
        let east = fixed(9 * 3600, "JST-9");
        let day = |zone: &Zone, stamp: &str| {
            super::stamp_in(zone, stamp, td_civil::format_ymd).into_owned()
        };
        assert_eq!(day(&west, "2026-01-01T07:59:59Z"), "2025-12-31");
        assert_eq!(day(&west, "2026-01-01T08:00:00Z"), "2026-01-01");
        assert_eq!(day(&east, "2026-01-01T14:59:59Z"), "2026-01-01");
        assert_eq!(day(&east, "2026-01-01T15:00:00Z"), "2026-01-02");
        assert_eq!(
            super::stamp_in(&west, "2026-01-01T07:30:05Z", td_civil::format_ymd_hms),
            "2025-12-31 23:30:05"
        );
        for odd in ["", "yesterday", "2025-01-01"] {
            assert_eq!(day(&west, odd), odd);
        }
        assert_eq!(
            super::local_stamp("2025-03-04T05:06:07Z"),
            "2025-03-04 05:06:07"
        );
    }

    #[test]
    fn text_wraps_at_a_space_that_fits_or_at_the_column() {
        assert_eq!(wrap_text("", 4), "");
        assert_eq!(wrap_text("ab cd", 0), "ab cd");
        assert_eq!(wrap_text("ab cd", 5), "ab cd");
        assert_eq!(wrap_text("ab cd", 4), "ab\ncd");
        assert_eq!(wrap_text("abcdef", 4), "abcd\nef");
        assert_eq!(wrap_text("a\n\nbb cc dd", 5), "a\n\nbb cc\ndd");
        assert_eq!(wrap_text("héllo wörld", 5), "héllo\nwörld");
        assert_eq!(wrap_text("a b c d e", 3), "a b\nc d\ne");
        assert_eq!(wrap_text(" hello there", 8), " hello\nthere");
        assert_eq!(wrap_text(" hello", 5), " hell\no");
        assert_eq!(
            wrap_text("    long_token_here", 12),
            "    long_tok\nen_here"
        );
        assert_eq!(wrap_text("  a bb", 4), "  a\nbb");
        assert_eq!(wrap_text("> quoted text", 9), "> quoted\ntext");
        assert_eq!(wrap_text(" > text", 4), " >\ntext");
    }

    #[test]
    fn a_link_past_the_column_is_not_broken() {
        let link = "https://e.example/a/long/path";
        assert_eq!(wrap_text(link, 8), link);
        assert_eq!(
            wrap_text(&format!("see {link} now"), 8),
            format!("see\n{link}\nnow")
        );
        assert_eq!(
            wrap_text(&format!("<{link}>, then"), 8),
            format!("<{link}>,\nthen")
        );
        // Only the link runs long: the rest of the word wraps as before.
        assert_eq!(wrap_text("xxxxhttps://e", 4), "xxxx\nhttps://e");
        assert_eq!(wrap_text("http://", 4), "http\n://");
        // Past the finder's bound around a press, still whole.
        let long = format!(
            "https://e.example/{}",
            "a".repeat(3 * td_ui::links::MAX_BYTES)
        );
        assert_eq!(
            wrap_text(&format!("{long} end"), 80),
            format!("{long}\nend")
        );
        // A long run with no scheme wraps at the column as before, `://`
        // or not, each piece looked at once.
        let blob = "b".repeat(20);
        assert_eq!(wrap_text(&blob, 8), "bbbbbbbb\nbbbbbbbb\nbbbb");
        let colons = "a://".repeat(50_000);
        let wrapped = wrap_text(&colons, 80);
        assert_eq!(wrapped.lines().count(), colons.len().div_ceil(80));
        assert_eq!(wrapped.replace('\n', ""), colons);
        // A scheme broken at the column is still a link spanning it.
        let link = "https://e.example/abcdef";
        assert_eq!(
            wrap_text(&format!("xxxxxhtt{}", &link[3..]), 8),
            format!("xxxxx{link}")
        );
    }

    #[test]
    fn the_reading_keys_scroll_a_text_and_others_are_the_views() {
        assert_eq!(text_scroll(Key::Char('j')), Some(Scroll::Lines(1)));
        assert_eq!(text_scroll(Key::ScrollUp), Some(Scroll::Lines(-1)));
        assert_eq!(text_scroll(Key::Char(' ')), Some(Scroll::Pages(1)));
        assert_eq!(text_scroll(Key::PageUp), Some(Scroll::Pages(-1)));
        assert_eq!(text_scroll(Key::End), Some(Scroll::Chord("End")));
        assert_eq!(text_scroll(Key::Char('q')), None);
        assert_eq!(text_scroll(Key::Enter), None);
        assert_eq!(text_scroll(Key::Click(0)), None);
    }

    #[test]
    fn a_message_body_is_its_own_key() {
        let Body::Text { key, text } = Body::message("Loading...".to_string()) else {
            panic!("a text");
        };
        assert_eq!(key, "message:Loading...");
        assert_eq!(text(4), "Load\ning.\n..");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
fn pushed_page(
    mailbox: &str,
    requested: u32,
    raw: td_json::Json,
    emails: Vec<crate::jmap::types::Email>,
) -> crate::backend::BackendResponse {
    let query = crate::jmap::types::EmailQueryResponse::from_json(&raw).unwrap();
    crate::backend::BackendResponse::Emails {
        pushed: true,
        mailbox_id: mailbox.into(),
        total: query.prefix_total(requested),
        loaded: query.ids.len() as u32,
        position: query.position,
        search_skipped: query.search_skipped,
        search_next: query.search_next.map(crate::jmap::types::Next::At),
        emails: Ok(emails),
        filtered: false,
        search_id: None,
        thread_counts: Default::default(),
    }
}
