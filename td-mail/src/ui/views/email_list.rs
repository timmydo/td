use super::PendingWriteOp;
use crate::backend::{BackendCommand, BackendResponse, RulesDryRunResult};
use crate::compose;
use crate::jmap::types::{Email, Mailbox, Next};
use crate::rules;
use crate::ui::input::Key;
use crate::ui::views::email_view::{EmailNavEntry, EmailView};
use crate::ui::views::rules_preview::RulesPreviewView;
use crate::ui::views::thread_view::ThreadView;
use crate::ui::views::{
    folder_path, format_system_time, strip_newlines, Body, Entry, Row, Scene, View, ViewAction,
};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::time::SystemTime;
use td_ui::keys;

/// The action bar's labels for each mode, and the key each stands for; a
/// click on a label is that key.
const LIST_LABELS: &[&str] = &[
    "Read",
    "Refresh",
    "Reply",
    "Archive",
    "Delete",
    "Move",
    "Search",
    "Compose",
    keys::BUTTON,
    "Back",
];
const LIST_KEYS: &[Key] = &[
    Key::Enter,
    Key::Char('g'),
    Key::Char('r'),
    Key::Char('a'),
    Key::Char('d'),
    Key::Char('m'),
    Key::Char('s'),
    Key::Char('c'),
    Key::Char('?'),
    Key::Char('q'),
];
const SEARCH_LABELS: &[&str] = &["Cancel"];
const SEARCH_KEYS: &[Key] = &[Key::Escape];
const MOVE_LABELS: &[&str] = &["Move", "Cancel"];
const MOVE_KEYS: &[Key] = &[Key::Enter, Key::Escape];

#[derive(Clone)]
pub struct CachedEmailListState {
    pub emails: Vec<Email>,
    pub total: Option<u32>,
    pub next_query_position: u32,
    pub last_loaded_count: u32,
    pub thread_counts: HashMap<String, (usize, usize)>,
    pub last_refreshed: SystemTime,
}

pub struct EmailListView {
    read_only: bool,
    cmd_tx: mpsc::Sender<BackendCommand>,
    reply_from_address: String,
    mailbox_id: String,
    mailbox_name: String,
    page_size: u32,
    emails: Vec<Email>,
    cursor: usize,
    total: Option<u32>,
    next_query_position: u32,
    last_loaded_count: u32,
    loading: bool,
    loading_more: bool,
    changed: bool,
    error: Option<String>,
    pending_click: bool,
    pending_reply_request: Option<(String, bool)>,
    pending_compose: Option<String>,
    pending_rules_preview: Option<(String, RulesDryRunResult)>,
    mailboxes: Vec<Mailbox>,
    move_source: Option<String>,
    /// The message asked about, to be deleted for good.
    destroying: Option<String>,
    move_cursor: usize,
    search_mode: bool,
    search_input: String,
    active_search: Option<String>,
    search_id: Option<u64>,
    search_skipped: u32,
    /// Where the search goes on, if the server said so.
    search_next: Option<Next>,
    /// It goes on by itself until the list holds this many of its results.
    search_wanted: u32,
    /// It took more than one step. Nothing but the person begins it anew, and
    /// one step could not bring its list up to date.
    in_steps: bool,
    /// It was asked to, and has not answered.
    searching_on: bool,
    status_message: Option<String>,
    pending_write_ops: HashMap<u64, PendingWriteOp>,
    thread_counts: HashMap<String, (usize, usize)>,
    /// On-demand spam verdicts keyed by email id (from the `S` key), used to tag
    /// rows in the list. Not persisted; populated as the user scores messages.
    spam_verdicts: HashMap<String, String>,
    archive_folder: String,
    deleted_folder: String,
    browser: Option<String>,
    last_refreshed: Option<SystemTime>,
}

impl EmailListView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cmd_tx: mpsc::Sender<BackendCommand>,
        reply_from_address: String,
        mailbox_id: String,
        mailbox_name: String,
        page_size: u32,
        mailboxes: Vec<Mailbox>,
        archive_folder: String,
        deleted_folder: String,
        browser: Option<String>,
    ) -> Self {
        EmailListView {
            read_only: false,
            cmd_tx,
            reply_from_address,
            mailbox_id,
            mailbox_name,
            page_size,
            emails: Vec::new(),
            cursor: 0,
            total: None,
            next_query_position: 0,
            last_loaded_count: 0,
            loading: true,
            loading_more: false,
            changed: false,
            error: None,
            pending_click: false,
            pending_reply_request: None,
            pending_compose: None,
            pending_rules_preview: None,
            mailboxes,
            move_source: None,
            destroying: None,
            move_cursor: 0,
            search_mode: false,
            search_input: String::new(),
            active_search: None,
            search_id: None,
            search_skipped: 0,
            search_next: None,
            search_wanted: 0,
            searching_on: false,
            in_steps: false,
            status_message: None,
            pending_write_ops: HashMap::new(),
            thread_counts: HashMap::new(),
            spam_verdicts: HashMap::new(),
            archive_folder,
            deleted_folder,
            browser,
            last_refreshed: None,
        }
    }

    pub fn apply_cached_state(&mut self, state: &CachedEmailListState) {
        self.emails = state.emails.clone();
        self.search_skipped = 0;
        self.search_next = None;
        self.in_steps = false;
        self.searching_on = false;
        self.total = state.total;
        self.next_query_position = state.next_query_position;
        self.last_loaded_count = state.last_loaded_count;
        self.thread_counts = state.thread_counts.clone();
        self.last_refreshed = Some(state.last_refreshed);
        self.loading = false;
        self.loading_more = false;
        self.error = None;
        self.pending_write_ops.clear();
        if self.cursor >= self.emails.len() && !self.emails.is_empty() {
            self.cursor = self.emails.len() - 1;
        }
    }

    fn request_refresh(&mut self, origin: &str) {
        self.request_prefix(origin, self.page_size);
    }

    fn request_prefix(&mut self, origin: &str, page_size: u32) {
        // A late page from a closed folder can have the same search text.
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEARCH: AtomicU64 = AtomicU64::new(1);
        self.search_id = self
            .active_search
            .as_ref()
            .map(|_| SEARCH.fetch_add(1, Ordering::Relaxed));
        if origin != crate::backend::CHANGED_EMAILS {
            self.next_query_position = 0;
            self.last_loaded_count = 0;
            self.search_next = None;
            self.in_steps = false;
            self.search_wanted = page_size;
        }
        self.loading = true;
        self.loading_more = false;
        self.searching_on = false;
        let _ = self.cmd_tx.send(BackendCommand::QueryEmails {
            origin: origin.to_string(),
            mailbox_id: self.mailbox_id.clone(),
            page_size,
            position: 0,
            search_id: self.search_id,
            search_query: self.active_search.clone(),
            search_from: None,
            received_after: None,
            received_before: None,
        });
    }

    fn can_load_more(&self) -> bool {
        if self.loading || self.searching_on {
            return false;
        }
        if self.place().is_some() {
            return true;
        }
        if self.search_next.is_some() || self.emails.is_empty() {
            return false;
        }

        if let Some(total) = self.total {
            (self.emails.len() as u32) < total
        } else {
            self.last_loaded_count >= self.page_size
        }
    }

    fn request_load_more(&mut self) -> bool {
        if !self.can_load_more() {
            return false;
        }

        self.search_wanted = self.next_query_position.saturating_add(self.page_size);
        let sent = self.ask_for_more("email_list.load_more", self.page_size);
        self.loading = sent;
        self.loading_more = sent;
        sent
    }

    /// Where the search goes on, if there is more to look at.
    fn place(&self) -> Option<&str> {
        match &self.search_next {
            Some(Next::At(place)) => Some(place),
            _ => None,
        }
    }

    /// Ask for the rest of what is wanted of a search that has not looked at
    /// everything. What it found so far can be used meanwhile.
    fn search_on(&mut self) {
        let wanted = self.search_wanted.saturating_sub(self.next_query_position);
        if self.place().is_some() && wanted > 0 {
            self.in_steps = true;
            self.searching_on = self.ask_for_more("email_list.search_on", wanted);
        }
    }

    fn ask_for_more(&mut self, origin: &str, page_size: u32) -> bool {
        let sent = self.cmd_tx.send(BackendCommand::QueryEmails {
            origin: origin.to_string(),
            mailbox_id: self.mailbox_id.clone(),
            page_size,
            position: self.next_query_position,
            search_id: self.search_id,
            search_query: self.active_search.clone(),
            search_from: self.place().map(copy),
            received_after: None,
            received_before: None,
        });
        if let Err(e) = &sent {
            self.status_message = Some(format!("Load more failed: {}", e));
        }
        sent.is_ok()
    }

    fn is_unread(email: &Email) -> bool {
        !email.keywords.contains_key("$seen")
    }

    fn is_flagged(email: &Email) -> bool {
        email.keywords.contains_key("$flagged")
    }

    /// Single-char spam tag for the row: S=spam, ?=unsure, blank=ham/unscored.
    fn spam_marker(&self, email: &Email) -> &'static str {
        match self.spam_verdicts.get(&email.id).map(|s| s.as_str()) {
            Some("spam") => "S",
            Some("unsure") => "?",
            _ => " ",
        }
    }

    /// Message `index` as a row: the subject, led by the flag and the spam
    /// verdict and followed by the thread's read count, over the sender and
    /// the day it arrived. Unread is the mark; the widget elides what does
    /// not fit, so nothing here is laid out to a width.
    fn email_row(&self, index: usize) -> Row {
        let Some(email) = self.emails.get(index) else {
            return Row::default();
        };
        let mut label = String::new();
        if Self::is_flagged(email) {
            label.push_str("F ");
        }
        let spam = self.spam_marker(email).trim();
        if !spam.is_empty() {
            label.push_str(spam);
            label.push(' ');
        }
        label.push_str(&strip_newlines(email.display_subject()));
        if let Some((unread, total)) = self.get_thread_counts(email) {
            if total > 1 {
                label.push_str(&format!(" [{}/{}]", total.saturating_sub(unread), total));
            }
        }

        let from = email
            .from
            .as_ref()
            .and_then(|addrs| addrs.first())
            .map(|a| {
                a.name
                    .as_deref()
                    .unwrap_or_else(|| a.email.as_deref().unwrap_or("(unknown)"))
            })
            .unwrap_or("(unknown)");

        Row {
            label,
            meta: format!("{} · {}", strip_newlines(from), super::received_day(email)),
            marked: Self::is_unread(email),
        }
    }

    /// The window's title: the mailbox, what it was searched for, and when
    /// it was last refreshed.
    fn title(&self) -> String {
        let base = if let Some(ref query) = self.active_search {
            match self.total {
                Some(total) => format!(
                    "{} [search: {}] ({} results)",
                    self.mailbox_name, query, total
                ),
                None if self.searching_on => made(format_args!(
                    "{} [search: {}] (searching, {} found so far)",
                    self.mailbox_name,
                    query,
                    self.emails.len()
                )),
                None => format!("{} [search: {}]", self.mailbox_name, query),
            }
        } else {
            match self.total {
                Some(total) => format!("{} ({} messages)", self.mailbox_name, total),
                None => self.mailbox_name.clone(),
            }
        };
        let base = if self.search_skipped != 0 {
            format!(
                "Results incomplete: {} messages could not be searched | {base}",
                self.search_skipped
            )
        } else {
            base
        };
        match self.last_refreshed {
            Some(ts) => format!("{} (refreshed {})", base, format_system_time(ts)),
            None => base,
        }
    }

    /// The messages, the mailbox picker while moving, or the word for a
    /// list there is nothing to show of.
    fn body(&self) -> Body<'_> {
        if self.move_source.is_some() {
            return Body::List {
                total: self.mailboxes.len(),
                selected: self.move_cursor,
                row: Box::new(move |index| Row {
                    label: self
                        .mailboxes
                        .get(index)
                        .map(|mailbox| folder_path(mailbox, &self.mailboxes))
                        .unwrap_or_default(),
                    ..Row::default()
                }),
            };
        }
        if self.loading && self.emails.is_empty() {
            return Body::message("Loading emails...".to_string());
        }
        if let Some(error) = &self.error {
            return Body::message(error.clone());
        }
        if self.emails.is_empty() {
            return Body::message(
                if self.searching_on {
                    "Searching... nothing found so far."
                } else if self.place().is_some() {
                    "Nothing found so far. Press l to search on."
                } else if self.search_skipped != 0 {
                    "No matches found among searchable messages."
                } else {
                    "No messages."
                }
                .to_string(),
            );
        }
        Body::List {
            total: self.emails.len(),
            selected: self.cursor,
            row: Box::new(move |index| self.email_row(index)),
        }
    }

    /// The status row: where the cursor is and the keys that act on it,
    /// behind whatever the last command had to say.
    fn status(&self) -> String {
        // Searching and moving say their keys only: the entry shows what is
        // typed, and the picker its place in the mailboxes.
        let base = if self.search_mode {
            "RET:search Esc:cancel".to_string()
        } else if self.move_source.is_some() {
            format!(
                "Move to mailbox: {}/{} | n/p:navigate RET:move Esc:cancel",
                self.move_cursor + 1,
                self.mailboxes.len()
            )
        } else if self.loading {
            if self.loading_more {
                "Loading more... | q:back".to_string()
            } else {
                "Loading... | q:back".to_string()
            }
        } else if self.emails.is_empty() {
            "q:back g:refresh s:search".to_string()
        } else {
            let search_hint = if self.active_search.is_some() {
                " Esc:clear-search"
            } else {
                ""
            };
            let load_more_hint = if self.can_load_more() { " l:more" } else { "" };
            let expire_hint = if self.is_in_deleted_folder() {
                " D:delete-for-good"
            } else {
                ""
            };
            format!(
                "{}/{} | q:back n/p:nav RET:read g:refresh r:reply R:reply-all e:dry-run E:run-rules a:archive d:delete{} J:spam H:ham S:score f:flag u:unread m:move s:search{}{}",
                self.cursor + 1,
                self.total.unwrap_or(self.emails.len() as u32),
                expire_hint,
                search_hint,
                load_more_hint
            )
        };
        match &self.status_message {
            Some(message) => format!("{} | {}", message, base),
            None => base,
        }
    }

    fn get_thread_counts(&self, email: &Email) -> Option<(usize, usize)> {
        email
            .thread_id
            .as_ref()
            .and_then(|tid| self.thread_counts.get(tid))
            .copied()
    }

    fn set_email_flag_state(&mut self, email_id: &str, flagged: bool) {
        if let Some(email) = self.emails.iter_mut().find(|e| e.id == email_id) {
            if flagged {
                email.keywords.insert("$flagged".to_string(), true);
            } else {
                email.keywords.remove("$flagged");
            }
        }
    }

    /// Sets a message's read state, and its thread's unread count with it
    /// when the state changes, so the row's `[read/total]` follows.
    fn set_email_seen_state(&mut self, email_id: &str, seen: bool) {
        let Some(email) = self.emails.iter_mut().find(|e| e.id == email_id) else {
            return;
        };
        if email.keywords.contains_key("$seen") == seen {
            return;
        }
        if seen {
            email.keywords.insert("$seen".to_string(), true);
        } else {
            email.keywords.remove("$seen");
        }
        let counts = email
            .thread_id
            .as_ref()
            .and_then(|tid| self.thread_counts.get_mut(tid));
        if let Some((unread, total)) = counts {
            *unread = if seen {
                unread.saturating_sub(1)
            } else {
                unread.saturating_add(1).min(*total)
            };
        }
    }

    fn rollback_pending_write(&mut self, op: PendingWriteOp) {
        match op {
            PendingWriteOp::Flag {
                email_id,
                old_flagged,
            } => self.set_email_flag_state(&email_id, old_flagged),
            PendingWriteOp::Seen { email_id, old_seen } => {
                self.set_email_seen_state(&email_id, old_seen)
            }
            PendingWriteOp::Move { email, from_index } => {
                let insert_at = from_index.min(self.emails.len());
                self.emails.insert(insert_at, *email);
                self.cursor = insert_at;
                if let Some(ref mut total) = self.total {
                    *total = total.saturating_add(1);
                }
            }
        }
    }

    fn open_thread_list(&mut self, cross_folder: bool) -> Option<ViewAction> {
        // As `open_single_email`'s.
        self.pending_reply_request = None;
        let email = self.emails.get(self.cursor)?;
        let thread_total = self
            .get_thread_counts(email)
            .map(|(_, total)| total)
            .unwrap_or(1);
        let can_expire_now = self.is_in_deleted_folder();

        if thread_total > 1 || cross_folder {
            let thread_id = email.thread_id.clone().unwrap_or_default();
            let subject = email
                .subject
                .clone()
                .unwrap_or_else(|| "(no subject)".to_string());
            let filter_mailbox_id = if cross_folder {
                None
            } else {
                Some(self.mailbox_id.clone())
            };
            let view = ThreadView::new(
                self.cmd_tx.clone(),
                self.reply_from_address.clone(),
                thread_id,
                subject,
                self.mailboxes.clone(),
                self.archive_folder.clone(),
                self.deleted_folder.clone(),
                can_expire_now,
                filter_mailbox_id,
                self.browser.clone(),
            );
            Some(ViewAction::Push(Box::new(view)))
        } else {
            self.open_single_email()
        }
    }

    fn open_single_email(&mut self) -> Option<ViewAction> {
        // A reply asked for and not yet answered is dropped: its quotation
        // would be rendered beneath the message opened, beside its page
        // (README.md, "HTML mail").
        self.pending_reply_request = None;
        let email = self.emails.get(self.cursor)?;
        let email_id = email.id.clone();
        let was_seen = email.keywords.contains_key("$seen");
        let nav_entries: Vec<EmailNavEntry> = self
            .emails
            .iter()
            .map(|e| EmailNavEntry {
                id: e.id.clone(),
                unread: !e.keywords.contains_key("$seen"),
            })
            .collect();
        let view = EmailView::new(
            self.cmd_tx.clone(),
            self.reply_from_address.clone(),
            email_id.clone(),
            nav_entries,
            self.cursor,
            self.is_in_deleted_folder(),
            self.mailboxes.clone(),
            self.archive_folder.clone(),
            self.deleted_folder.clone(),
            self.browser.clone(),
        );
        let _ = self.cmd_tx.send(BackendCommand::GetEmail {
            id: email_id.clone(),
        });
        if !was_seen && !self.read_only {
            let op_id = super::next_write_id();
            self.pending_write_ops.insert(
                op_id,
                PendingWriteOp::Seen {
                    email_id: email_id.clone(),
                    old_seen: false,
                },
            );
            self.set_email_seen_state(&email_id, true);
            if let Err(e) = self.cmd_tx.send(BackendCommand::MarkEmailRead {
                op_id,
                id: email_id.clone(),
            }) {
                self.record_send_failure(op_id, "Mark read", e);
            }
        }
        Some(ViewAction::Push(Box::new(view)))
    }

    fn record_send_failure(&mut self, op_id: u64, action: &str, err: impl std::fmt::Display) {
        if let Some(op) = self.pending_write_ops.remove(&op_id) {
            self.rollback_pending_write(op);
        }
        self.status_message = Some(format!("{} failed: {}", action, err));
    }

    fn is_in_deleted_folder(&self) -> bool {
        if self.mailbox_name.eq_ignore_ascii_case(&self.deleted_folder) {
            return true;
        }
        rules::resolve_mailbox_id(&self.deleted_folder, &self.mailboxes)
            .is_some_and(|id| id == self.mailbox_id)
    }

    fn current_mailbox_has_role(&self, role: &str) -> bool {
        self.mailboxes
            .iter()
            .any(|m| m.id == self.mailbox_id && m.role.as_deref() == Some(role))
    }

    /// Train the spam classifier on the selected message, and relocate it only
    /// when that actually changes folders. Spam files to Junk unless already in
    /// Junk; ham rescues to Inbox only from Junk, and otherwise just trains in
    /// place. Relocating into the folder you're already viewing would
    /// optimistically remove the row, then have it reappear on refresh.
    fn mark_selected_spam(&mut self, is_spam: bool) {
        let Some(email) = self.emails.get(self.cursor) else {
            return;
        };
        let _ = self.cmd_tx.send(BackendCommand::TrainMessage {
            origin: "email_list".to_string(),
            id: email.id.clone(),
            spam: is_spam,
        });
        if is_spam {
            if !self.current_mailbox_has_role("junk") {
                self.move_selected_to_folder("junk", "Mark spam");
            }
        } else if self.current_mailbox_has_role("junk") {
            self.move_selected_to_folder("inbox", "Mark not-spam");
        }
    }

    fn move_selected_to_folder(&mut self, folder: &str, action_label: &str) {
        let Some(target_id) = rules::resolve_mailbox_id(folder, &self.mailboxes) else {
            self.status_message = Some(format!(
                "{} failed: could not resolve folder '{}'",
                action_label, folder
            ));
            return;
        };

        if self.cursor >= self.emails.len() {
            return;
        }
        let op_id = super::next_write_id();
        let from_index = self.cursor;
        let email = self.emails.remove(from_index);
        let id = email.id.clone();
        self.pending_write_ops.insert(
            op_id,
            PendingWriteOp::Move {
                email: Box::new(email),
                from_index,
            },
        );

        // Always move only this single email (not the whole thread) so that
        // archive/delete/move in the email list only affect the current folder.
        let send_result = self.cmd_tx.send(BackendCommand::MoveEmail {
            op_id,
            id,
            to_mailbox_id: target_id,
        });

        if self.cursor >= self.emails.len() && self.cursor > 0 {
            self.cursor -= 1;
        }
        if let Some(ref mut total) = self.total {
            *total = total.saturating_sub(1);
        }
        if let Err(e) = send_result {
            self.record_send_failure(op_id, action_label, e);
        }
    }

    fn destroy_selected(&mut self) {
        if self.cursor >= self.emails.len() {
            return;
        }
        let op_id = super::next_write_id();
        let from_index = self.cursor;
        let email = self.emails.remove(from_index);
        let id = email.id.clone();
        self.pending_write_ops.insert(
            op_id,
            PendingWriteOp::Move {
                email: Box::new(email),
                from_index,
            },
        );
        // Always destroy only this single email (not the whole thread) so that
        // this only affects the current folder.
        let send_result = self.cmd_tx.send(BackendCommand::DestroyEmail {
            op_id,
            id,
            mailbox_id: Some(self.mailbox_id.clone()),
        });
        if self.cursor >= self.emails.len() && self.cursor > 0 {
            self.cursor -= 1;
        }
        if let Some(ref mut total) = self.total {
            *total = total.saturating_sub(1);
        }
        if let Err(e) = send_result {
            self.record_send_failure(op_id, "Delete for good", e);
        }
    }
}

impl View for EmailListView {
    fn desktop_row_available(&self) -> bool {
        self.error.is_none() && !self.loading && self.emails.get(self.cursor).is_some()
    }

    fn desktop_filter(&mut self, query: String) -> bool {
        if self.search_mode || self.move_source.is_some() || self.destroying.is_some() {
            return false;
        }
        self.active_search = Some(query);
        self.request_refresh("email_list.search_submit");
        true
    }

    fn desktop_view(&self) -> Option<&'static str> {
        let list = self.move_source.is_none() && self.destroying.is_none();
        list.then_some(if self.search_mode {
            "search"
        } else {
            crate::keybindings::EMAIL_LIST.id
        })
    }

    fn keys(&self) -> Option<&'static crate::keybindings::Table> {
        Some(&crate::keybindings::EMAIL_LIST)
    }

    fn scene(&self) -> Scene<'_> {
        let (labels, keys) = if self.search_mode {
            (SEARCH_LABELS, SEARCH_KEYS)
        } else if self.move_source.is_some() {
            (MOVE_LABELS, MOVE_KEYS)
        } else if self.destroying.is_some() {
            (super::DESTROY_LABELS, super::DESTROY_KEYS)
        } else {
            (LIST_LABELS, LIST_KEYS)
        };
        Scene {
            title: self.title(),
            labels,
            keys,
            entry: self.search_mode.then(|| Entry {
                placeholder: "Search",
                text: &self.search_input,
            }),
            body: self.body(),
            status: match self.destroying {
                Some(_) => std::borrow::Cow::Borrowed(super::DESTROY_ASK),
                None => self.status().into(),
            },
        }
    }

    fn handle_key_in(&mut self, admission: &td_alloc::Alloc, key: Key, page: usize) -> ViewAction {
        if let Some(asked) = &self.destroying {
            let selected = self.emails.get(self.cursor);
            let unchanged = selected.is_some_and(|email| email.id == *asked);
            let Some(yes) = super::deletes(key) else {
                return ViewAction::Continue;
            };
            self.destroying = None;
            if yes && unchanged {
                self.destroy_selected();
            } else if yes {
                self.status_message = td_alloc::string_in(admission, super::DESTROY_CHANGED).ok();
            }
            return ViewAction::Continue;
        }

        // Search mode: capture text input
        if self.search_mode {
            match key {
                Key::Enter => {
                    self.search_mode = false;
                    if self.search_input.is_empty() {
                        // Empty search clears active search
                        self.active_search = None;
                    } else {
                        self.active_search = Some(self.search_input.clone());
                    }
                    self.search_input.clear();
                    self.request_refresh("email_list.search_submit");
                }
                Key::Escape => {
                    self.search_mode = false;
                    self.search_input.clear();
                }
                Key::Backspace => {
                    self.search_input.pop();
                }
                Key::Char(c) => {
                    self.search_input.push(c);
                }
                _ => {}
            }
            return ViewAction::Continue;
        }

        // Move mode: mailbox picker
        if self.move_source.is_some() {
            match key {
                Key::Escape | Key::Char('q') => {
                    self.move_source = None;
                }
                Key::Char('n') | Key::Char('j') | Key::Down => {
                    if !self.mailboxes.is_empty() && self.move_cursor + 1 < self.mailboxes.len() {
                        self.move_cursor += 1;
                    }
                }
                Key::Char('p') | Key::Char('k') | Key::Up => {
                    if self.move_cursor > 0 {
                        self.move_cursor -= 1;
                    }
                }
                Key::Enter => {
                    if let Some(target_id) =
                        self.mailboxes.get(self.move_cursor).map(|m| m.id.clone())
                    {
                        let source = self
                            .move_source
                            .as_deref()
                            .and_then(|id| self.emails.iter().position(|email| email.id == id));
                        if let Some(from_index) = source {
                            let email = self.emails.remove(from_index);
                            let id = email.id.clone();
                            let op_id = super::next_write_id();
                            self.pending_write_ops.insert(
                                op_id,
                                PendingWriteOp::Move {
                                    email: Box::new(email),
                                    from_index,
                                },
                            );
                            let send_result = self.cmd_tx.send(BackendCommand::MoveEmail {
                                op_id,
                                id,
                                to_mailbox_id: target_id,
                            });
                            if self.cursor >= self.emails.len() && self.cursor > 0 {
                                self.cursor -= 1;
                            }
                            if let Some(ref mut total) = self.total {
                                *total = total.saturating_sub(1);
                            }
                            if let Err(e) = send_result {
                                self.record_send_failure(op_id, "Move", e);
                            }
                        }
                        self.move_source = None;
                    }
                }
                Key::ScrollUp => {
                    if self.move_cursor > 0 {
                        self.move_cursor -= 1;
                    }
                }
                Key::ScrollDown if self.move_cursor + 1 < self.mailboxes.len() => {
                    self.move_cursor += 1;
                }
                // A press on a mailbox picks it out; moving there is its own
                // key, so a misdirected press costs nothing.
                Key::Click(index) if index < self.mailboxes.len() => {
                    self.move_cursor = index;
                }
                _ => {}
            }
            return ViewAction::Continue;
        }

        // Normal mode
        match key {
            Key::Char('q') => ViewAction::Pop,
            Key::Char('n') | Key::Char('j') | Key::Down => {
                if !self.emails.is_empty() && self.cursor + 1 < self.emails.len() {
                    self.cursor += 1;
                } else {
                    self.request_load_more();
                }
                ViewAction::Continue
            }
            Key::Char('p') | Key::Char('k') | Key::Up => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                }
                ViewAction::Continue
            }
            Key::PageDown => {
                if !self.emails.is_empty() {
                    self.cursor = (self.cursor + page).min(self.emails.len() - 1);
                    if self.cursor + 1 >= self.emails.len() {
                        self.request_load_more();
                    }
                }
                ViewAction::Continue
            }
            Key::PageUp => {
                self.cursor = self.cursor.saturating_sub(page);
                ViewAction::Continue
            }
            Key::Home => {
                self.cursor = 0;
                ViewAction::Continue
            }
            Key::End => {
                if !self.emails.is_empty() {
                    self.cursor = self.emails.len() - 1;
                    self.request_load_more();
                }
                ViewAction::Continue
            }
            Key::Enter => self.open_single_email().unwrap_or(ViewAction::Continue),
            Key::Char('t') => self.open_thread_list(false).unwrap_or(ViewAction::Continue),
            Key::Char('T') => self.open_thread_list(true).unwrap_or(ViewAction::Continue),
            Key::Char('g') => {
                self.request_refresh("email_list.key_g");
                ViewAction::Continue
            }
            Key::Char('R') => {
                if let Some(email) = self.emails.get(self.cursor) {
                    self.pending_reply_request = Some((email.id.clone(), true));
                    if let Err(e) = self.cmd_tx.send(BackendCommand::GetEmailForReply {
                        id: email.id.clone(),
                    }) {
                        self.pending_reply_request = None;
                        self.status_message = Some(format!("Reply all failed to send: {}", e));
                    } else {
                        self.status_message = Some("Preparing reply-all draft...".to_string());
                    }
                }
                ViewAction::Continue
            }
            Key::Char('r') => {
                if let Some(email) = self.emails.get(self.cursor) {
                    self.pending_reply_request = Some((email.id.clone(), false));
                    if let Err(e) = self.cmd_tx.send(BackendCommand::GetEmailForReply {
                        id: email.id.clone(),
                    }) {
                        self.pending_reply_request = None;
                        self.status_message = Some(format!("Reply failed to send: {}", e));
                    } else {
                        self.status_message = Some("Preparing reply draft...".to_string());
                    }
                }
                ViewAction::Continue
            }
            Key::Char('e') => {
                let mailbox_id = self.mailbox_id.clone();
                let mailbox_name = self.mailbox_name.clone();
                if let Err(e) = self.cmd_tx.send(BackendCommand::PreviewRulesForMailbox {
                    origin: "email_list.key_e_dry_run".to_string(),
                    mailbox_id,
                    mailbox_name: mailbox_name.clone(),
                }) {
                    self.status_message = Some(format!("Rules dry-run failed to send: {}", e));
                } else {
                    self.status_message =
                        Some(format!("Running rules dry-run in '{}'", mailbox_name));
                }
                ViewAction::Continue
            }
            Key::Char('E') => {
                let mailbox_id = self.mailbox_id.clone();
                let mailbox_name = self.mailbox_name.clone();
                if let Err(e) = self.cmd_tx.send(BackendCommand::RunRulesForMailbox {
                    origin: "email_list.key_E_run_rules".to_string(),
                    mailbox_id,
                    mailbox_name: mailbox_name.clone(),
                }) {
                    self.status_message = Some(format!("Run rules failed to send: {}", e));
                } else {
                    self.status_message = Some(format!("Running rules in '{}'", mailbox_name));
                }
                ViewAction::Continue
            }
            Key::Char('f') => {
                if let Some(email) = self.emails.get(self.cursor) {
                    let email_id = email.id.clone();
                    let old_flagged = email.keywords.contains_key("$flagged");
                    let new_flagged = !old_flagged;
                    let op_id = super::next_write_id();
                    self.pending_write_ops.insert(
                        op_id,
                        PendingWriteOp::Flag {
                            email_id: email_id.clone(),
                            old_flagged,
                        },
                    );
                    self.set_email_flag_state(&email_id, new_flagged);
                    if let Err(e) = self.cmd_tx.send(BackendCommand::SetEmailFlagged {
                        op_id,
                        id: email_id.clone(),
                        flagged: new_flagged,
                    }) {
                        self.record_send_failure(op_id, "Flag update", e);
                    }
                }
                ViewAction::Continue
            }
            Key::Char('u') => {
                if let Some(email) = self.emails.get(self.cursor) {
                    let email_id = email.id.clone();
                    let old_seen = email.keywords.contains_key("$seen");
                    let new_seen = !old_seen;
                    let marking_read = new_seen;
                    let op_id = super::next_write_id();
                    self.pending_write_ops.insert(
                        op_id,
                        PendingWriteOp::Seen {
                            email_id: email_id.clone(),
                            old_seen,
                        },
                    );
                    self.set_email_seen_state(&email_id, new_seen);
                    let send_result = if new_seen {
                        self.cmd_tx.send(BackendCommand::MarkEmailRead {
                            op_id,
                            id: email_id.clone(),
                        })
                    } else {
                        self.cmd_tx.send(BackendCommand::MarkEmailUnread {
                            op_id,
                            id: email_id.clone(),
                        })
                    };
                    if let Err(e) = send_result {
                        self.record_send_failure(op_id, "Read state update", e);
                    }
                    // When marking as read, advance to the next unread email
                    if marking_read {
                        // Scan down (older items) first, then up (newer ones):
                        // the nearest unread below, else the nearest above.
                        let next_unread = self
                            .emails
                            .iter()
                            .enumerate()
                            .skip(self.cursor + 1)
                            .find(|(_, email)| Self::is_unread(email))
                            .or_else(|| {
                                self.emails
                                    .iter()
                                    .enumerate()
                                    .take(self.cursor)
                                    .rfind(|(_, email)| Self::is_unread(email))
                            })
                            .map(|(i, _)| i);
                        if let Some(i) = next_unread {
                            self.cursor = i;
                        }
                    }
                }
                ViewAction::Continue
            }
            Key::Char('m') => {
                if !self.mailboxes.is_empty() {
                    self.move_source = self
                        .emails
                        .get(self.cursor)
                        .and_then(|email| td_alloc::string_in(admission, &email.id).ok());
                    self.move_cursor = 0;
                }
                ViewAction::Continue
            }
            Key::Char('a') => {
                let target = self.archive_folder.clone();
                self.move_selected_to_folder(&target, "Archive");
                ViewAction::Continue
            }
            Key::Char('d') => {
                let target = self.deleted_folder.clone();
                self.move_selected_to_folder(&target, "Delete");
                ViewAction::Continue
            }
            Key::Char('J') => {
                self.mark_selected_spam(true);
                ViewAction::Continue
            }
            Key::Char('H') => {
                self.mark_selected_spam(false);
                ViewAction::Continue
            }
            Key::Char('S') => {
                if let Some(email) = self.emails.get(self.cursor) {
                    let _ = self.cmd_tx.send(BackendCommand::ClassifyMessage {
                        origin: "email_list".to_string(),
                        id: email.id.clone(),
                    });
                    self.status_message = Some("Scoring message...".to_string());
                }
                ViewAction::Continue
            }
            Key::Char('D') => {
                if self.is_in_deleted_folder() {
                    self.destroying = self
                        .emails
                        .get(self.cursor)
                        .and_then(|email| td_alloc::string_in(admission, &email.id).ok());
                } else {
                    self.status_message = Some(super::DESTROY_ELSEWHERE.to_string());
                }
                ViewAction::Continue
            }
            Key::Char('s') => {
                self.search_mode = true;
                self.search_input.clear();
                ViewAction::Continue
            }
            Key::Char('l') => {
                self.request_load_more();
                ViewAction::Continue
            }
            Key::Escape => {
                if self.active_search.is_some() {
                    self.active_search = None;
                    self.request_refresh("email_list.clear_search_escape");
                }
                ViewAction::Continue
            }
            Key::Char('c') => {
                let draft = compose::build_compose_draft(&self.reply_from_address);
                ViewAction::Compose(draft.into())
            }
            Key::Char('?') => ViewAction::ShowKeys,
            Key::ScrollUp => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                }
                ViewAction::Continue
            }
            Key::ScrollDown => {
                if !self.emails.is_empty() && self.cursor + 1 < self.emails.len() {
                    self.cursor += 1;
                } else {
                    self.request_load_more();
                }
                ViewAction::Continue
            }
            // A press selects the message; opening it is the pending
            // action, so the selection is shown before the message loads.
            Key::Click(index) => {
                if index < self.emails.len() {
                    self.cursor = index;
                    self.pending_click = true;
                }
                ViewAction::Continue
            }
            _ => ViewAction::Continue,
        }
    }

    fn take_pending_action(&mut self) -> Option<ViewAction> {
        if let Some(draft) = self.pending_compose.take() {
            return Some(ViewAction::Compose(draft.into()));
        }
        if let Some((mailbox_name, preview)) = self.pending_rules_preview.take() {
            return Some(ViewAction::Push(Box::new(RulesPreviewView::new(
                mailbox_name,
                preview,
            ))));
        }
        if self.pending_click {
            self.pending_click = false;
            return self.open_single_email();
        }
        None
    }

    fn write_failed(&mut self, text: String) -> Option<String> {
        self.status_message = Some(text);
        None
    }

    fn on_response(&mut self, response: &BackendResponse) -> bool {
        if let BackendResponse::AccountReadOnly(value) = response {
            let changed = self.read_only != *value;
            self.read_only = *value;
            return changed;
        }
        match response {
            BackendResponse::MailboxStateChanged => {
                self.changed = true;
                false
            }
            BackendResponse::EmailListPreview {
                mailbox_id,
                emails,
                total,
            } if *mailbox_id == self.mailbox_id
                && self.loading
                && !self.loading_more
                && self.active_search.is_none()
                && self.emails.is_empty()
                && self.pending_write_ops.is_empty() =>
            {
                self.emails = emails.clone();
                self.total = *total;
                self.error = None;
                true
            }
            BackendResponse::Emails {
                pushed,
                mailbox_id,
                emails,
                total,
                position,
                loaded,
                thread_counts,
                search_skipped,
                search_next,
                search_id,
                ..
            } if *mailbox_id == self.mailbox_id && *search_id == self.search_id => {
                // Its messages come behind those that are here.
                let on = self.searching_on || (self.loading_more && self.place().is_some());
                self.searching_on = false;
                self.loading = false;
                self.loading_more = false;
                if *pushed {
                    let Ok(fresh) = emails else { return true };
                    let complete = total.is_some_and(|n| *loaded >= n);
                    if !complete
                        && (*loaded < self.next_query_position
                            || (total.is_none() && *loaded < self.page_size)
                            || self.emails.get(self.cursor).is_some_and(|selected| {
                                !fresh.iter().any(|email| email.id == selected.id)
                            }))
                    {
                        return true;
                    }
                }
                self.total = *total;
                self.last_loaded_count = *loaded;
                self.next_query_position = position.saturating_add(*loaded);
                match emails {
                    Ok(emails) => {
                        self.search_skipped = if on {
                            self.search_skipped.saturating_add(*search_skipped)
                        } else if *position == 0 {
                            *search_skipped
                        } else {
                            self.search_skipped.max(*search_skipped)
                        };
                        self.search_next = search_next.as_ref().map(|next| match next {
                            Next::At(place) => Next::At(copy(place)),
                            Next::End => Next::End,
                        });
                        self.last_refreshed = Some(SystemTime::now());
                        if *position == 0 {
                            // A list response can precede mutations queued from its preview.
                            let pending_keywords: Vec<_> = self
                                .pending_write_ops
                                .values()
                                .filter_map(|operation| {
                                    let (id, seen) = match operation {
                                        PendingWriteOp::Seen { email_id, .. } => (email_id, true),
                                        PendingWriteOp::Flag { email_id, .. } => (email_id, false),
                                        PendingWriteOp::Move { .. } => return None,
                                    };
                                    let email = self.emails.iter().find(|email| email.id == *id)?;
                                    Some((
                                        id.clone(),
                                        seen,
                                        email.keywords.contains_key(if seen {
                                            "$seen"
                                        } else {
                                            "$flagged"
                                        }),
                                    ))
                                })
                                .collect();
                            // Collect IDs of emails with in-flight move/destroy
                            // ops so we can filter them out of incoming data.
                            // These emails were optimistically removed and must
                            // stay hidden until the backend confirms or rejects.
                            let inflight_move_ids: HashSet<&str> = self
                                .pending_write_ops
                                .values()
                                .filter_map(|op| match op {
                                    PendingWriteOp::Move { email, .. } => Some(email.id.as_str()),
                                    _ => None,
                                })
                                .collect();
                            let fresh: Vec<Email> = if inflight_move_ids.is_empty() {
                                emails.clone()
                            } else {
                                emails
                                    .iter()
                                    .filter(|e| !inflight_move_ids.contains(e.id.as_str()))
                                    .cloned()
                                    .collect()
                            };
                            self.cursor = self
                                .emails
                                .get(self.cursor)
                                .and_then(|held| fresh.iter().position(|email| email.id == held.id))
                                .unwrap_or_else(|| self.cursor.min(fresh.len().saturating_sub(1)));
                            self.emails = fresh;
                            self.thread_counts = thread_counts.clone();
                            for (id, seen, value) in pending_keywords {
                                if seen {
                                    self.set_email_seen_state(&id, value);
                                } else {
                                    self.set_email_flag_state(&id, value);
                                }
                            }
                        } else {
                            self.thread_counts
                                .extend(thread_counts.iter().map(|(k, v)| (k.clone(), *v)));
                            let mut existing_ids: HashSet<String> =
                                self.emails.iter().map(|e| e.id.clone()).collect();
                            for email in emails {
                                if existing_ids.insert(email.id.clone()) {
                                    self.emails.push(email.clone());
                                }
                            }
                        }
                        self.error = None;
                        if self.cursor >= self.emails.len() && !self.emails.is_empty() {
                            self.cursor = self.emails.len() - 1;
                        }
                        if !*pushed {
                            self.search_on();
                        }
                    }
                    Err(e) if on => {
                        self.status_message = Some(made(format_args!("Search stopped: {}", e)));
                    }
                    Err(e) => {
                        if *position == 0 {
                            self.error = Some(format!("Failed to fetch emails: {}", e));
                        } else {
                            self.status_message = Some(format!("Load more failed: {}", e));
                        }
                    }
                }
                true
            }
            BackendResponse::EmailMutation {
                op_id,
                id,
                action,
                result,
            } => {
                if let Some(pending) = PendingWriteOp::take(&mut self.pending_write_ops, *op_id, id)
                {
                    match result {
                        Ok(_) => {
                            // No refresh needed for any mutation type: optimistic
                            // update + cache update already show the correct state.
                            // The user can press 'g' to refresh manually. Auto-
                            // refreshing after moves raced with in-flight mutations
                            // and overwrote optimistic state with stale server data.
                        }
                        Err(e) => {
                            self.rollback_pending_write(pending);
                            let action_label = super::mutation_label(action);
                            self.status_message = Some(format!("{} failed: {}", action_label, e));
                        }
                    }
                    true
                } else {
                    false
                }
            }
            BackendResponse::EmailForReply { id, result } => {
                // Taken only when it is the request this reply answers, which
                // makes the match and the take one step with nothing to unwrap.
                if let Some((_, reply_all)) = self
                    .pending_reply_request
                    .take_if(|(pending_id, _)| pending_id.as_str() == id.as_str())
                {
                    match result.as_ref() {
                        Ok(email) => {
                            let draft = compose::build_reply_draft(
                                email,
                                reply_all,
                                &self.reply_from_address,
                            );
                            self.pending_compose = Some(draft);
                        }
                        Err(e) => {
                            let action = if reply_all { "Reply all" } else { "Reply" };
                            self.status_message = Some(format!("{} failed: {}", action, e));
                        }
                    }
                    true
                } else {
                    false
                }
            }
            BackendResponse::RulesDryRun {
                mailbox_id,
                mailbox_name,
                result,
            } if *mailbox_id == self.mailbox_id => {
                match result {
                    Ok(preview) => {
                        self.status_message = Some(format!(
                            "Rules dry-run in '{}': scanned {}, matched {}, actions {}",
                            mailbox_name, preview.scanned, preview.matched_rules, preview.actions
                        ));
                        self.pending_rules_preview = Some((mailbox_name.clone(), preview.clone()));
                    }
                    Err(e) => {
                        self.status_message = Some(format!("Rules dry-run failed: {}", e));
                    }
                }
                true
            }
            BackendResponse::RulesRun {
                mailbox_id,
                mailbox_name,
                result,
            } if *mailbox_id == self.mailbox_id => {
                match result {
                    Ok(summary) => {
                        self.status_message = Some(format!(
                            "Rules run in '{}': scanned {}, matched {}, actions {}",
                            mailbox_name, summary.scanned, summary.matched_rules, summary.actions
                        ));
                        self.request_refresh("email_list.rules_run_followup");
                    }
                    Err(e) => {
                        self.status_message = Some(format!("Rules run failed: {}", e));
                    }
                }
                true
            }
            BackendResponse::MessageTrained { spam, result, .. } => {
                let label = if *spam { "spam" } else { "not spam" };
                self.status_message = Some(match result {
                    Ok(()) => format!("Marked as {}", label),
                    Err(e) => format!("Marking as {} failed: {}", label, e),
                });
                true
            }
            BackendResponse::MessageClassified { id, result } => {
                match result {
                    Ok((score, verdict)) => {
                        self.spam_verdicts.insert(id.clone(), verdict.clone());
                        self.status_message =
                            Some(format!("Spam score: {:.3} -> {}", score, verdict));
                    }
                    Err(e) => {
                        self.status_message = Some(format!("Classify failed: {}", e));
                    }
                }
                true
            }
            // The folder marked read from the account tree or its page: the
            // messages shown are read now too.
            BackendResponse::MailboxMarkedRead {
                mailbox_id,
                result: Ok(()),
                ..
            } if *mailbox_id == self.mailbox_id => {
                let ids: Vec<String> = self.emails.iter().map(|e| e.id.clone()).collect();
                for id in ids {
                    self.set_email_seen_state(&id, true);
                }
                true
            }
            _ => false,
        }
    }

    fn trigger_idle_sync(&mut self) -> bool {
        if self.loading
            || self.in_steps
            || self.move_source.is_some()
            || self.destroying.is_some()
            || self.search_mode
            || self.next_query_position > self.last_loaded_count
        {
            return false;
        }
        self.request_refresh("email_list.idle_sync");
        true
    }

    fn refresh_changed_emails(&mut self) -> bool {
        if !self.changed
            || self.in_steps
            || self.loading
            || self.search_mode
            || self.move_source.is_some()
            || self.destroying.is_some()
            || self.next_query_position > self.last_loaded_count
        {
            return false;
        }
        let cap = super::REFRESH_MAX.max(self.page_size);
        let cursor = u32::try_from(self.cursor).unwrap_or(u32::MAX);
        if cursor >= cap {
            return false;
        }
        self.changed = false;
        let size = self
            .next_query_position
            .max(cursor.saturating_add(self.page_size));
        self.request_prefix(crate::backend::CHANGED_EMAILS, size.min(cap));
        true
    }
}

/// The text of `args`, or none without the memory for it.
fn made(args: std::fmt::Arguments<'_>) -> String {
    let admission = td_alloc::Alloc::UNLIMITED;
    td_alloc::format_in(&admission, args).unwrap_or_default()
}

/// Of a place in a search. Without the memory for it none that a server takes.
fn copy(place: &str) -> String {
    made(format_args!("{place}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use crate::backend::EmailMutationAction;
    use crate::jmap::types::{Email, EmailAddress, Mailbox, Next};

    fn make_email(id: &str, thread_id: &str) -> Email {
        Email {
            id: id.to_string(),
            thread_id: Some(thread_id.to_string()),
            from: None,
            to: None,
            cc: None,
            reply_to: None,
            subject: Some(format!("Subject {}", id)),
            received_at: Some("2025-01-01".to_string()),
            sent_at: None,
            preview: None,
            text_body: None,
            html_body: None,
            body_values: HashMap::new(),
            keywords: HashMap::new(),
            mailbox_ids: HashMap::new(),
            message_id: None,
            references: None,
            attachments: None,
            extra: HashMap::new(),
        }
    }

    fn make_mailboxes() -> Vec<Mailbox> {
        vec![
            Mailbox {
                id: "mbox-inbox".to_string(),
                name: "Inbox".to_string(),
                parent_id: None,
                role: Some("inbox".to_string()),
                total_emails: 10,
                unread_emails: 2,
                sort_order: 0,
            },
            Mailbox {
                id: "mbox-archive".to_string(),
                name: "Archive".to_string(),
                parent_id: None,
                role: Some("archive".to_string()),
                total_emails: 100,
                unread_emails: 0,
                sort_order: 0,
            },
            Mailbox {
                id: "mbox-trash".to_string(),
                name: "Trash".to_string(),
                parent_id: None,
                role: Some("trash".to_string()),
                total_emails: 5,
                unread_emails: 0,
                sort_order: 0,
            },
        ]
    }

    fn make_view() -> (EmailListView, mpsc::Receiver<BackendCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let mailboxes = make_mailboxes();
        let mut view = EmailListView::new(
            cmd_tx,
            "me@example.com".to_string(),
            "mbox-inbox".to_string(),
            "Inbox".to_string(),
            50,
            mailboxes,
            "Archive".to_string(),
            "Trash".to_string(),
            None,
        );
        view.loading = false;

        // Add emails: two in the same thread, one standalone
        let e1 = make_email("email-1", "thread-A");
        let e2 = make_email("email-2", "thread-A");
        let e3 = make_email("email-3", "thread-B");
        view.emails = vec![e1, e2, e3];
        view.total = Some(3);
        // thread-A has both its messages here, unread, so it is a
        // multi-email thread.
        view.thread_counts.insert("thread-A".to_string(), (2, 2));
        view.thread_counts.insert("thread-B".to_string(), (1, 1));

        (view, cmd_rx)
    }

    /// A reply asked for in the list and not answered before a message is
    /// opened is dropped: its answer builds no draft beneath the message.
    #[test]
    fn opening_a_message_drops_a_reply_not_yet_answered() {
        let (mut view, _commands) = make_view();
        view.cursor = 2;
        view.handle_key(Key::Char('r'), 10);
        assert!(view.pending_reply_request.is_some());
        assert!(matches!(
            view.handle_key(Key::Enter, 10),
            ViewAction::Push(_)
        ));
        let email = view.emails[2].clone();
        view.on_response(&BackendResponse::EmailForReply {
            id: email.id.clone(),
            result: Box::new(Ok(email)),
        });
        assert!(view.pending_compose.is_none());
    }

    #[test]
    fn a_pushed_refresh_defers_for_search_and_keeps_the_selected_message() {
        let (mut view, commands) = make_view();
        view.cursor = 1;
        view.search_mode = true;
        view.on_response(&BackendResponse::MailboxStateChanged);
        assert!(!view.refresh_changed_emails());
        assert!(commands.try_recv().is_err());
        view.search_mode = false;
        assert!(view.refresh_changed_emails());
        assert!(!view.refresh_changed_emails());
        assert!(matches!(
            commands.try_recv(),
            Ok(BackendCommand::QueryEmails { .. })
        ));
        let fresh = BackendResponse::Emails {
            pushed: true,
            mailbox_id: view.mailbox_id.clone(),
            emails: Ok(vec![
                make_email("arrival", "thread-C"),
                make_email("email-1", "thread-A"),
                make_email("email-2", "thread-A"),
            ]),
            total: Some(3),
            position: 0,
            loaded: 3,
            search_skipped: 0,
            search_next: None,
            filtered: false,
            search_id: None,
            thread_counts: HashMap::new(),
        };
        assert!(view.on_response(&fresh));
        assert_eq!(view.emails.get(view.cursor).unwrap().id, "email-2");
        assert_eq!(view.cursor, 2);
    }

    #[test]
    fn failed_or_capped_push_keeps_rows_selection_and_next_page() {
        let (mut view, commands) = make_view();
        view.cursor = 2;
        view.page_size = 3;
        view.next_query_position = 3;
        view.last_loaded_count = 3;
        view.total = Some(8);
        for result in [
            Err("read failed".to_string()),
            Ok(vec![make_email("arrival", "thread-C")]),
        ] {
            view.on_response(&BackendResponse::MailboxStateChanged);
            assert!(view.refresh_changed_emails());
            assert!(matches!(
                commands.try_recv(),
                Ok(BackendCommand::QueryEmails { position: 0, .. })
            ));
            let reply = BackendResponse::Emails {
                pushed: true,
                mailbox_id: view.mailbox_id.clone(),
                emails: result,
                total: None,
                position: 0,
                loaded: 1,
                search_skipped: 0,
                search_next: None,
                filtered: false,
                search_id: None,
                thread_counts: HashMap::new(),
            };
            view.on_response(&reply);
            assert_eq!(view.emails.len(), 3);
            assert_eq!(view.emails[view.cursor].id, "email-3");
            assert_eq!(
                (view.total, view.next_query_position, view.last_loaded_count),
                (Some(8), 3, 3)
            );
            assert!(view.error.is_none());
            assert!(view.can_load_more());
        }
        assert!(view.request_load_more());
        assert!(matches!(
            commands.try_recv(),
            Ok(BackendCommand::QueryEmails { position: 3, .. })
        ));
    }

    #[test]
    fn push_accepts_a_short_first_page_but_preserves_rows_at_the_advertised_cap() {
        let (mut view, _commands) = make_view();
        view.cursor = 2;
        view.next_query_position = 3;
        view.last_loaded_count = 3;
        let mut raw = td_json::json!({"accountId":"a","queryState":"q","position":0,"ids":["email-1","email-2"],"limit":2});
        let fresh = || vec![make_email("email-1", "t"), make_email("email-2", "t")];
        let reply = super::super::pushed_page(&view.mailbox_id, 50, raw.clone(), fresh());
        view.on_response(&reply);
        assert_eq!(view.emails.len(), 3);
        assert_eq!(view.emails[view.cursor].id, "email-3");
        raw.insert("limit", 4);
        view.on_response(&super::super::pushed_page(
            &view.mailbox_id,
            50,
            raw,
            fresh(),
        ));
        assert_eq!(view.total, Some(2));
        assert_eq!(view.emails.len(), 2);
        assert_eq!(view.emails[view.cursor].id, "email-2");
    }

    #[test]
    fn a_later_page_stays_in_place_during_push_and_idle_sync() {
        let (mut view, commands) = make_view();
        view.cursor = 2;
        view.next_query_position = 3;
        view.last_loaded_count = 1;
        view.on_response(&BackendResponse::MailboxStateChanged);
        assert!(!view.refresh_changed_emails());
        assert!(!view.trigger_idle_sync());
        assert!(commands.try_recv().is_err());
        assert_eq!(view.emails[view.cursor].id, "email-3");
    }

    /// Every row the scene's list names, in order.
    fn list_rows(scene: &Scene<'_>) -> Vec<Row> {
        match &scene.body {
            Body::List { total, row, .. } => (0..*total).map(|index| row(index)).collect(),
            Body::Text { .. } | Body::Edit { .. } | Body::Page { .. } => {
                panic!("the scene shows a list")
            }
        }
    }

    /// What the scene's text body says, wrapped for a wide pane.
    fn message(scene: &Scene<'_>) -> String {
        match &scene.body {
            Body::Text { text, .. } => text(60),
            Body::List { .. } | Body::Edit { .. } | Body::Page { .. } => {
                panic!("the scene shows a text")
            }
        }
    }

    /// Opening a message of a thread reads that message alone, so a
    /// delete there moves it and not the rest of its thread.
    #[test]
    fn read_only_open_preserves_unread_and_only_requests_body() {
        let (mut view, receiver) = make_view();
        while receiver.try_recv().is_ok() {}
        view.on_response(&BackendResponse::AccountReadOnly(true));
        assert!(matches!(
            view.handle_key(Key::Enter, 24),
            ViewAction::Push(_)
        ));
        assert!(
            matches!(receiver.try_recv(), Ok(BackendCommand::GetEmail { id }) if id == "email-1")
        );
        assert!(receiver.try_recv().is_err());
        assert!(view.emails.iter().all(EmailListView::is_unread));
        assert_eq!(view.thread_counts.get("thread-A"), Some(&(2, 2)));
    }

    #[test]
    fn enter_on_a_threads_message_opens_that_message_alone() {
        let (mut view, cmd_rx) = make_view();
        // email-1 is one of thread-A's two messages, both unread.
        view.cursor = 0;
        assert!(view.email_row(0).label.ends_with(" [0/2]"));

        let ViewAction::Push(mut opened) = view.handle_key(Key::Enter, 24) else {
            panic!("Enter opens the message");
        };
        let mut asked_for = Vec::new();
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                BackendCommand::GetEmail { id } => asked_for.push(id),
                BackendCommand::QueryThreadEmails { .. } => {
                    panic!("Enter should read one message, not its thread")
                }
                _ => {}
            }
        }
        assert_eq!(asked_for, ["email-1"]);
        // Opening it read it, and the thread's count on the list says so.
        assert!(view.email_row(1).label.ends_with(" [1/2]"));

        opened.on_response(&BackendResponse::EmailBody {
            id: "email-1".to_string(),
            result: Box::new(Ok(make_email("email-1", "thread-A"))),
        });
        assert_eq!(opened.scene().title, "Subject email-1");
        assert!(matches!(
            opened.handle_key(Key::Char('d'), 24),
            ViewAction::Pop
        ));
        let mut moved = Vec::new();
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let BackendCommand::MoveEmail {
                id, to_mailbox_id, ..
            } = cmd
            {
                moved.push((id, to_mailbox_id));
            }
        }
        assert_eq!(moved, [("email-1".to_string(), "mbox-trash".to_string())]);
    }

    #[test]
    fn archive_moves_the_selected_email() {
        let (mut view, cmd_rx) = make_view();
        // Cursor is on email-1, which is in thread-A (2 emails in thread)
        view.cursor = 0;

        view.handle_key(Key::Char('a'), 24);

        // Drain any QueryEmails from constructor, then find MoveEmail
        let mut found_move_email = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let BackendCommand::MoveEmail {
                id, to_mailbox_id, ..
            } = cmd
            {
                assert_eq!(id, "email-1");
                assert_eq!(to_mailbox_id, "mbox-archive");
                found_move_email = true;
            }
        }
        assert!(found_move_email, "expected MoveEmail command for archive");
    }

    #[test]
    fn delete_moves_the_selected_email() {
        let (mut view, cmd_rx) = make_view();
        view.cursor = 0;

        view.handle_key(Key::Char('d'), 24);

        let mut found_move_email = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let BackendCommand::MoveEmail {
                id, to_mailbox_id, ..
            } = cmd
            {
                assert_eq!(id, "email-1");
                assert_eq!(to_mailbox_id, "mbox-trash");
                found_move_email = true;
            }
        }
        assert!(found_move_email, "expected MoveEmail command for delete");
    }

    #[test]
    fn move_mode_moves_the_selected_email() {
        let (mut view, cmd_rx) = make_view();
        view.cursor = 0;

        // Refusal leaves the picker closed; only the caller's next allowance opens it.
        view.handle_key_in(&td_alloc::Alloc::new(0), Key::Char('m'), 24);
        assert!(view.move_source.is_none());
        view.handle_key_in(&td_alloc::Alloc::new(1), Key::Char('m'), 24);
        assert!(view.move_source.is_some());
        assert_eq!(view.desktop_view(), None);

        // Select the second mailbox (Archive) and confirm
        view.handle_key(Key::Char('n'), 24);
        view.handle_key(Key::Enter, 24);

        let mut found_move_email = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let BackendCommand::MoveEmail {
                id, to_mailbox_id, ..
            } = cmd
            {
                assert_eq!(id, "email-1");
                assert_eq!(to_mailbox_id, "mbox-archive");
                found_move_email = true;
            }
        }
        assert!(found_move_email, "expected MoveEmail command for move");
    }

    #[test]
    fn folder_picker_cannot_move_a_replacement_row_when_its_message_disappears() {
        let (mut view, cmd_rx) = make_view();
        view.cursor = 1;
        view.on_response(&BackendResponse::MailboxStateChanged);
        assert!(view.refresh_changed_emails());
        view.handle_key(Key::Char('m'), 24);
        view.handle_key(Key::Down, 24);
        let reply = BackendResponse::Emails {
            pushed: true,
            mailbox_id: view.mailbox_id.clone(),
            emails: Ok(vec![
                make_email("email-1", "thread-A"),
                make_email("other", "thread-B"),
            ]),
            total: Some(2),
            position: 0,
            loaded: 2,
            search_skipped: 0,
            search_next: None,
            filtered: false,
            search_id: None,
            thread_counts: HashMap::new(),
        };
        view.on_response(&reply);
        view.handle_key(Key::Enter, 24);
        assert!(!cmd_rx
            .try_iter()
            .any(|cmd| matches!(cmd, BackendCommand::MoveEmail { .. })));
    }

    /// A move made from a message closed since fails: the list left says
    /// so, under a view with no place for it too, and its own change with
    /// an answer still to come is left alone.
    #[test]
    fn a_failed_move_from_a_closed_message_is_said_and_undoes_nothing() {
        let (mut view, cmd_rx) = make_view();
        view.cursor = 0;
        view.handle_key(Key::Char('f'), 24);
        let flagged = view.emails.first().unwrap().id.clone();
        let own = cmd_rx
            .try_iter()
            .find_map(|cmd| match cmd {
                BackendCommand::SetEmailFlagged { op_id, .. } => Some(op_id),
                _ => None,
            })
            .unwrap();
        let shown = |stack: &super::super::ViewStack| {
            let scene = stack.top().unwrap().view.scene();
            let Body::List { row, .. } = scene.body else {
                panic!("the list");
            };
            (row(0).label.contains("F "), scene.status.into_owned())
        };
        let mut stack = super::super::ViewStack::new(Box::new(view), Some(0));
        let (before, _) = shown(&stack);
        let failed =
            |action: EmailMutationAction, op_id: u64, id: &str| BackendResponse::EmailMutation {
                op_id,
                id: id.to_string(),
                action,
                result: Err("refused".to_string()),
            };
        let moved = failed(EmailMutationAction::Move, u64::MAX, &flagged);
        assert!(!stack.handle_response(1, &moved), "another account's");
        assert!(stack.handle_response(0, &moved));
        let (after, status) = shown(&stack);
        assert!(status.starts_with("Move failed: refused"), "{status}");
        assert_eq!(after, before, "the flag stays");
        stack.push(Box::new(
            crate::ui::views::retention_preview::RetentionPreviewView::new(Vec::new()),
        ));
        let gone = failed(EmailMutationAction::Destroy, u64::MAX, &flagged);
        assert!(!stack.handle_response(0, &gone), "nothing on top changed");
        stack.pop();
        let (_, status) = shown(&stack);
        assert!(
            status.starts_with("Delete for good failed: refused"),
            "{status}"
        );
        // The list's own is still undone by its answer.
        let mine = failed(EmailMutationAction::SetFlagged(true), own, &flagged);
        assert!(stack.handle_response(0, &mine));
        assert_ne!(shown(&stack).0, before);
    }

    /// `D` in the deleted folder asks, and only `y` deletes, the message
    /// asked about: a list refreshed under the question deletes nothing.
    #[test]
    fn deleting_for_good_asks_and_takes_the_message_asked_about() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let mut view = EmailListView::new(
            cmd_tx,
            "me@example.com".to_string(),
            "mbox-trash".to_string(),
            "Trash".to_string(),
            50,
            make_mailboxes(),
            "Archive".to_string(),
            "Trash".to_string(),
            None,
        );
        view.loading = false;
        view.emails = vec![
            make_email("email-1", "thread-A"),
            make_email("email-2", "thread-B"),
        ];
        view.total = Some(2);
        let destroyed = || {
            cmd_rx
                .try_iter()
                .filter_map(|cmd| match cmd {
                    BackendCommand::DestroyEmail { id, mailbox_id, .. } => {
                        assert_eq!(mailbox_id.as_deref(), Some("mbox-trash"));
                        Some(id)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for refusal in [Key::Char('n'), Key::Escape, Key::Enter] {
            view.handle_key(Key::Char('D'), 24);
            let scene = view.scene();
            assert_eq!(scene.labels, super::super::DESTROY_LABELS);
            assert_eq!(scene.status, super::super::DESTROY_ASK);
            drop(scene);
            // A key meant for the list is no answer, and moves nothing.
            view.handle_key(Key::Char('j'), 24);
            assert_eq!(view.cursor, 0);
            assert!(view.desktop_view().is_none());
            view.handle_key(refusal, 24);
            assert_eq!(view.scene().labels, LIST_LABELS);
        }
        assert!(destroyed().is_empty());
        view.handle_key(Key::Char('D'), 24);
        view.emails.rotate_left(1);
        view.handle_key(Key::Char('y'), 24);
        assert!(destroyed().is_empty());
        assert!(view
            .scene()
            .status
            .starts_with(super::super::DESTROY_CHANGED));
        view.handle_key(Key::Char('D'), 24);
        view.handle_key(Key::Char('y'), 24);
        assert_eq!(destroyed(), ["email-2"]);
        assert_eq!(view.emails.len(), 1);
        // Elsewhere there is nothing to ask.
        view.mailbox_id = "mbox-inbox".to_string();
        view.mailbox_name = "Inbox".to_string();
        view.handle_key(Key::Char('D'), 24);
        view.handle_key(Key::Char('y'), 24);
        assert!(destroyed().is_empty());
        assert!(view
            .scene()
            .status
            .starts_with("Only messages in the deleted folder"));
    }

    /// Marking a message is told in the words of its key, as in an open
    /// message, not as the classifier's training.
    #[test]
    fn a_marked_message_is_said_marked() {
        let (mut view, _cmd_rx) = make_view();
        for (spam, result, said) in [
            (true, Ok(()), "Marked as spam"),
            (false, Ok(()), "Marked as not spam"),
            (
                true,
                Err("offline".to_string()),
                "Marking as spam failed: offline",
            ),
        ] {
            view.on_response(&BackendResponse::MessageTrained { spam, result });
            assert_eq!(view.status_message.as_deref(), Some(said));
        }
    }

    #[test]
    fn status_bar_shows_server_total_not_loaded_count() {
        let (mut view, _cmd_rx) = make_view();
        // Simulate: server says 150 total but only 3 loaded
        view.total = Some(150);
        assert_eq!(view.emails.len(), 3);

        assert!(
            view.scene().status.starts_with("1/150 |"),
            "Y should be server total (150), not loaded count (3)"
        );
    }

    #[test]
    fn status_bar_falls_back_to_loaded_count_when_no_total() {
        let (mut view, _cmd_rx) = make_view();
        view.total = None;

        assert!(
            view.scene().status.starts_with("1/3 |"),
            "Y should fall back to loaded count when total is None"
        );
    }

    #[test]
    fn archive_decrements_total() {
        let (mut view, _cmd_rx) = make_view();
        view.total = Some(10);
        view.cursor = 0;

        view.handle_key(Key::Char('a'), 24);

        assert_eq!(view.total, Some(9), "total should decrement after archive");
        assert_eq!(view.emails.len(), 2, "email should be removed from list");
    }

    #[test]
    fn delete_decrements_total() {
        let (mut view, _cmd_rx) = make_view();
        view.total = Some(10);
        view.cursor = 0;

        view.handle_key(Key::Char('d'), 24);

        assert_eq!(view.total, Some(9), "total should decrement after delete");
        assert_eq!(view.emails.len(), 2, "email should be removed from list");
    }

    fn make_email_with_seen(id: &str, seen: bool) -> Email {
        let mut email = make_email(id, &format!("thread-{}", id));
        if seen {
            email.keywords.insert("$seen".to_string(), true);
        }
        email
    }

    #[test]
    fn mark_read_advances_to_next_unread_below() {
        let (mut view, _cmd_rx) = make_view();
        // Set up: [unread, read, unread, read, unread]
        view.emails = vec![
            make_email_with_seen("e1", false),
            make_email_with_seen("e2", true),
            make_email_with_seen("e3", false),
            make_email_with_seen("e4", true),
            make_email_with_seen("e5", false),
        ];
        view.cursor = 0;

        // Mark e1 as read, should advance to e3 (next unread below)
        view.handle_key(Key::Char('u'), 24);
        assert_eq!(view.cursor, 2, "should advance to next unread below (e3)");
    }

    #[test]
    fn mark_read_scans_up_when_no_unread_below() {
        let (mut view, _cmd_rx) = make_view();
        // Set up: [unread, read, unread, read]
        view.emails = vec![
            make_email_with_seen("e1", false),
            make_email_with_seen("e2", true),
            make_email_with_seen("e3", false),
            make_email_with_seen("e4", true),
        ];
        view.cursor = 2;

        // Mark e3 as read; no unread below, should scan up to e1
        view.handle_key(Key::Char('u'), 24);
        assert_eq!(view.cursor, 0, "should scan up to unread above (e1)");
    }

    #[test]
    fn mark_read_stays_when_no_unread_anywhere() {
        let (mut view, _cmd_rx) = make_view();
        // Set up: [read, unread, read]
        view.emails = vec![
            make_email_with_seen("e1", true),
            make_email_with_seen("e2", false),
            make_email_with_seen("e3", true),
        ];
        view.cursor = 1;

        // Mark e2 as read; no other unread emails, cursor stays
        view.handle_key(Key::Char('u'), 24);
        assert_eq!(view.cursor, 1, "should stay on same email when no unread");
    }

    #[test]
    fn mark_unread_does_not_move_cursor() {
        let (mut view, _cmd_rx) = make_view();
        // Set up: [read, read, unread]
        view.emails = vec![
            make_email_with_seen("e1", true),
            make_email_with_seen("e2", true),
            make_email_with_seen("e3", false),
        ];
        view.cursor = 0;

        // Mark e1 as unread (it's already read), cursor should not move
        view.handle_key(Key::Char('u'), 24);
        assert_eq!(view.cursor, 0, "marking unread should not move cursor");
    }

    fn make_long_view() -> (EmailListView, mpsc::Receiver<BackendCommand>) {
        let (mut view, cmd_rx) = make_view();
        view.emails = (0..20)
            .map(|i| make_email(&format!("email-{i}"), &format!("thread-{i}")))
            .collect();
        view.total = Some(20);
        view.cursor = 0;
        (view, cmd_rx)
    }

    /// The list keeps the selection in view itself, so navigating only has
    /// to move the cursor the scene selects with.
    #[test]
    fn navigating_down_moves_the_cursor_the_list_selects() {
        let (mut view, _cmd_rx) = make_long_view();

        for _ in 0..8 {
            view.handle_key(Key::Char('n'), 12);
        }

        assert_eq!(view.cursor, 8);
        let scene = view.scene();
        match &scene.body {
            Body::List {
                total, selected, ..
            } => assert_eq!((*total, *selected), (20, 8)),
            Body::Text { .. } | Body::Edit { .. } | Body::Page { .. } => {
                panic!("the messages are a list")
            }
        }
    }

    #[test]
    fn navigating_up_moves_the_cursor_back() {
        let (mut view, _cmd_rx) = make_long_view();
        view.cursor = 8;

        view.handle_key(Key::Char('p'), 12);
        view.handle_key(Key::Char('p'), 12);

        assert_eq!(view.cursor, 6);
    }

    #[test]
    fn the_page_keys_move_by_the_rows_the_body_shows() {
        let (mut view, _cmd_rx) = make_long_view();

        view.handle_key(Key::PageDown, 5);
        assert_eq!(view.cursor, 5);
        view.handle_key(Key::PageDown, 5);
        assert_eq!(view.cursor, 10);
        view.handle_key(Key::PageUp, 5);
        assert_eq!(view.cursor, 5);
        view.handle_key(Key::PageDown, 100);
        assert_eq!(view.cursor, 19, "a page past the end stops on the last");
    }

    #[test]
    fn the_scene_titles_the_mailbox_and_names_every_row() {
        let (mut view, _cmd_rx) = make_view();
        let mut flagged = make_email("email-1", "thread-A");
        flagged.keywords.insert("$flagged".to_string(), true);
        flagged.subject = Some("Two\nlines".to_string());
        flagged.from = Some(vec![EmailAddress {
            name: Some("Ada Lovelace".to_string()),
            email: Some("ada@example.com".to_string()),
        }]);
        let mut scored = make_email("email-3", "thread-B");
        scored.keywords.insert("$seen".to_string(), true);
        scored.subject = None;
        scored.received_at = Some("2025-03-04T05:06:07Z".to_string());
        scored.from = Some(vec![EmailAddress {
            name: None,
            email: Some("bob@example.com".to_string()),
        }]);
        view.emails = vec![flagged, scored];
        view.total = Some(2);
        view.thread_counts.insert("thread-A".to_string(), (0, 2));
        view.spam_verdicts
            .insert("email-3".to_string(), "spam".to_string());

        let scene = view.scene();
        assert_eq!(scene.title, "Inbox (2 messages)");
        assert_eq!(scene.labels, LIST_LABELS);
        assert_eq!(scene.keys, LIST_KEYS);
        assert_eq!(scene.labels.len(), scene.keys.len());
        assert!(scene.entry.is_none());
        assert_eq!(
            list_rows(&scene),
            vec![
                Row {
                    // Flagged, one line, and two of the thread's two read.
                    label: "F Two lines [2/2]".to_string(),
                    meta: "Ada Lovelace · 2025-01-01".to_string(),
                    marked: true,
                },
                Row {
                    // Scored spam, no subject, and a thread of its own.
                    label: "S (no subject)".to_string(),
                    meta: "bob@example.com · 2025-03-04".to_string(),
                    marked: false,
                },
            ]
        );
    }

    #[test]
    fn the_title_says_what_was_searched_for_and_when_it_was_refreshed() {
        let (mut view, _cmd_rx) = make_view();
        view.active_search = Some("invoice".to_string());
        view.total = Some(7);
        assert_eq!(view.scene().title, "Inbox [search: invoice] (7 results)");
        view.total = None;
        assert_eq!(view.scene().title, "Inbox [search: invoice]");

        view.active_search = None;
        view.last_refreshed = Some(SystemTime::UNIX_EPOCH);
        let title = view.scene().title;
        assert!(title.starts_with("Inbox (refreshed "), "{title}");
    }

    #[test]
    fn a_press_on_a_row_selects_it_and_opens_it() {
        let (mut view, _cmd_rx) = make_view();

        view.handle_key(Key::Click(2), 10);
        assert_eq!(view.cursor, 2);
        assert!(view.pending_click);
        assert!(matches!(
            view.take_pending_action(),
            Some(ViewAction::Push(_))
        ));
        assert!(!view.pending_click, "the press is spent on the one open");

        // A press past the last row selects nothing.
        view.handle_key(Key::Click(9), 10);
        assert_eq!(view.cursor, 2);
        assert!(!view.pending_click);
    }

    #[test]
    fn desktop_rows_are_unavailable_during_and_after_a_failed_search() {
        let (mut view, _cmd_rx) = make_view();
        assert!(view.desktop_row_available());
        assert!(view.desktop_filter("new search".into()));
        assert!(!view.desktop_row_available());
        let old_search = view.search_id;
        assert!(view.desktop_filter("latest".into()));
        let reply = |search_id: Option<u64>, emails| BackendResponse::Emails {
            pushed: false,
            mailbox_id: "mbox-inbox".into(),
            emails,
            total: None,
            position: 0,
            loaded: 1,
            thread_counts: HashMap::new(),
            search_skipped: 0,
            search_next: None,
            filtered: search_id.is_some(),
            search_id,
        };
        for old in [None, old_search] {
            assert!(!view.on_response(&reply(old, Ok(vec![make_email("old", "thread-old")]))));
            assert!(view.loading);
            assert!(!view.desktop_row_available());
        }
        assert!(view.on_response(&reply(view.search_id, Err("failed".to_owned()))));
        assert!(!view.desktop_row_available());
        assert!(view.on_response(&reply(
            view.search_id,
            Ok(vec![make_email("new", "thread-new")])
        )));
        assert!(view.desktop_row_available());
    }

    #[test]
    fn a_page_from_a_closed_search_cannot_unlock_a_repeated_search() {
        let (mut view, commands) = make_view();
        assert!(view.desktop_filter("project".into()));
        let response = |search_id, position| BackendResponse::Emails {
            pushed: false,
            mailbox_id: "mbox-inbox".into(),
            emails: Ok(vec![make_email("result", "thread")]),
            total: Some(3),
            position,
            loaded: 1,
            thread_counts: HashMap::new(),
            search_skipped: 0,
            search_next: None,
            filtered: true,
            search_id,
        };
        assert!(view.on_response(&response(view.search_id, 0)));
        assert!(view.request_load_more());
        let Some(BackendCommand::QueryEmails {
            search_id,
            position,
            ..
        }) = commands.try_iter().last()
        else {
            panic!()
        };
        assert_eq!(position, 1);
        drop(view);
        let (mut reopened, _commands) = make_view();
        assert!(reopened.desktop_filter("project".into()));
        assert!(!reopened.on_response(&response(search_id, position)));
        assert!(reopened.loading && !reopened.desktop_row_available());
        assert!(reopened.on_response(&response(reopened.search_id, 0)));
        assert!(reopened.desktop_row_available());
        assert_eq!(reopened.emails.len(), 1);
    }

    #[test]
    fn searching_shows_the_entry_over_the_messages() {
        let (mut view, _cmd_rx) = make_view();
        assert_eq!(view.desktop_view(), Some("email_list"));
        view.handle_key(Key::Char('s'), 10);
        assert_eq!(view.desktop_view(), Some("search"));
        view.handle_key(Key::Char('h'), 10);
        view.handle_key(Key::Char('i'), 10);

        {
            let scene = view.scene();
            let entry = scene.entry.as_ref().expect("the search entry");
            assert_eq!((entry.placeholder, entry.text), ("Search", "hi"));
            assert_eq!(scene.labels, SEARCH_LABELS);
            assert_eq!(scene.keys, SEARCH_KEYS);
            assert_eq!(
                list_rows(&scene).len(),
                3,
                "the messages stay under the entry"
            );
        }

        view.handle_key(Key::Escape, 10);
        assert!(view.scene().entry.is_none());
    }

    #[test]
    fn moving_lists_the_mailboxes_and_a_press_picks_one() {
        let (mut view, _cmd_rx) = make_view();
        view.mailboxes[2].name = "Tra\nsh".to_string();
        view.mailboxes[2].parent_id = Some("mbox-archive".to_string());
        view.handle_key(Key::Char('m'), 10);
        view.handle_key(Key::Click(2), 10);

        let scene = view.scene();
        assert_eq!(scene.labels, MOVE_LABELS);
        assert_eq!(scene.keys, MOVE_KEYS);
        assert!(scene.entry.is_none());
        assert_eq!(
            list_rows(&scene)
                .iter()
                .map(|row| row.label.clone())
                .collect::<Vec<_>>(),
            vec!["Inbox", "Archive", "Archive/Tra sh"]
        );
        match &scene.body {
            Body::List { selected, .. } => assert_eq!(*selected, 2),
            Body::Text { .. } | Body::Edit { .. } | Body::Page { .. } => {
                panic!("the mailbox picker is a list")
            }
        }
        assert!(scene.status.starts_with("Move to mailbox: 3/3 |"));
    }

    #[test]
    fn a_list_with_nothing_to_show_says_so_in_the_pane() {
        let (mut view, _cmd_rx) = make_view();
        view.emails.clear();
        view.total = Some(0);
        assert_eq!(message(&view.scene()), "No messages.");

        view.error = Some("Failed to fetch emails: no route to host".to_string());
        assert_eq!(
            message(&view.scene()),
            "Failed to fetch emails: no route to host"
        );

        view.error = None;
        view.loading = true;
        assert_eq!(message(&view.scene()), "Loading emails...");
        assert_eq!(view.scene().status, "Loading... | q:back");
    }
    #[test]
    fn first_summary_preview_keeps_pagination_pending_until_the_final_response() {
        let (mut view, _) = make_view();
        view.emails.clear();
        view.thread_counts.clear();
        view.loading = true;
        view.next_query_position = 0;
        view.last_loaded_count = 0;
        let preview = BackendResponse::EmailListPreview {
            mailbox_id: view.mailbox_id.clone(),
            emails: vec![make_email("preview", "preview-thread")],
            total: Some(100),
        };
        assert!(view.on_response(&preview));
        assert_eq!(view.emails.len(), 1);
        assert!(view.loading);
        assert!(!view.can_load_more());
        assert_eq!(view.next_query_position, 0);
        assert_eq!(view.last_loaded_count, 0);
        assert!(view.last_refreshed.is_none());
        let final_response = BackendResponse::Emails {
            pushed: false,
            filtered: false,
            search_id: None,
            search_skipped: 0,
            search_next: None,
            mailbox_id: view.mailbox_id.clone(),
            emails: Ok(vec![make_email("final", "final-thread")]),
            total: Some(100),
            position: 0,
            loaded: 50,
            thread_counts: HashMap::from([("final-thread".into(), (1, 1))]),
        };
        assert!(view.on_response(&final_response));
        assert_eq!(
            view.emails.first().map(|email| email.id.as_str()),
            Some("final")
        );
        assert!(!view.loading);
        assert_eq!(view.next_query_position, 50);
        assert!(view.last_refreshed.is_some());
        assert_eq!(view.thread_counts.get("final-thread"), Some(&(1, 1)));
    }

    #[test]
    fn a_preview_does_not_replace_existing_rows_or_a_filtered_query() {
        let (mut view, _) = make_view();
        view.loading = true;
        let preview = BackendResponse::EmailListPreview {
            mailbox_id: view.mailbox_id.clone(),
            emails: vec![make_email("preview", "preview-thread")],
            total: Some(100),
        };
        assert!(!view.on_response(&preview));
        assert_eq!(view.emails.len(), 3);
        view.emails.clear();
        view.active_search = Some("search".into());
        assert!(!view.on_response(&preview));
        assert!(view.emails.is_empty());
        view.active_search = None;
        let foreign = BackendResponse::EmailListPreview {
            mailbox_id: "another-folder".into(),
            emails: vec![make_email("foreign", "foreign-thread")],
            total: Some(1),
        };
        assert!(!view.on_response(&foreign));
        assert!(view.emails.is_empty());
    }

    /// The folder shown marked read shows every message read; another
    /// folder's answer, or a refusal, leaves them as they were.
    #[test]
    fn a_folder_marked_read_shows_its_messages_read() {
        let (mut view, _receiver) = make_view();
        let marked =
            |mailbox_id: &str, result: Result<(), String>| BackendResponse::MailboxMarkedRead {
                mailbox_id: mailbox_id.to_string(),
                mailbox_name: "Inbox".to_string(),
                updated: 3,
                result,
            };
        assert!(!view.on_response(&marked("mbox-archive", Ok(()))));
        assert!(!view.on_response(&marked("mbox-inbox", Err("refused".into()))));
        assert!(view.emails.iter().all(EmailListView::is_unread));
        assert!(view.on_response(&marked("mbox-inbox", Ok(()))));
        assert!(!view.emails.iter().any(EmailListView::is_unread));
        assert_eq!(view.thread_counts.get("thread-A"), Some(&(0, 2)));
        assert_eq!(view.thread_counts.get("thread-B"), Some(&(0, 1)));
    }

    #[test]
    fn a_late_mutation_from_a_closed_thread_cannot_undo_a_list_write() {
        let (mut view, receiver) = make_view();
        let Some(ViewAction::Push(mut thread)) = view.open_thread_list(true) else {
            panic!("expected a thread");
        };
        thread.on_response(&BackendResponse::ThreadEmails {
            thread_id: "thread-A".into(),
            emails: Ok(vec![make_email("email-1", "thread-A")]),
        });
        thread.handle_key(Key::Char('f'), 10);
        let late = receiver
            .try_iter()
            .find_map(|command| match command {
                BackendCommand::SetEmailFlagged { op_id, id, flagged } => {
                    Some(BackendResponse::EmailMutation {
                        op_id,
                        id,
                        action: EmailMutationAction::SetFlagged(flagged),
                        result: Err("thread refused".into()),
                    })
                }
                _ => None,
            })
            .unwrap();
        drop(thread);
        view.cursor = 1;
        view.handle_key(Key::Char('f'), 10);
        assert!(!view.on_response(&late));
        assert!(EmailListView::is_flagged(view.emails.get(1).unwrap()));
        let BackendCommand::SetEmailFlagged { op_id, id, flagged } = receiver.try_recv().unwrap()
        else {
            panic!("expected a flag write");
        };
        let BackendResponse::EmailMutation {
            op_id: thread_id, ..
        } = late
        else {
            panic!("expected a thread reply");
        };
        assert_ne!(op_id, thread_id);
        assert!(!view.on_response(&BackendResponse::EmailMutation {
            op_id,
            id: "email-1".into(),
            action: EmailMutationAction::SetFlagged(flagged),
            result: Err("wrong message".into()),
        }));
        assert!(view.on_response(&BackendResponse::EmailMutation {
            op_id,
            id,
            action: EmailMutationAction::SetFlagged(flagged),
            result: Err("list refused".into()),
        }));
        assert!(!EmailListView::is_flagged(view.emails.get(1).unwrap()));
    }

    #[test]
    fn preview_completion_preserves_keyword_actions_and_their_results() {
        for succeed in [false, true] {
            let (mut view, _receiver) = make_view();
            view.emails.clear();
            view.thread_counts.clear();
            view.loading = true;
            let preview = BackendResponse::EmailListPreview {
                mailbox_id: view.mailbox_id.clone(),
                emails: vec![make_email("preview", "preview-thread")],
                total: Some(1),
            };
            assert!(view.on_response(&preview));
            view.handle_key(Key::Char('f'), 24);
            assert!(view.open_single_email().is_some());
            let operations: Vec<_> = view
                .pending_write_ops
                .iter()
                .map(|(id, operation)| {
                    (
                        *id,
                        match operation {
                            PendingWriteOp::Flag { .. } => EmailMutationAction::SetFlagged(true),
                            PendingWriteOp::Seen { .. } => EmailMutationAction::MarkRead,
                            PendingWriteOp::Move { .. } => panic!("unexpected move"),
                        },
                    )
                })
                .collect();
            assert_eq!(operations.len(), 2);
            let completed = BackendResponse::Emails {
                pushed: false,
                filtered: false,
                search_id: None,
                search_skipped: 0,
                search_next: None,
                mailbox_id: view.mailbox_id.clone(),
                emails: Ok(vec![make_email("preview", "preview-thread")]),
                total: Some(1),
                position: 0,
                loaded: 1,
                thread_counts: HashMap::from([("preview-thread".into(), (1, 1))]),
            };
            assert!(view.on_response(&completed));
            assert!(view
                .emails
                .first()
                .is_some_and(|email| email.keywords.contains_key("$flagged")
                    && email.keywords.contains_key("$seen")));
            assert_eq!(view.thread_counts.get("preview-thread"), Some(&(0, 1)));
            for (op_id, action) in operations {
                assert!(view.on_response(&BackendResponse::EmailMutation {
                    op_id,
                    id: "preview".into(),
                    action,
                    result: if succeed {
                        Ok(crate::backend::WriteState::Confirmed)
                    } else {
                        Err("refused".into())
                    },
                }));
            }
            assert!(view.pending_write_ops.is_empty());
            let email = view.emails.first().unwrap();
            assert_eq!(email.keywords.contains_key("$flagged"), succeed);
            assert_eq!(email.keywords.contains_key("$seen"), succeed);
            assert_eq!(
                view.thread_counts.get("preview-thread"),
                Some(&(usize::from(!succeed), 1))
            );
            if !succeed {
                assert!(view
                    .status_message
                    .as_ref()
                    .is_some_and(|message| message.contains("refused")));
            }
        }
    }

    #[test]
    fn a_search_in_steps_shows_what_is_found_and_goes_on_by_itself() {
        let (mut view, commands) = make_view();
        view.page_size = 3;
        view.total = None;
        view.emails.clear();
        assert!(view.desktop_filter("in".into()));
        let asked = || {
            let Some(BackendCommand::QueryEmails {
                page_size,
                position,
                search_from,
                ..
            }) = commands.try_iter().last()
            else {
                return None;
            };
            Some((page_size, position, search_from))
        };
        let id = view.search_id;
        let answer = move |position, ids: &[&str], skipped, next: Option<&str>| {
            let emails = ids.iter().map(|id| make_email(id, id)).collect();
            BackendResponse::Emails {
                pushed: false,
                mailbox_id: "mbox-inbox".into(),
                emails: Ok(emails),
                total: None,
                position,
                loaded: ids.len() as u32,
                thread_counts: HashMap::new(),
                search_skipped: skipped,
                search_next: next.map(|place| Next::At(place.into())),
                filtered: true,
                search_id: id,
            }
        };
        let place = |place: &str| Some(place.to_string());
        assert_eq!(asked(), Some((3, 0, None)));
        // Nothing yet is not nothing at all.
        assert!(view.on_response(&answer(0, &[], 1, Some("a"))));
        assert_eq!(asked(), Some((3, 0, place("a"))));
        let body = |view: &EmailListView| match view.scene().body {
            Body::Text { text, .. } => text(10_000),
            _ => panic!("expected a text body"),
        };
        assert!(body(&view).contains("nothing found so far"));
        assert!(!view.can_load_more());
        assert!(view.on_response(&answer(0, &["one"], 0, Some("b"))));
        assert_eq!(asked(), Some((2, 1, place("b"))));
        // What is there can be read, and says what is missing.
        assert!(view.desktop_row_available());
        assert!(view.title().contains("(searching, 1 found so far)"));
        assert!(view.title().starts_with("Results incomplete: 1"));
        view.changed = true;
        assert!(!view.refresh_changed_emails());
        assert!(view.on_response(&answer(1, &["two", "three"], 2, Some("c"))));
        // The page is there, so the next is asked for by the person.
        assert_eq!(asked(), None);
        assert!(!view.title().contains("searching"));
        assert!(view.title().starts_with("Results incomplete: 3"));
        assert!(view.request_load_more());
        assert_eq!(asked(), Some((3, 3, place("c"))));
        assert!(view.on_response(&answer(3, &["four"], 0, Some("d"))));
        assert_eq!(asked(), Some((2, 4, place("d"))));
        // A failure leaves what was found, and the place to go on from.
        let mut failed = answer(4, &[], 0, None);
        if let BackendResponse::Emails { emails, .. } = &mut failed {
            *emails = Err("offline".into());
        }
        assert!(view.on_response(&failed));
        assert_eq!((asked(), view.emails.len()), (None, 4));
        assert!(view.status().contains("Search stopped: offline"));
        assert!(view.request_load_more());
        assert_eq!(asked(), Some((3, 4, place("d"))));
        assert!(view.on_response(&answer(4, &[], 0, None)));
        assert_eq!((asked(), view.can_load_more()), (None, false));
        assert_eq!(view.emails.len(), 4);
        // An answer to a search that was left does not go on with it.
        view.active_search = None;
        view.request_refresh("test");
        assert_eq!(asked(), Some((3, 0, None)));
        assert!(!view.on_response(&answer(4, &["five"], 0, Some("e"))));
        assert_eq!(asked(), None);
    }

    /// The view's answer to its search, of a server that takes it in steps.
    fn step_answer(view: &EmailListView, ids: &[&str], next: Next) -> BackendResponse {
        BackendResponse::Emails {
            pushed: false,
            mailbox_id: "mbox-inbox".into(),
            emails: Ok(ids.iter().map(|id| make_email(id, id)).collect()),
            total: None,
            position: view.next_query_position,
            loaded: ids.len() as u32,
            thread_counts: HashMap::new(),
            search_skipped: 0,
            search_next: Some(next),
            filtered: true,
            search_id: view.search_id,
        }
    }

    /// Where the searches asked for since the last call begin.
    fn searches(commands: &mpsc::Receiver<BackendCommand>) -> Vec<(u32, Option<String>)> {
        let begins = |command| match command {
            BackendCommand::QueryEmails {
                position,
                search_from,
                ..
            } => Some((position, search_from)),
            _ => None,
        };
        commands.try_iter().filter_map(begins).collect()
    }

    /// A search that found `ids` in its first step and goes on from `a`.
    fn searching(ids: &[&str]) -> (EmailListView, mpsc::Receiver<BackendCommand>) {
        let (mut view, commands) = make_view();
        view.emails.clear();
        view.total = None;
        assert!(view.desktop_filter("in".into()));
        let first = step_answer(&view, ids, Next::At("a".into()));
        assert!(view.on_response(&first));
        let place = Some("a".to_string());
        assert_eq!(searches(&commands), [(0, None), (ids.len() as u32, place)]);
        (view, commands)
    }

    /// The same search, stopped by a failure.
    fn stopped(ids: &[&str]) -> (EmailListView, mpsc::Receiver<BackendCommand>) {
        let (mut view, commands) = searching(ids);
        let mut failed = step_answer(&view, &[], Next::End);
        if let BackendResponse::Emails { emails, .. } = &mut failed {
            *emails = Err("offline".into());
        }
        assert!(view.on_response(&failed));
        assert!(view.status().contains("Search stopped"));
        (view, commands)
    }

    #[test]
    fn what_is_done_beside_a_search_leaves_it_where_it_is() {
        let mark = |view: &mut EmailListView, key| {
            view.handle_key(key, 10);
            let ops: Vec<_> = view.pending_write_ops.keys().copied().collect();
            assert_eq!(ops.len(), 1, "{key:?}");
            view.on_response(&BackendResponse::EmailMutation {
                op_id: ops[0],
                id: "one".into(),
                action: EmailMutationAction::MarkRead,
                result: Ok(crate::backend::WriteState::Confirmed),
            });
            assert!(view.pending_write_ops.is_empty(), "{key:?}");
        };
        type Act<'a> = (&'a str, &'a dyn Fn(&mut EmailListView));
        let acts: &[Act] = &[
            ("idle", &|view| assert!(!view.trigger_idle_sync())),
            ("new mail", &|view| {
                view.on_response(&BackendResponse::MailboxStateChanged);
                assert!(!view.refresh_changed_emails());
            }),
            ("read", &|view| mark(view, Key::Char('u'))),
            ("flag", &|view| mark(view, Key::Char('f'))),
            ("delete", &|view| {
                mark(view, Key::Char('d'));
                assert!(view.emails.is_empty());
            }),
            ("read all", &|view| {
                view.on_response(&BackendResponse::MailboxMarkedRead {
                    mailbox_id: "mbox-inbox".into(),
                    mailbox_name: "Inbox".into(),
                    updated: 1,
                    result: Ok(()),
                });
            }),
            ("open", &|view| {
                assert!(matches!(
                    view.handle_key(Key::Enter, 10),
                    ViewAction::Push(_)
                ));
            }),
            ("move question", &|view| {
                view.handle_key(Key::Char('m'), 10);
                assert!(!view.trigger_idle_sync());
                view.handle_key(Key::Escape, 10);
            }),
            ("search line left", &|view| {
                view.handle_key(Key::Char('s'), 10);
                view.handle_key(Key::Escape, 10);
            }),
        ];
        for (name, act) in acts {
            for run in [true, false] {
                let (mut view, commands) = if run {
                    searching(&["one"])
                } else {
                    stopped(&["one"])
                };
                let id = view.search_id;
                act(&mut view);
                assert_eq!(searches(&commands), [], "{name}");
                assert_eq!(view.search_id, id, "{name}");
                if !run {
                    assert!(view.request_load_more(), "{name}");
                    let place = Some("a".to_string());
                    assert_eq!(searches(&commands), [(1, place)], "{name}");
                }
                let answer = step_answer(&view, &["two"], Next::At("b".into()));
                assert!(view.on_response(&answer), "{name}");
                let place = Some("b".to_string());
                assert_eq!(searches(&commands), [(2, place)], "{name}");
                assert_eq!(view.emails.last().unwrap().id, "two", "{name}");
            }
        }
    }

    #[test]
    fn a_search_begins_anew_once_where_the_person_asks_for_it() {
        let acts: [&dyn Fn(&mut EmailListView); 2] = [
            &|view| {
                view.handle_key(Key::Char('g'), 10);
            },
            // It moved messages of the list.
            &|view| {
                view.on_response(&BackendResponse::RulesRun {
                    mailbox_id: "mbox-inbox".into(),
                    mailbox_name: "Inbox".into(),
                    result: Ok(crate::backend::RulesRunResult {
                        scanned: 1,
                        matched_rules: 1,
                        actions: 1,
                    }),
                });
            },
        ];
        for act in acts {
            for run in [true, false] {
                let (mut view, commands) = if run { searching(&[]) } else { stopped(&[]) };
                let late = step_answer(&view, &["late"], Next::At("b".into()));
                act(&mut view);
                assert_eq!(searches(&commands), [(0, None)]);
                assert!(!view.on_response(&late), "of the search before");
                assert_eq!(searches(&commands), []);
                let first = step_answer(&view, &["one"], Next::At("c".into()));
                assert!(view.on_response(&first));
                assert_eq!(searches(&commands), [(1, Some("c".to_string()))]);
                assert!(!view.trigger_idle_sync());
            }
        }
    }

    #[test]
    fn a_search_that_took_steps_is_not_repeated_when_idle() {
        for ids in [&[][..], &["one"]] {
            let (mut view, commands) = searching(&[]);
            assert!(view.on_response(&step_answer(&view, ids, Next::End)));
            assert!(!view.trigger_idle_sync());
            view.changed = true;
            assert!(!view.refresh_changed_emails());
            assert_eq!(searches(&commands), []);
            // Asked for anew, it is one of a single step now.
            view.handle_key(Key::Char('g'), 10);
            assert!(view.on_response(&step_answer(&view, ids, Next::End)));
            assert_eq!(searches(&commands), [(0, None)]);
            assert!(view.trigger_idle_sync());
        }
        // One that needed a single step is, as before.
        let (mut view, commands) = make_view();
        assert!(view.desktop_filter("in".into()));
        assert!(view.on_response(&step_answer(&view, &["one"], Next::End)));
        assert_eq!(searches(&commands), [(0, None)]);
        assert!(view.trigger_idle_sync());
        assert_eq!(searches(&commands), [(0, None)]);
    }

    #[test]
    fn a_full_page_is_the_last_where_the_server_says_so() {
        for (next, more) in [
            (Some(Next::End), false),
            (Some(Next::At("a".into())), true),
            // A server that does not take steps says neither.
            (None, true),
        ] {
            let (mut view, commands) = make_view();
            view.page_size = 2;
            assert!(view.desktop_filter("in".into()));
            let mut answer = step_answer(&view, &["one", "two"], Next::End);
            if let BackendResponse::Emails { search_next, .. } = &mut answer {
                *search_next = next;
            }
            assert!(view.on_response(&answer));
            assert_eq!(searches(&commands).len(), 1);
            view.cursor = 1;
            view.handle_key(Key::Down, 10);
            view.handle_key(Key::Char('l'), 10);
            assert_eq!(searches(&commands).len(), usize::from(more));
        }
    }

    #[test]
    fn a_refresh_that_is_not_finished_leaves_the_list() {
        let (mut view, commands) = make_view();
        view.active_search = Some("in".into());
        view.next_query_position = 3;
        view.last_loaded_count = 3;
        view.changed = true;
        assert!(view.refresh_changed_emails());
        let reply = BackendResponse::Emails {
            pushed: true,
            mailbox_id: "mbox-inbox".into(),
            emails: Ok(vec![make_email("new", "new")]),
            total: None,
            position: 0,
            loaded: 1,
            thread_counts: HashMap::new(),
            search_skipped: 0,
            search_next: Some(Next::At("a".into())),
            filtered: true,
            search_id: view.search_id,
        };
        assert_eq!(commands.try_iter().count(), 1);
        assert!(view.on_response(&reply));
        assert_eq!((view.emails.len(), view.total), (3, Some(3)));
        assert_eq!(commands.try_iter().count(), 0);
    }
    #[test]
    fn incomplete_search_keeps_matches_and_warning_across_pages() {
        let (mut view, _) = make_view();
        view.active_search = Some("invoice".into());
        let response = |position, skipped, emails| BackendResponse::Emails {
            pushed: false,
            mailbox_id: view.mailbox_id.clone(),
            emails: Ok(emails),
            total: None,
            position,
            loaded: 1,
            thread_counts: HashMap::new(),
            search_skipped: skipped,
            search_next: None,
            filtered: true,
            search_id: None,
        };
        let first = response(0, 2, vec![make_email("one", "thread-one")]);
        let next = response(1, 2, vec![make_email("two", "thread-two")]);
        let empty = response(0, 3, Vec::new());
        let complete = response(0, 0, vec![make_email("one", "thread-one")]);
        assert!(view.on_response(&first));
        assert_eq!(view.emails.len(), 1);
        assert!(view.title().starts_with("Results incomplete: 2"));
        assert!(view.error.is_none());
        assert!(view.on_response(&next));
        assert_eq!(view.emails.len(), 2);
        assert!(view.title().starts_with("Results incomplete: 2"));
        assert!(view.on_response(&empty));
        assert!(view.title().starts_with("Results incomplete: 3"));
        assert!(view.emails.is_empty());
        assert!(view.on_response(&complete));
        assert!(!view.title().contains("Results incomplete"));
    }
}
