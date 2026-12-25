//! The reader's views over the widget window: the toolkit's lists for
//! the feeds, the articles and an article's links, td-ui's read-only editor
//! document pane for an article and a log window, a search field, an
//! action bar and a status row, laid out over the surface each frame.
//! The window owns the Wayland connection and the key list `?` asks it
//! to show; the app owns every view and the pane's controller. A press
//! in the pane is handed on at the pointer's pixel as both the caret and
//! the cell coordinate, as the toolkit's replay does, so the caret lands
//! before the glyph under the pointer rather than at its nearer edge.

mod input;
pub mod views;
mod window;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;

use td_ui::chrome::{Bar, Item, List, Status, Strip, TabHit, TextEntry, ROW};
use td_ui::editor::{Controller, Event, Outcome, PointerPhase as PanePhase};
use td_ui::editor_clipboard::Snapshot;
use td_ui::editor_model::TabId;
use td_ui::entry_model::{Action as Edit, EntryModel, Outcome as Edited, Refusal as Unfit};
use td_ui::keys::{self, Section};
use td_ui::raster::{Composition, Draw, Primitive, Raster, Rect, Surface, PAPER};
use td_ui::window::{Clipboard, Input, PointerPhase};

use crate::backend::{ArticleSelection, BackendCommand, BackendResponse, FeedRefreshReport};
use crate::cache::{Cache, NOT_KEPT};
use crate::config::Config;
use crate::feed::{datetime_sort_key, normalize_datetime_to_local, Article, ArticleHead};
use crate::keybindings;

use input::Key;
pub use window::run;

/// The rows a page key moves a list's selection or a pane's window by
/// when the layout has none to say: the terminal's fifteen.
const PAGE_ROWS: usize = 15;

/// The status row once the worker's thread has ended.
const WORKER_GONE: &str = "td-news can no longer save or refresh. Close it and open it again.";

/// The status row for a refresh asked for under `--offline`.
const OFFLINE: &str = "Offline: nothing is fetched. Start td-news without --offline to refresh.";

/// The most a search holds.
const SEARCH_BYTES: usize = 1 << 10;

/// What one rendering of an article's HTML, and the scan for its links,
/// may read and build: at their worst, with the pane's copy, some 33 MB
/// beyond the article itself, under the 128 MiB jail beside td-news's own
/// 46-91 MB (README.md, "Memory").
const HTML_LIMITS: td_html::Limits = td_html::Limits {
    input: 256 << 10,
    output: 6 << 20,
};

#[derive(Clone)]
struct FeedRow {
    name: String,
    url: String,
    hashes: Vec<String>,
    unread: usize,
    last_updated: Option<String>,
    last_error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    FeedList,
    ArticleList,
    Article,
    Log,
}

#[derive(Clone)]
enum FeedScope {
    All,
    Unread,
    Feed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogTab {
    News,
    Debug,
}

/// What is known of a log's lines: the length counted so far, the
/// newlines in it, and whether it ended in one, so a log that grew is
/// counted onward from where the last count stopped.
#[derive(Clone, Copy)]
struct LogCount {
    len: u64,
    newlines: usize,
    ends_with_newline: bool,
}

impl LogCount {
    const NONE: LogCount = LogCount {
        len: 0,
        newlines: 0,
        ends_with_newline: true,
    };

    /// Lines as `str::lines` counts them: an unterminated last line is one.
    fn total(self) -> usize {
        self.newlines + usize::from(self.len > 0 && !self.ends_with_newline)
    }
}

fn log_tab_index(tab: LogTab) -> usize {
    match tab {
        LogTab::News => 0,
        LogTab::Debug => 1,
    }
}

/// What the document pane holds, so a frame reloads it only when what it
/// should show changed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PaneText {
    None,
    NoArticle,
    Article {
        hash: String,
        columns: usize,
    },
    Log {
        tab: usize,
        start: usize,
        rows: usize,
        columns: usize,
        total: Option<usize>,
    },
}

/// The action bar's labels for a view, and the key each stands for; a
/// click on a label is that key.
const FEED_LABELS: &[&str] = &[
    "Open",
    "Refresh",
    "Refresh all",
    "Mark read",
    keys::BUTTON,
    "Quit",
];
const FEED_KEYS: &[Key] = &[
    Key::Enter,
    Key::Char('g'),
    Key::Char('G'),
    Key::Char('u'),
    Key::Char('?'),
    Key::Char('q'),
];
const ARTICLE_LIST_LABELS: &[&str] = &[
    "Back",
    "Refresh",
    "Refresh all",
    "Read, next",
    "Digest",
    "Open link",
    keys::BUTTON,
];
const ARTICLE_LIST_KEYS: &[Key] = &[
    Key::Char('q'),
    Key::Char('g'),
    Key::Char('G'),
    Key::Char('u'),
    Key::Char('H'),
    Key::Char('o'),
    Key::Char('?'),
];
const ARTICLE_LABELS: &[&str] = &[
    "Back",
    "Previous",
    "Next",
    "Links",
    "Open link",
    "Toggle read",
    keys::BUTTON,
];
const ARTICLE_KEYS: &[Key] = &[
    Key::Char('q'),
    Key::Char('p'),
    Key::Char('n'),
    Key::Char('b'),
    Key::Char('o'),
    Key::Char('u'),
    Key::Char('?'),
];
const LINKS_LABELS: &[&str] = &["Cancel", "Open", keys::BUTTON];
const LINKS_KEYS: &[Key] = &[Key::Char('q'), Key::Enter, Key::Char('?')];
const LOG_LABELS: &[&str] = &["Back", "News", "Debug", keys::BUTTON];
const LOG_KEYS: &[Key] = &[
    Key::Char('q'),
    Key::Char('n'),
    Key::Char('d'),
    Key::Char('?'),
];

/// The frame's regions, laid out over the surface for the view: the
/// action bar, then the view's body between it and the status row.
struct Layout {
    bar: Bar<'static>,
    search: Option<TextEntry>,
    list: Option<List>,
    strip: Option<Strip>,
    pane: Option<Rect>,
    status: Status,
}

/// What the reader acts on: the open article, or the list's selected one.
struct Current<'a> {
    hash: &'a String,
    link: &'a String,
    published: Option<&'a str>,
    read: bool,
}

struct App {
    view: View,
    /// Under `--offline`, where no refresh is asked of the worker.
    offline: bool,
    /// Whether `?` asked the window to show its key list.
    show_keys: bool,
    feeds: Vec<FeedRow>,
    selected_feed: usize,
    feed_first: usize,
    selected_article: usize,
    article_first: usize,
    selected_feed_scope: Option<FeedScope>,
    /// The scope's articles without their texts, which stay in the store.
    articles: Vec<ArticleHead>,
    /// The places in `articles` the search shows, all of them without one;
    /// `refilter` keeps it.
    visible: Vec<usize>,
    /// The article shown, whole, read from the store as it was opened;
    /// none when the store no longer had it.
    open_article: Option<Article>,
    search: EntryModel,
    /// Whether the search field has the keys.
    search_mode: bool,
    /// Whether a press in the search field began a drag it still receives.
    search_drag: bool,
    /// Whether the search asked for the clipboard's text, asked once the
    /// chord is handled, as `copy` is offered.
    paste: bool,
    admission: td_alloc::Alloc,
    status: std::borrow::Cow<'static, str>,
    last_updated: Option<String>,
    /// The surface the window last laid the reader out for.
    surface: Surface,
    log_tab: LogTab,
    /// The first log line asked for; `usize::MAX` follows the log's end.
    log_scroll: usize,
    /// The first line the last frame showed: `log_scroll` clamped.
    log_start: usize,
    /// The count the shown log window was read under; none when the
    /// window could not be read, whatever a kept count says.
    log_shown_total: Option<usize>,
    /// The line count of each log, so a frame counts only what grew.
    log_count: [Cell<Option<LogCount>>; 2],
    /// Where each log view's first line began, so a frame resumes its
    /// scan there rather than at the file's start.
    log_window_hint: [Cell<Option<(usize, u64)>>; 2],
    quitting: bool,
    pending_redraw: bool,
    caret_redraw: bool,
    mouse_config: bool,
    /// Rows kept shown past a list's selection on each side, `[ui].scrolloff`.
    scrolloff: usize,
    browser: Option<String>,
    article_urls: Vec<String>,
    url_picking: bool,
    url_cursor: usize,
    url_first: usize,
    next_mutation: u64,
    /// Each article's latest own mark the worker has not answered.
    pending_read_mutations: HashMap<String, (u64, bool)>,
    /// The feeds marked read the worker has not answered, numbered with
    /// the articles' own marks.
    pending_feed_marks: Vec<(u64, ArticleSelection)>,
    /// The document pane, read-only: an article or a log window.
    pane: Controller,
    pane_tab: Option<TabId>,
    pane_text: PaneText,
    /// Whether a press in the pane began a drag the pane still receives.
    pane_drag: bool,
    /// Where the window last said Control is held over: the pane
    /// underlines the link a Control-press there would follow.
    hover: Option<(i64, i64)>,
    /// The selection a copy chord asked to put on the window's
    /// clipboard, offered once the chord is handled, while it is still
    /// being delivered.
    copy: Option<Arc<str>>,
    /// What the clipboard answered, or that nothing was selected, in
    /// the status row until the next key or press.
    note: Option<String>,
}

impl App {
    fn new(config: &Config, cache: &Cache, offline: bool) -> Result<Self, String> {
        let mut feeds = Vec::with_capacity(config.feeds.len());
        let mut last_updated = None;
        let mut last_updated_ts = None;
        for feed in &config.feeds {
            let hashes = cache.get_feed_index(&feed.url).unwrap_or_default();
            let unread = hashes
                .iter()
                .filter(|hash| cache.get_article(hash).map(|a| !a.read).unwrap_or(false))
                .count();
            if let Some(meta) = cache.get_feed_meta(&feed.url) {
                if let Some(ts) = datetime_sort_key(Some(&meta.last_fetched)) {
                    if last_updated_ts.map(|current| ts > current).unwrap_or(true) {
                        last_updated_ts = Some(ts);
                        last_updated = normalize_datetime_to_local(&meta.last_fetched);
                    }
                }
            }
            feeds.push(FeedRow {
                name: feed.name.clone(),
                url: feed.url.clone(),
                hashes,
                unread,
                last_updated: cache
                    .get_feed_meta(&feed.url)
                    .and_then(|m| normalize_datetime_to_local(&m.last_fetched)),
                last_error: None,
            });
        }
        let pane = Controller::pane().map_err(|e| format!("document pane: {e}"))?;
        Ok(Self {
            view: View::FeedList,
            offline,
            show_keys: false,
            feeds,
            selected_feed: 0,
            feed_first: 0,
            selected_article: 0,
            article_first: 0,
            selected_feed_scope: None,
            articles: Vec::new(),
            visible: Vec::new(),
            open_article: None,
            search: EntryModel::new(SEARCH_BYTES)
                .map_err(|_| "not enough memory for the search field")?,
            search_mode: false,
            search_drag: false,
            paste: false,
            admission: td_alloc::Alloc::UNLIMITED,
            status: if let Some(bytes) = cache.over_limit() {
                td_alloc::format_in(
                    &td_alloc::Alloc::UNLIMITED,
                    format_args!(
                        "Unread articles take {} MiB of memory: mark old ones read to make room",
                        bytes >> 20
                    ),
                )
                .map_or("Unread articles take too much memory".into(), Into::into)
            } else if offline {
                "Offline mode: browsing cache".into()
            } else {
                "Ready".into()
            },
            last_updated,
            surface: pane.geometry().surface(),
            log_tab: LogTab::News,
            log_scroll: 0,
            log_start: 0,
            log_shown_total: None,
            log_count: [Cell::new(None), Cell::new(None)],
            log_window_hint: [Cell::new(None), Cell::new(None)],
            quitting: false,
            pending_redraw: true,
            caret_redraw: false,
            mouse_config: config.ui.mouse,
            scrolloff: config.ui.scrolloff,
            browser: config.ui.browser.clone(),
            article_urls: Vec::new(),
            url_picking: false,
            url_cursor: 0,
            url_first: 0,
            next_mutation: 0,
            pending_read_mutations: HashMap::new(),
            pending_feed_marks: Vec::new(),
            pane,
            pane_tab: None,
            pane_text: PaneText::None,
            pane_drag: false,
            hover: None,
            copy: None,
            note: None,
        })
    }

    fn handle_backend(&mut self, msg: BackendResponse, cache: &Cache) {
        match msg {
            BackendResponse::RefreshCompleted { manual, reports } => {
                let reports = match reports {
                    Ok(reports) => reports,
                    Err(error) => {
                        self.status = format!("Refresh could not be saved: {error}").into();
                        self.pending_redraw = true;
                        return;
                    }
                };
                if !manual {
                    let mut errors = 0usize;
                    for report in &reports {
                        if let Some(error) = report.error.as_ref() {
                            errors += 1;
                            if let Some(row) =
                                self.feeds.iter_mut().find(|f| f.url == report.feed_url)
                            {
                                row.last_error = Some(error.clone());
                            }
                        }
                    }
                    if errors > 0 {
                        self.status = if errors == 1 {
                            reports
                                .iter()
                                .find_map(|report| report.error.as_ref())
                                .map(|error| format!("Fetch error: {}", error))
                                .unwrap_or_else(|| "Fetch error".to_string())
                        } else {
                            format!("Fetch errors: {} feeds", errors)
                        }
                        .into();
                        self.pending_redraw = true;
                    }
                    // Auto-sync successes are kept in cache and shown after an
                    // explicit user refresh. Errors remain visible so failed
                    // feeds are not silent.
                    return;
                }

                let mut new_total = 0usize;
                let mut errors = 0usize;
                let mut successes = 0usize;
                let mut latest = None::<(i64, String)>;

                for report in &reports {
                    if let Some(error) = report.error.as_ref() {
                        errors += 1;
                        if let Some(row) = self.feeds.iter_mut().find(|f| f.url == report.feed_url)
                        {
                            row.last_error = Some(error.clone());
                        }
                        continue;
                    }

                    successes += 1;
                    new_total += report.new_articles;
                    if let Some(row) = self.feeds.iter_mut().find(|f| f.url == report.feed_url) {
                        let mut hashes = cache.get_feed_index(&row.url).unwrap_or_default();
                        // A newer refresh may already have prepended articles.
                        hashes.drain(..hashes.len().saturating_sub(report.total));
                        row.hashes = hashes;
                        row.unread =
                            Self::unread_count(cache, &row.hashes, &self.pending_read_mutations);
                        row.last_updated = report
                            .fetched_at
                            .as_deref()
                            .and_then(normalize_datetime_to_local);
                        row.last_error = None;
                    }
                    if let Some(fetched_at) = report.fetched_at.as_ref() {
                        if let Some(ts) = datetime_sort_key(Some(fetched_at)) {
                            if latest
                                .as_ref()
                                .map(|(current, _)| ts > *current)
                                .unwrap_or(true)
                            {
                                latest = Some((ts, fetched_at.clone()));
                            }
                        }
                    }
                }

                if let Some((_, fetched_at)) = latest {
                    self.last_updated = Some(fetched_at);
                }

                if self.selected_feed_scope.is_some() {
                    self.reload_articles(cache);
                }
                self.status = refresh_status(&reports, successes, errors, new_total).into();
                self.pending_redraw = true;
            }
            BackendResponse::ArticleMutation { hash, id, result } => {
                if self
                    .pending_read_mutations
                    .get(&hash)
                    .is_some_and(|(pending, _)| *pending == id)
                {
                    self.pending_read_mutations.remove(&hash);
                    if result.is_err() {
                        self.recount_displayed_unread(cache);
                        self.reload_articles(cache);
                    }
                }
                if let Err(error) = result {
                    self.status = error.into();
                }
                self.pending_redraw = true;
            }
            BackendResponse::FeedMarkedRead { id, result } => {
                self.pending_feed_marks.retain(|(mark, _)| *mark != id);
                self.recount_displayed_unread(cache);
                self.reload_articles(cache);
                self.status = match result {
                    Ok(()) => "Marked feed as read".to_string(),
                    Err(error) => error,
                }
                .into();
                self.pending_redraw = true;
            }
        }
    }

    // ---- the window's inputs ------------------------------------------

    /// Ends the window, logging why once: a quit is an exit 0 that
    /// leaves no other trace.
    fn quit(&mut self, why: &str) {
        if !self.quitting {
            crate::log::info(format!("quitting: {why}"));
        }
        self.quitting = true;
    }

    /// Saves the marks the worker has not answered, as the window closes.
    /// One it wrote without the answer read yet is written again, the same.
    fn finish(&self, cache: &Cache) -> Result<(), td_kv::Error> {
        if self.pending_read_mutations.is_empty() && self.pending_feed_marks.is_empty() {
            return Ok(());
        }
        // An article marked since its feed was keeps its own mark.
        let feeds = self.pending_feed_marks.iter().flat_map(|(feed, hashes)| {
            hashes
                .iter()
                .filter(|hash| {
                    self.pending_read_mutations
                        .get(*hash)
                        .is_none_or(|(own, _)| own < feed)
                })
                .map(|hash| (hash, true))
        });
        cache.finish(
            self.pending_read_mutations
                .iter()
                .map(|(hash, &(_, read))| (hash.as_str(), read))
                .chain(feeds),
        )
    }

    /// One input from the window; whether the reader is quitting.
    fn input(
        &mut self,
        input: Input<'_>,
        cache: &Cache,
        cmd_tx: &mpsc::Sender<BackendCommand>,
    ) -> bool {
        if self.quitting {
            return true;
        }
        // Held in the search, these do nothing more: a cut again would
        // take text the clipboard is not given, and what the press said
        // stays up.
        if let Input::Key {
            chord: "C-c" | "C-v" | "C-x",
            repeat: true,
        } = input
        {
            if self.search_mode {
                return false;
            }
        }
        // The note is up until the next key or press.
        let presses = matches!(
            input,
            Input::Key { .. }
                | Input::Pointer {
                    phase: PointerPhase::Press,
                    ..
                }
        );
        if presses && self.note.take().is_some() {
            self.pending_redraw = true;
        }
        match input {
            Input::Close => self.quit("the compositor asked the window to close"),
            Input::Resize(surface) => {
                self.surface = surface;
                self.pending_redraw = true;
            }
            Input::Focus(focused) => {
                self.pane_event(Event::Focus(focused));
                self.pending_redraw = true;
            }
            // A repeat, a held key, has no press for the clipboard to
            // take a selection at: the chord is handled, the ask dropped.
            Input::Key { chord, repeat } => {
                self.chord(chord, cache, cmd_tx);
                if repeat {
                    self.copy = None;
                    self.paste = false;
                }
            }
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                follow,
            } if self.mouse_config => {
                // A Control-press over a link in the pane opens it and is no
                // press of the pane's; its release finds no drag.
                let followed = follow && phase == PointerPhase::Press && self.follow_link(x, y);
                if !followed {
                    self.pointer(phase, x, y, extend, cache, cmd_tx);
                }
            }
            Input::CancelPointer => {
                self.search_drag = false;
                if self.pane_drag {
                    self.pane_drag = false;
                    if self.pane_event(Event::CancelPointer) == Outcome::Changed {
                        self.pending_redraw = true;
                    }
                }
            }
            Input::Wheel { rows, .. } if self.mouse_config => self.wheel(rows),
            Input::Hover(at) => self.hover = at,
            // The search alone asks for a paste; one that arrives once it
            // has lost the keys goes nowhere. Its line's end is no text.
            Input::Paste(text) if self.search_mode => {
                let edited = self.search.paste(text.trim_end_matches(['\r', '\n']));
                self.searched(edited, cache);
            }
            Input::Pointer { .. }
            | Input::Wheel { .. }
            | Input::Paste(_)
            | Input::PasteImage { .. }
            | Input::Context { .. } => {}
        }
        self.underline_link();
        self.quitting
    }

    /// The copy or the paste the input asked for, asked of the window's
    /// clipboard while the input is still being delivered, so it is made
    /// at the press's serial; what the clipboard answered to a copy, or a
    /// refused paste, is the status row's note.
    fn serve_clipboard(&mut self, clipboard: &mut dyn Clipboard) {
        if std::mem::take(&mut self.paste) {
            if let Err(refusal) = clipboard.paste() {
                self.say(format_args!("Paste refused: {refusal}"));
            }
        }
        let Some(text) = self.copy.take() else {
            return;
        };
        self.note = Some(match clipboard.copy(text) {
            Ok(()) => "Copied to the clipboard".to_string(),
            Err(refusal) => format!("Copy refused: {refusal}"),
        });
        self.pending_redraw = true;
    }

    /// A note for the status row.
    fn say(&mut self, note: std::fmt::Arguments<'_>) {
        self.note = td_alloc::format_in(&self.admission, note).ok();
        self.pending_redraw = true;
    }

    /// The pane's selection, for the clipboard: none selected, or one
    /// that cannot be captured (past the clipboard's ceiling), is said
    /// in the status row.
    fn copy_selection(&mut self) {
        let Some((tab, revision)) = self.pane_target() else {
            return;
        };
        // Reader scrolling need not move the caret; an unselected Copy must
        // not publish a line that may be outside the visible article.
        if self
            .pane
            .editor()
            .document(tab)
            .is_ok_and(|doc| doc.selection().range().is_empty())
        {
            self.note = Some("Nothing selected to copy".to_string());
            self.pending_redraw = true;
            return;
        }
        match Snapshot::capture(self.pane.editor(), tab, revision) {
            Ok(Some(snapshot)) => self.copy = Some(snapshot.text()),
            Ok(None) => {
                self.note = Some("Nothing selected to copy".to_string());
                self.pending_redraw = true;
            }
            Err(td_ui::editor_error::Error::Limit) => {
                self.note = Some(format!(
                    "Copy refused: the selection is past the clipboard's {} KiB ceiling",
                    td_ui::editor_clipboard::MAX_BYTES / 1024
                ));
                self.pending_redraw = true;
            }
            Err(error) => {
                crate::log::error(format!("document pane: copy: {error}"));
                self.note = Some(format!("Copy refused: {error}"));
                self.pending_redraw = true;
            }
        }
    }

    /// The loop's clock, for the pane's caret.
    fn tick(&mut self, now: u64) {
        if self.pane_event(Event::Tick(now)) == Outcome::Changed && self.pane_shown() {
            self.caret_redraw = true;
        }
    }

    fn pane_shown(&self) -> bool {
        self.view == View::Log || (self.view == View::Article && !self.url_picking)
    }

    /// A chord: one of the reader's keys, or the pane's when one is shown.
    /// The search field, with the keys, takes every one.
    fn chord(&mut self, chord: &str, cache: &Cache, cmd_tx: &mpsc::Sender<BackendCommand>) {
        if self.search_mode {
            self.search_chord(chord, cache);
            return;
        }
        if chord == "C-f" && self.view == View::ArticleList {
            self.enter_search();
            return;
        }
        match input::key(chord) {
            Some(key) => self.handle_key(key, chord, cache, cmd_tx),
            None => self.pane_chord(chord),
        }
    }

    fn enter_search(&mut self) {
        self.search_mode = true;
        self.pending_redraw = true;
    }

    /// A chord in the search field: Return gives the keys to the list the
    /// search left, Escape to the whole list, and the rest edit it.
    fn search_chord(&mut self, chord: &str, cache: &Cache) {
        match chord {
            "Return" => {
                self.search_mode = false;
                self.selected_article = 0;
                self.pending_redraw = true;
            }
            "Escape" => {
                let selected = self.selected_list_article_hash();
                self.search_mode = false;
                self.search.clear();
                self.refilter(cache);
                if let Some(hash) = selected {
                    self.select_visible_article_by_hash(&hash);
                }
                self.pending_redraw = true;
            }
            "C-v" => self.paste = true,
            "C-c" | "C-x" => {
                let taken = if chord == "C-x" {
                    self.search.cut()
                } else {
                    self.search.copy()
                };
                self.copy = taken.ok().flatten();
                if self.copy.is_none() {
                    self.say(format_args!("Nothing selected to copy"));
                } else if chord == "C-x" {
                    self.searched(Ok(Edited::Changed), cache);
                }
            }
            _ => {
                let chord = if chord == "Space" { " " } else { chord };
                if let Some(edit) = Edit::from_chord(chord) {
                    let edited = self.search.act(edit);
                    self.searched(edited, cache);
                }
            }
        }
    }

    /// What an edit of the search did: a changed one filters the list anew.
    fn searched(&mut self, edited: Result<Edited, Unfit>, cache: &Cache) {
        match edited {
            Ok(Edited::Changed) => {
                self.refilter(cache);
                self.selected_article = 0;
                self.pending_redraw = true;
            }
            Ok(Edited::Moved) => self.pending_redraw = true,
            Ok(Edited::Ignored) => {}
            Err(refusal) => self.say(format_args!("Search: {refusal}")),
        }
    }

    /// A key of the reader's; `chord` is its spelling, for the pane, or
    /// empty for a key the action bar stood for.
    fn handle_key(
        &mut self,
        key: Key,
        chord: &str,
        cache: &Cache,
        cmd_tx: &mpsc::Sender<BackendCommand>,
    ) {
        // The window shows the key list over whatever view is up.
        if key == Key::Char('?') {
            self.show_keys = true;
            return;
        }
        match self.view {
            View::FeedList => self.handle_feed_keys(key, cache, cmd_tx),
            View::ArticleList => self.handle_article_list_keys(key, cache, cmd_tx),
            View::Article => self.handle_article_view_keys(key, chord, cache, cmd_tx),
            View::Log => self.handle_log_keys(key),
        }
    }

    fn handle_feed_keys(&mut self, key: Key, cache: &Cache, cmd_tx: &mpsc::Sender<BackendCommand>) {
        match key {
            Key::Char('q') => self.quit("q or the bar's Quit on the feed list"),
            Key::Down | Key::Char('j') | Key::Char('n') => self.move_feed(1),
            Key::Up | Key::Char('k') | Key::Char('p') => self.move_feed(-1),
            Key::PageDown => self.move_feed(self.list_rows() as isize),
            Key::PageUp => self.move_feed(-(self.list_rows() as isize)),
            Key::Home => self.move_feed(isize::MIN),
            Key::End => self.move_feed(isize::MAX),
            Key::Enter => self.open_feed(cache),
            Key::Char('g') => {
                self.reload_feeds_from_cache(cache);
                self.status = self.refresh(&self.scope_for_selected_feed(), cmd_tx);
                self.pending_redraw = true;
            }
            Key::Char('G') => {
                self.reload_feeds_from_cache(cache);
                self.status = self.refresh(&FeedScope::All, cmd_tx);
                self.pending_redraw = true;
            }
            Key::Char('u') if self.selected_feed != self.log_row_index() => {
                self.status = self.mark_feed_read(cmd_tx).into();
                self.pending_redraw = true;
            }
            _ => {}
        }
    }

    /// Asks the worker to fetch the scope's feeds, unless td-news is
    /// offline; what the status row says of it.
    fn refresh(
        &self,
        scope: &FeedScope,
        commands: &mpsc::Sender<BackendCommand>,
    ) -> std::borrow::Cow<'static, str> {
        if self.offline {
            return OFFLINE.into();
        }
        let (command, status) = match scope {
            FeedScope::Feed(url) => {
                let name = self
                    .feeds
                    .iter()
                    .find(|feed| &feed.url == url)
                    .map_or("feed", |feed| feed.name.as_str());
                (
                    BackendCommand::FetchFeed { url: url.clone() },
                    format!("Refreshing {name}...").into(),
                )
            }
            FeedScope::All | FeedScope::Unread => {
                (BackendCommand::FetchAllFeeds, "Refreshing feeds...".into())
            }
        };
        match commands.send(command) {
            Ok(()) => status,
            Err(_) => WORKER_GONE.into(),
        }
    }

    /// Marks the selected feed's articles read, those its row counts;
    /// what the status row says of it.
    fn mark_feed_read(&mut self, commands: &mpsc::Sender<BackendCommand>) -> &'static str {
        const FULL: &str = "Selection too large";
        // The worker's, and one to save if the window closes before that
        // is done.
        let copied = (
            self.selected_hashes(&self.admission),
            self.selected_hashes(&self.admission),
        );
        let (Ok(hashes), Ok(kept)) = copied else {
            return FULL;
        };
        self.next_mutation = self.next_mutation.wrapping_add(1);
        let id = self.next_mutation;
        if td_alloc::push_in(&self.admission, &mut self.pending_feed_marks, (id, kept)).is_err() {
            return FULL;
        }
        if commands
            .send(BackendCommand::MarkFeedRead { hashes, id })
            .is_err()
        {
            self.pending_feed_marks.pop();
            return WORKER_GONE;
        }
        "Marking read..."
    }

    fn selected_hashes(
        &self,
        admission: &(impl td_alloc::Reservations + ?Sized),
    ) -> Result<ArticleSelection, td_alloc::Error> {
        let selected = self
            .selected_feed
            .checked_sub(2)
            .and_then(|i| self.feeds.get(i));
        ArticleSelection::copy(admission, || {
            self.feeds
                .iter()
                .filter(|feed| selected.is_none_or(|row| row.url == feed.url))
                .flat_map(|feed| feed.hashes.iter().map(String::as_str))
        })
    }

    /// Moves the feed selection by `by` rows, clamped; the extremes go to
    /// the ends.
    fn move_feed(&mut self, by: isize) {
        let count = self.feed_row_count();
        let target = step(self.selected_feed, by, count);
        if target != self.selected_feed {
            self.selected_feed = target;
            self.pending_redraw = true;
        }
    }

    fn open_feed(&mut self, cache: &Cache) {
        if self.selected_feed == self.log_row_index() {
            self.view = View::Log;
            self.log_scroll = 0;
        } else {
            self.selected_feed_scope = Some(self.scope_for_selected_feed());
            self.selected_article = 0;
            self.article_first = 0;
            self.search.clear();
            self.search_mode = false;
            self.reload_articles(cache);
            self.view = View::ArticleList;
        }
        self.pending_redraw = true;
    }

    fn handle_article_list_keys(
        &mut self,
        key: Key,
        cache: &Cache,
        cmd_tx: &mpsc::Sender<BackendCommand>,
    ) {
        match key {
            Key::Char('q') => {
                self.view = View::FeedList;
                self.selected_feed_scope = None;
                self.pending_redraw = true;
            }
            Key::Down | Key::Char('j') | Key::Char('n') => self.move_article(1),
            Key::Up | Key::Char('k') | Key::Char('p') => self.move_article(-1),
            Key::PageDown => self.move_article(self.list_rows() as isize),
            Key::PageUp => self.move_article(-(self.list_rows() as isize)),
            Key::Home => self.move_article(isize::MIN),
            Key::End => self.move_article(isize::MAX),
            Key::Enter => {
                if !self.visible.is_empty() {
                    self.enter_article_view(cache, cmd_tx);
                    self.pending_redraw = true;
                }
            }
            Key::Char('/') => self.enter_search(),
            Key::Char('g') => {
                self.reload_feeds_from_cache(cache);
                self.reload_articles(cache);
                if let Some(scope) = self.selected_feed_scope.as_ref() {
                    self.status = self.refresh(scope, cmd_tx);
                    self.pending_redraw = true;
                }
            }
            Key::Char('G') => {
                self.reload_feeds_from_cache(cache);
                self.reload_articles(cache);
                self.status = self.refresh(&FeedScope::All, cmd_tx);
                self.pending_redraw = true;
            }
            Key::Char('u') => {
                // Mark as read and advance to the next unread; toggle a read one.
                let was_unread = self.current_article().is_some_and(|a| !a.read);
                self.toggle_current_read(cache, cmd_tx);
                if was_unread {
                    let articles = &self.articles;
                    if let Some(next) = find_next_unread_visible_index(
                        &self.visible,
                        self.selected_article,
                        |index| articles.get(index).is_some_and(|article| !article.read),
                    ) {
                        self.selected_article = next;
                    }
                    self.pending_redraw = true;
                }
            }
            Key::Char('H') => self.open_html_digest(),
            Key::Char('o') => self.open_current_article(),
            _ => {}
        }
    }

    fn move_article(&mut self, by: isize) {
        let count = self.visible.len();
        let target = step(self.selected_article, by, count);
        if target != self.selected_article {
            self.selected_article = target;
            self.pending_redraw = true;
        }
    }

    fn handle_article_view_keys(
        &mut self,
        key: Key,
        chord: &str,
        cache: &Cache,
        cmd_tx: &mpsc::Sender<BackendCommand>,
    ) {
        if self.url_picking {
            match key {
                Key::Char('q') => {
                    self.url_picking = false;
                    self.pending_redraw = true;
                }
                Key::Down | Key::Char('j') | Key::Char('n') => self.move_url(1),
                Key::Up | Key::Char('k') | Key::Char('p') => self.move_url(-1),
                Key::PageDown => self.move_url(self.list_rows() as isize),
                Key::PageUp => self.move_url(-(self.list_rows() as isize)),
                Key::Home => self.move_url(isize::MIN),
                Key::End => self.move_url(isize::MAX),
                Key::Enter => self.open_url(self.url_cursor),
                Key::Char(c) if c.is_ascii_digit() && c != '0' => {
                    self.open_url((c as usize) - ('1' as usize));
                }
                _ => {}
            }
            return;
        }
        match key {
            Key::Char('q') => {
                self.leave_article_view();
                self.pending_redraw = true;
            }
            Key::Char('j' | 'k' | ' ')
            | Key::PageDown
            | Key::PageUp
            | Key::Up
            | Key::Down
            | Key::Home
            | Key::End => self.pane_key(key, chord),
            Key::Char('n') => {
                if self.selected_article + 1 < self.visible.len() {
                    self.selected_article += 1;
                    self.sync_open_article_to_selection(cache);
                    self.mark_current_article_read(cmd_tx);
                    self.extract_current_article_urls();
                    self.pending_redraw = true;
                }
            }
            Key::Char('p') => {
                if self.selected_article > 0 {
                    self.selected_article -= 1;
                    self.sync_open_article_to_selection(cache);
                    self.mark_current_article_read(cmd_tx);
                    self.extract_current_article_urls();
                    self.pending_redraw = true;
                }
            }
            Key::Char('u') => self.toggle_current_read(cache, cmd_tx),
            Key::Char('o') => self.open_current_article(),
            Key::Char('b') => {
                if self.article_urls.is_empty() {
                    self.status = "No URLs in article".into();
                } else if self.article_urls.len() == 1 {
                    self.open_url(0);
                } else {
                    self.url_picking = true;
                    self.url_cursor = 0;
                    self.url_first = 0;
                }
                self.pending_redraw = true;
            }
            Key::Char(c) if c.is_ascii_digit() && c != '0' => {
                self.open_url((c as usize) - ('1' as usize));
            }
            _ => {}
        }
    }

    fn move_url(&mut self, by: isize) {
        let target = step(self.url_cursor, by, self.article_urls.len());
        if target != self.url_cursor {
            self.url_cursor = target;
            self.pending_redraw = true;
        }
    }

    /// Opens link `index` of the article's, leaving the picker.
    fn open_url(&mut self, index: usize) {
        if let Some(url) = self.article_urls.get(index).cloned() {
            self.status = match td_ui::open::url(&url, self.browser.as_deref()) {
                Ok(_) => format!("Opened [{}]", index + 1),
                Err(e) => format!("Failed to open browser: {}", e),
            }
            .into();
            self.url_picking = false;
            self.pending_redraw = true;
        }
    }

    fn handle_log_keys(&mut self, key: Key) {
        let page = self.pane_rows().max(1);
        match key {
            Key::Char('q') => {
                self.view = View::FeedList;
                self.pending_redraw = true;
            }
            Key::Down | Key::Char('j') => self.scroll_log(1),
            Key::Up | Key::Char('k') => self.scroll_log(-1),
            Key::PageDown => self.scroll_log(page as isize),
            Key::PageUp => self.scroll_log(-(page as isize)),
            Key::Home => self.scroll_log(isize::MIN),
            Key::End => self.scroll_log(isize::MAX),
            Key::Char('n') => self.select_log(LogTab::News),
            Key::Char('d') => self.select_log(LogTab::Debug),
            _ => {}
        }
    }

    /// Moves the log's window; the extremes go to the ends, and the end
    /// is followed until the window moves from where it was last shown.
    fn scroll_log(&mut self, by: isize) {
        self.log_scroll = match by {
            isize::MIN => 0,
            isize::MAX => usize::MAX,
            _ if self.log_scroll == usize::MAX => self.log_start.saturating_add_signed(by),
            _ => self.log_scroll.saturating_add_signed(by),
        };
        self.pending_redraw = true;
    }

    fn select_log(&mut self, tab: LogTab) {
        self.log_tab = tab;
        self.log_scroll = 0;
        self.pending_redraw = true;
    }

    /// A left-button phase in surface pixels: the pane's while a press in
    /// it is held; otherwise a press on the bar, the search field, the
    /// log's tabs or a list row.
    fn pointer(
        &mut self,
        phase: PointerPhase,
        x: i64,
        y: i64,
        extend: bool,
        cache: &Cache,
        cmd_tx: &mpsc::Sender<BackendCommand>,
    ) {
        let layout = self.layout();
        let in_pane = layout.pane.is_some_and(|rect| rect.contains(x, y));
        if self.pane_drag || (phase == PointerPhase::Press && in_pane) {
            self.place_pane(&layout);
            match phase {
                PointerPhase::Press => self.pane_drag = true,
                PointerPhase::Release => self.pane_drag = false,
                PointerPhase::Move => {}
            }
            let phase = match phase {
                PointerPhase::Press => PanePhase::Press,
                PointerPhase::Move => PanePhase::Move,
                PointerPhase::Release => PanePhase::Release,
            };
            if let Some((tab, revision)) = self.pane_target() {
                if self.pane_event(Event::Pointer {
                    tab,
                    revision,
                    phase,
                    x,
                    cell_x: x,
                    y,
                    extend,
                }) == Outcome::Changed
                {
                    self.pending_redraw = true;
                }
            }
            return;
        }
        if self.search_drag {
            self.search_drag = phase != PointerPhase::Release;
            if let Some(field) = layout.search.filter(|_| phase == PointerPhase::Move) {
                let edited = self.search.drag(field, x, y);
                self.searched(Ok(edited), cache);
            }
            return;
        }
        if phase != PointerPhase::Press {
            return;
        }
        if let Some(index) = layout.bar.hit(x, y) {
            if let Some(&key) = self.keys().get(index) {
                self.search_mode = false;
                self.handle_key(key, "", cache, cmd_tx);
            }
            return;
        }
        if let Some(field) = layout.search.filter(|field| field.rect().contains(x, y)) {
            self.enter_search();
            self.search_drag = true;
            let edited = self.search.place(field, x, y, extend);
            self.searched(Ok(edited), cache);
            return;
        }
        if let Some(strip) = layout.strip {
            if let Some(TabHit::Select(index)) = strip.hit(x, y) {
                self.select_log(if index == 0 {
                    LogTab::News
                } else {
                    LogTab::Debug
                });
            }
            return;
        }
        let Some(row) = layout.list.and_then(|list| list.hit(x, y)) else {
            return;
        };
        match self.view {
            View::FeedList => {
                let index = self.feed_first + row;
                if index < self.feed_row_count() {
                    self.selected_feed = index;
                    self.pending_redraw = true;
                }
            }
            View::ArticleList => {
                let index = self.article_first + row;
                if index < self.visible.len() {
                    self.selected_article = index;
                    self.search_mode = false;
                    self.enter_article_view(cache, cmd_tx);
                    self.pending_redraw = true;
                }
            }
            View::Article => {
                let index = self.url_first + row;
                if index < self.article_urls.len() {
                    self.url_cursor = index;
                    self.open_url(index);
                }
            }
            View::Log => {}
        }
    }

    /// Wheel travel in rows: a list's selection, the log's window, or the
    /// pane's scroll.
    fn wheel(&mut self, rows: isize) {
        match self.view {
            View::FeedList => self.move_feed(rows),
            View::ArticleList => self.move_article(rows),
            View::Article if self.url_picking => self.move_url(rows),
            View::Article => self.pane_scroll(rows),
            View::Log => self.scroll_log(rows),
        }
    }

    // ---- the document pane ---------------------------------------------

    /// Dispatches to the pane; an error is a diagnostic, not the reader's
    /// state, and reads as ignored.
    fn pane_event(&mut self, event: Event<'_>) -> Outcome {
        match self.pane.dispatch(event) {
            Ok(outcome) => outcome,
            Err(error) => {
                crate::log::error(format!("document pane: {error}"));
                Outcome::Ignored
            }
        }
    }

    /// Points the pane's underline at the link under the hover point,
    /// where a Control-press would follow it (`follow_link`): with the
    /// mouse on, in an article's text in the pane.
    fn underline_link(&mut self) {
        let open = self.mouse_config && self.view == View::Article;
        let mut at = self.hover.filter(|_| open);
        if let Some((x, y)) = at {
            let layout = self.layout();
            if layout.pane.is_some_and(|rect| rect.contains(x, y)) {
                self.place_pane(&layout);
            } else {
                at = None;
            }
        }
        if self.pane.hover_link(at) {
            self.pending_redraw = true;
        }
    }

    /// A Control-press over a link (`td_ui::links`) in the pane's text
    /// opens it in the browser and is no press of the pane's, so the caret,
    /// the selection and a drag are untouched: whether it was over one.
    fn follow_link(&mut self, x: i64, y: i64) -> bool {
        // The log's lines are cut at the pane's width, which can cut a link
        // short: only an article's text is whole.
        if self.view != View::Article {
            return false;
        }
        let layout = self.layout();
        if !layout.pane.is_some_and(|rect| rect.contains(x, y)) {
            return false;
        }
        self.place_pane(&layout);
        let Some((tab, revision)) = self.pane_target() else {
            return false;
        };
        let Ok(Some(range)) = self.pane.link_at(tab, revision, x, y) else {
            return false;
        };
        let Some(link) = self
            .pane
            .editor()
            .document(tab)
            .ok()
            .and_then(|document| document.text().get(range).map(str::to_owned))
        else {
            return false;
        };
        self.status = match td_ui::open::link(&link, self.browser.as_deref()) {
            Ok(program) => format!("Opened {link} with {program}"),
            Err(e) => format!("Failed to open browser: {e}"),
        }
        .into();
        // The followed press is no click: the next press starts anew.
        self.pane_drag = false;
        self.pane_event(Event::CancelPointer);
        self.pending_redraw = true;
        true
    }

    fn pane_target(&self) -> Option<(TabId, u64)> {
        let tab = self.pane_tab?;
        let revision = self.pane.editor().document(tab).ok()?.revision();
        Some((tab, revision))
    }

    /// A reading key over the pane: j, k, Space and the page keys scroll
    /// it; the arrows, Home and End are its own chords.
    fn pane_key(&mut self, key: Key, chord: &str) {
        match key {
            Key::Char('j') => self.pane_scroll(1),
            Key::Char('k') => self.pane_scroll(-1),
            Key::PageDown | Key::Char(' ') => {
                let page = self.pane_rows() as isize;
                self.pane_scroll(page);
            }
            Key::PageUp => {
                let page = self.pane_rows() as isize;
                self.pane_scroll(-page);
            }
            _ => self.pane_chord(chord),
        }
    }

    /// A chord to the pane: a copy it asks for is the selection's way
    /// to the window's clipboard; its other requests, a read-only
    /// text's, are nothing here.
    fn pane_chord(&mut self, chord: &str) {
        if chord.is_empty() || !self.pane_shown() {
            return;
        }
        if let Some((tab, revision)) = self.pane_target() {
            match self.pane_event(Event::Key {
                tab,
                revision,
                chord,
            }) {
                Outcome::Changed => self.pending_redraw = true,
                Outcome::Request { name: "copy", .. } => self.copy_selection(),
                Outcome::Request { .. }
                | Outcome::Created(_)
                | Outcome::Prefix
                | Outcome::Ignored => {}
            }
        }
    }

    fn pane_scroll(&mut self, rows: isize) {
        if let Some((tab, revision)) = self.pane_target() {
            if self.pane_event(Event::Scroll {
                tab,
                revision,
                rows,
                columns: 0,
            }) == Outcome::Changed
            {
                self.pending_redraw = true;
            }
        }
    }

    /// The pane's rectangle, from the layout.
    fn place_pane(&mut self, layout: &Layout) {
        if let Some(rect) = layout.pane {
            let surface = self.surface;
            self.pane_event(Event::Frame { rect, surface });
        }
    }

    /// Shows `text` in the pane when `key` is not what it shows already,
    /// as `pane_source` admits it; a load the pane refuses all the same
    /// shows that it did, so the pane is never left blank.
    fn set_pane_text(&mut self, key: PaneText, text: &str) {
        if self.pane_text == key {
            return;
        }
        if let Some((tab, revision)) = self.pane_target() {
            self.pane_event(Event::Close { tab, revision });
        }
        self.pane_tab = None;
        self.pane_text = PaneText::None;
        let source = pane_source(text);
        let mut loaded = self.pane_event(Event::Load(source.as_bytes()));
        if !matches!(loaded, Outcome::Created(_)) {
            loaded = self.pane_event(Event::Load(b"This text cannot be shown."));
        }
        if let Outcome::Created(tab) = loaded {
            self.pane_event(Event::ReadOnly { tab, enabled: true });
            self.pane_tab = Some(tab);
            self.pane_text = key;
        }
    }

    /// The document rows and text columns the pane shows once placed
    /// for the layout, as the editor core lays its document out in the rect.
    fn pane_grid(&mut self, layout: &Layout) -> (usize, usize) {
        self.place_pane(layout);
        let (columns, rows) = self.pane.geometry().grid();
        (rows, columns)
    }

    fn pane_rows(&mut self) -> usize {
        let layout = self.layout();
        if layout.pane.is_none() {
            return PAGE_ROWS;
        }
        self.pane_grid(&layout).0.max(1)
    }

    fn list_rows(&self) -> usize {
        self.layout()
            .list
            .map_or(PAGE_ROWS, |list| list.rows().max(1))
    }

    // ---- the frame -------------------------------------------------------

    /// The key list the window shows, the view the reader is in first.
    fn key_sections(&self) -> Vec<Section> {
        keybindings::sections(match self.view {
            View::FeedList => keybindings::FEEDS,
            View::ArticleList if self.search_mode => keybindings::SEARCH,
            View::ArticleList => keybindings::ARTICLES,
            View::Article => keybindings::ARTICLE,
            View::Log => keybindings::LOG,
        })
    }

    fn labels(&self) -> &'static [&'static str] {
        match self.view {
            View::FeedList => FEED_LABELS,
            View::ArticleList => ARTICLE_LIST_LABELS,
            View::Article if self.url_picking => LINKS_LABELS,
            View::Article => ARTICLE_LABELS,
            View::Log => LOG_LABELS,
        }
    }

    fn keys(&self) -> &'static [Key] {
        match self.view {
            View::FeedList => FEED_KEYS,
            View::ArticleList => ARTICLE_LIST_KEYS,
            View::Article if self.url_picking => LINKS_KEYS,
            View::Article => ARTICLE_KEYS,
            View::Log => LOG_KEYS,
        }
    }

    /// The view's regions over the surface.
    fn layout(&self) -> Layout {
        let surface = self.surface;
        let s = surface.scale.value();
        let row = (ROW * s) as u32;
        let bar = Bar::new(surface, self.labels());
        let status = Status::new(surface);
        let top = i64::from(row);
        let bottom = status.rect().y.max(top);
        let body = Rect {
            x: 0,
            y: top,
            width: surface.width as u32,
            height: (bottom - top) as u32,
        };
        let mut layout = Layout {
            bar,
            search: None,
            list: None,
            strip: None,
            pane: None,
            status,
        };
        // A body too short for a band gets none of it.
        let band = |body: Rect| -> (Rect, Rect) {
            let height = row.min(body.height);
            (
                Rect { height, ..body },
                Rect {
                    y: body.y + i64::from(height),
                    height: body.height - height,
                    ..body
                },
            )
        };
        match self.view {
            View::FeedList => layout.list = List::new(surface, body),
            View::ArticleList => {
                let (field, rest) = band(body);
                layout.search = TextEntry::new(surface, field);
                layout.list = List::new(surface, rest);
            }
            View::Article if self.url_picking => layout.list = List::new(surface, body),
            View::Article => layout.pane = pane_rect(body),
            View::Log => {
                let (tabs, rest) = band(body);
                if tabs.height == row {
                    layout.strip = Strip::new(surface, tabs.y, log_tab_index(self.log_tab), 2)
                        .map(|strip| strip.with_close_buttons(false));
                }
                layout.pane = pane_rect(rest);
            }
        }
        layout
    }

    /// Lays the frame out: the lists reveal their selections, with the
    /// configured rows kept shown past each, the pane is placed and holds
    /// what the view shows, underlined where Control is held over a link.
    /// Before every paint and every read of the frame.
    fn prepare_frame(&mut self) {
        self.lay_out();
        // The frame may show another view or layout than the input did.
        self.underline_link();
    }

    fn lay_out(&mut self) {
        let layout = self.layout();
        if let Some(list) = layout.list {
            let margin = self.scrolloff;
            match self.view {
                View::FeedList => {
                    self.feed_first = list.reveal_within(
                        self.feed_row_count(),
                        self.selected_feed,
                        self.feed_first,
                        margin,
                    );
                }
                View::ArticleList => {
                    let total = self.visible.len();
                    self.article_first = list.reveal_within(
                        total,
                        self.selected_article,
                        self.article_first,
                        margin,
                    );
                }
                View::Article => {
                    self.url_first = list.reveal_within(
                        self.article_urls.len(),
                        self.url_cursor,
                        self.url_first,
                        margin,
                    );
                }
                View::Log => {}
            }
        }
        if let Some(field) = layout.search {
            self.search.reveal(field);
        }
        if layout.pane.is_none() {
            return;
        }
        let (rows, columns) = self.pane_grid(&layout);
        match self.view {
            View::Article => {
                let Some(article) = self.open_article.as_ref() else {
                    self.set_pane_text(PaneText::NoArticle, NOT_KEPT);
                    return;
                };
                let shown = matches!(
                    &self.pane_text,
                    PaneText::Article { hash, columns: at } if *hash == article.hash && *at == columns
                );
                if !shown {
                    let text = article_text(article, &self.article_urls, columns);
                    let key = PaneText::Article {
                        hash: article.hash.clone(),
                        columns,
                    };
                    self.set_pane_text(key, &text);
                }
            }
            View::Log => {
                let total = self.current_log_entry_count();
                let rows = rows.max(1);
                let start = self.log_scroll.min(total.unwrap_or(0).saturating_sub(rows));
                self.log_start = start;
                let key = PaneText::Log {
                    tab: log_tab_index(self.log_tab),
                    start,
                    rows,
                    columns,
                    total,
                };
                if self.pane_text != key {
                    let text = self.log_text(total, start, rows, columns.max(1));
                    self.log_shown_total = text.as_ref().and(total);
                    let text = text.unwrap_or_else(|| match self.log_path() {
                        Some(path) => format!("Could not read {}", path.display()),
                        None => td_ui::xdg::Base::Cache.missing(),
                    });
                    self.set_pane_text(key, &text);
                }
            }
            View::FeedList | View::ArticleList => {}
        }
    }

    /// The log view shows one window of the file, read line by line, so a
    /// log of any size costs a frame one window's worth of memory: the
    /// whole file in one string was the allocation that ended a session.
    fn log_text(
        &self,
        total: Option<usize>,
        start: usize,
        rows: usize,
        width: usize,
    ) -> Option<String> {
        let path = self.log_path()?;
        // Resume from the last frame's first line when it is not past this
        // one's; the count drops the hint of a log that shrank.
        let hint = self.log_window_hint.get(log_tab_index(self.log_tab));
        let from = hint
            .and_then(Cell::get)
            .filter(|&(index, _)| index <= start)
            .unwrap_or((0, 0));
        let window = match total {
            Some(0) => Some(vec!["Log is empty".to_string()]),
            Some(_) => log_window(&path, start, rows, width, from).map(|(window, first)| {
                if let Some(hint) = hint {
                    hint.set(Some(first));
                }
                window
            }),
            None => None,
        };
        window.map(|window| window.join("\n"))
    }

    /// The status row's text for the view, or the note while one is up.
    fn status_line(&self) -> std::borrow::Cow<'_, str> {
        if let Some(note) = &self.note {
            return std::borrow::Cow::Borrowed(note);
        }
        match self.view {
            View::Article if self.url_picking => format!(
                "Link [{}] of {} (Return open, 1..9 jump, q cancel)",
                self.url_cursor + 1,
                self.article_urls.len()
            )
            .into(),
            // The read state is here, recomputed each frame, rather than
            // in the document, so a toggle reloads nothing; it leads, so
            // the link, which may be long, is what the row's end elides.
            View::Article => match self.current_article() {
                Some(article) => {
                    let state = if article.read { "read" } else { "unread" };
                    match article.published {
                        Some(published) => format!(
                            "{} | {} | {}",
                            state,
                            normalize_datetime_to_local(published)
                                .unwrap_or_else(|| "No date".to_string()),
                            article.link
                        )
                        .into(),
                        None => format!("{} | {}", state, article.link).into(),
                    }
                }
                None => std::borrow::Cow::Borrowed(&self.status),
            },
            View::Log => format!(
                "{} lines | {}",
                self.log_shown_total
                    .map_or_else(|| "?".to_string(), |total| total.to_string()),
                self.log_name()
            )
            .into(),
            // M3: the scope the list is in, which the old header named.
            View::ArticleList => {
                let shown = self.visible.len();
                let scope = self.scope_label();
                if shown == 0 {
                    format!("{scope}: no matching articles").into()
                } else if self.search.text().is_empty() {
                    format!("{scope}: {shown} articles · {}", self.status).into()
                } else {
                    format!("{scope}: {shown} matching · {}", self.status).into()
                }
            }
            View::FeedList => std::borrow::Cow::Borrowed(&self.status),
        }
    }

    /// The article list's scope as the feed list names it.
    fn scope_label(&self) -> String {
        match self.selected_feed_scope.as_ref() {
            Some(FeedScope::All) | None => "[All]".to_string(),
            Some(FeedScope::Unread) => "[Unread]".to_string(),
            Some(FeedScope::Feed(url)) => self
                .feeds
                .iter()
                .find(|feed| &feed.url == url)
                .map_or_else(|| "Feed".to_string(), |feed| feed.name.clone()),
        }
    }

    /// The list's rows as shown: label, meta, marked, from its first.
    fn list_rows_shown(&self, list: List) -> Vec<(String, String, bool)> {
        let rows = list.rows();
        let mut shown = Vec::with_capacity(rows);
        match self.view {
            View::FeedList => {
                let count = self.feed_row_count();
                for index in self.feed_first..count.min(self.feed_first + rows) {
                    shown.push(self.feed_row(index));
                }
            }
            View::ArticleList => {
                let show_feed = matches!(
                    self.selected_feed_scope.as_ref(),
                    Some(FeedScope::All | FeedScope::Unread)
                );
                for article in self
                    .visible
                    .iter()
                    .skip(self.article_first)
                    .take(rows)
                    .filter_map(|&index| self.articles.get(index))
                {
                    let published = article
                        .published
                        .as_deref()
                        .and_then(normalize_datetime_to_local)
                        .unwrap_or_else(|| "No date".to_string());
                    let meta = if show_feed {
                        format!(
                            "{} · {}",
                            published,
                            views::strip_newlines(&article.feed_name)
                        )
                    } else {
                        published
                    };
                    shown.push((views::strip_newlines(&article.title), meta, !article.read));
                }
            }
            View::Article => {
                for (index, url) in self
                    .article_urls
                    .iter()
                    .enumerate()
                    .skip(self.url_first)
                    .take(rows)
                {
                    shown.push((url.clone(), format!("[{}]", index + 1), false));
                }
            }
            View::Log => {}
        }
        shown
    }

    /// Feed row `index`: `[All]`, `[Unread]`, the feeds in order, `[Log]`.
    fn feed_row(&self, index: usize) -> (String, String, bool) {
        let updated = |value: Option<&String>| value.cloned().unwrap_or_else(|| "-".to_string());
        if index == 0 {
            (
                "[All]".to_string(),
                format!(
                    "{} unread of {} · {}",
                    self.total_unread(),
                    self.total_articles(),
                    updated(self.last_updated.as_ref())
                ),
                false,
            )
        } else if index == 1 {
            (
                "[Unread]".to_string(),
                format!("{} unread", self.total_unread()),
                false,
            )
        } else if index == self.log_row_index() {
            (
                "[Log]".to_string(),
                format!(
                    "{} lines",
                    self.current_log_entry_count()
                        .map_or_else(|| "?".to_string(), |count| count.to_string())
                ),
                false,
            )
        } else {
            match index.checked_sub(2).and_then(|i| self.feeds.get(i)) {
                Some(feed) => (
                    feed.name.clone(),
                    format!(
                        "{} unread of {} · {}{}",
                        feed.unread,
                        feed.hashes.len(),
                        updated(feed.last_updated.as_ref()),
                        if feed.last_error.is_some() { " !" } else { "" }
                    ),
                    feed.last_error.is_some(),
                ),
                None => (String::new(), String::new(), false),
            }
        }
    }

    fn list_selection(&self) -> (usize, usize, usize) {
        match self.view {
            View::FeedList => (self.feed_first, self.selected_feed, self.feed_row_count()),
            View::ArticleList => (
                self.article_first,
                self.selected_article,
                self.visible.len(),
            ),
            View::Article => (self.url_first, self.url_cursor, self.article_urls.len()),
            View::Log => (0, 0, 0),
        }
    }

    /// Paints the frame whole into the raster, after `prepare_frame`.
    fn paint(
        &mut self,
        raster: &mut Raster<'_, '_>,
        text: Option<&mut td_ui::window::FrameText>,
    ) -> Result<(), String> {
        self.prepare_frame();
        let surface = self.surface;
        raster
            .paint(&Frame { app: self }, surface.bounds())
            .map_err(|e| e.to_string())?;
        if let Some(text) =
            text.filter(|_| self.view != View::Log && !self.show_keys && !self.url_picking)
        {
            use std::fmt::Write as _;
            if self.search_mode {
                let _ = writeln!(text, "News search");
            } else {
                let _ = writeln!(text, "News {:?}", self.view);
            }
            if let Some(list) = self.layout().list {
                let (first, selected, total) = self.list_selection();
                text.selection(first, selected, total, list.rows());
            }
            text.composition(&self.admission, &Frame { app: self });
        }
        self.pending_redraw = false;
        self.caret_redraw = false;
        Ok(())
    }

    fn enter_article_view(&mut self, cache: &Cache, cmd_tx: &mpsc::Sender<BackendCommand>) {
        self.sync_open_article_to_selection(cache);
        self.view = View::Article;
        self.mark_current_article_read(cmd_tx);
        self.extract_current_article_urls();
        self.url_picking = false;
    }

    fn leave_article_view(&mut self) {
        self.view = View::ArticleList;
        self.open_article = None;
        self.article_urls.clear();
        self.url_picking = false;
    }

    fn extract_current_article_urls(&mut self) {
        self.article_urls.clear();
        if let Some(article) = self.open_article.as_ref() {
            self.article_urls = article_links(article);
        }
    }

    fn toggle_current_read(&mut self, _cache: &Cache, cmd_tx: &mpsc::Sender<BackendCommand>) {
        if let Some(article) = self.current_article() {
            self.queue_read(article.hash.clone(), !article.read, cmd_tx);
        }
    }

    fn queue_read(&mut self, hash: String, read: bool, commands: &mpsc::Sender<BackendCommand>) {
        self.next_mutation = self.next_mutation.wrapping_add(1);
        let id = self.next_mutation;
        if commands
            .send(BackendCommand::MarkRead {
                hash: hash.clone(),
                read,
                id,
            })
            .is_ok()
        {
            self.apply_article_read(&hash, read);
            for row in &mut self.feeds {
                if row.hashes.contains(&hash) {
                    row.unread = if read {
                        row.unread.saturating_sub(1)
                    } else {
                        row.unread.saturating_add(1).min(row.hashes.len())
                    };
                }
            }
            self.pending_read_mutations.insert(hash, (id, read));
        } else {
            self.status = WORKER_GONE.into();
        }
        self.pending_redraw = true;
    }

    fn open_current_article(&mut self) {
        if let Some(article) = self.current_article() {
            let link = article.link.clone();
            self.status = match td_ui::open::url(&link, self.browser.as_deref()) {
                Ok(_) => "Opened in browser".to_string(),
                Err(e) => format!("Failed to open browser: {}", e),
            }
            .into();
            self.pending_redraw = true;
        }
    }

    fn open_html_digest(&mut self) {
        if self.visible.is_empty() {
            self.status = "No articles to export".into();
            self.pending_redraw = true;
            return;
        }

        let feed_name = match self.selected_feed_scope.as_ref() {
            Some(FeedScope::All) => "[All]",
            Some(FeedScope::Unread) => "[Unread]",
            Some(FeedScope::Feed(url)) => self
                .feeds
                .iter()
                .find(|f| &f.url == url)
                .map(|f| f.name.as_str())
                .unwrap_or("Articles"),
            None => "Articles",
        };

        let mut html = String::new();
        html.push_str("<!DOCTYPE html>\n<html>\n<head>\n");
        html.push_str(&format!(
            "    <title>{} - td-news digest</title>\n",
            html_escape(feed_name)
        ));
        html.push_str(concat!(
            "    <style>\n",
            "        body { font-family: sans-serif; max-width: 900px; margin: 2rem auto; line-height: 1.6; }\n",
            "        ul { list-style-type: none; padding: 0; }\n",
            "        li { margin-bottom: 1rem; border-bottom: 1px solid #eee; padding-bottom: 0.5rem; display: flex; align-items: baseline; flex-wrap: wrap; }\n",
            "        .date { font-family: monospace; color: #666; font-size: 0.9rem; margin-right: 1rem; white-space: nowrap; }\n",
            "        .feed { font-family: monospace; color: #999; font-size: 0.85rem; margin-right: 0.5rem; }\n",
            "        .subject { font-weight: bold; font-size: 1.1rem; margin-right: 0.5rem; }\n",
            "        .subject a { text-decoration: none; color: #0066cc; }\n",
            "        .subject a:hover { text-decoration: underline; }\n",
            "        .unread { font-weight: bold; }\n",
            "    </style>\n",
        ));
        html.push_str("</head>\n<body>\n");
        html.push_str(&format!(
            "    <h1>{} - td-news digest</h1>\n    <ul>\n",
            html_escape(feed_name)
        ));

        let show_feed_source = matches!(
            self.selected_feed_scope.as_ref(),
            Some(FeedScope::All | FeedScope::Unread)
        );

        for article in self
            .visible
            .iter()
            .filter_map(|&idx| self.articles.get(idx))
        {
            let date = article
                .published
                .as_deref()
                .and_then(normalize_datetime_to_local)
                .unwrap_or_else(|| "No date".to_string());
            let unread_class = if !article.read { " unread" } else { "" };
            let feed_span = if show_feed_source {
                format!(
                    "<span class=\"feed\">[{}]</span>",
                    html_escape(&article.feed_name)
                )
            } else {
                String::new()
            };
            let title_html = if article.link.is_empty() {
                html_escape(&article.title)
            } else {
                format!(
                    "<a href=\"{}\">{}</a>",
                    html_escape(&article.link),
                    html_escape(&article.title)
                )
            };
            html.push_str(&format!(
                "        <li class=\"{}\"><span class=\"date\">{}</span>{}<span class=\"subject\">{}</span></li>\n",
                unread_class.trim(),
                html_escape(&date),
                feed_span,
                title_html,
            ));
        }

        html.push_str("    </ul>\n</body>\n</html>\n");

        // Write to temp file and open in browser
        let dir = std::env::temp_dir();
        let path = dir.join("td-news-digest.html");
        match std::fs::write(&path, &html) {
            Ok(()) => {
                // Absolute: a relative TMPDIR would make a relative path.
                let opened = std::path::absolute(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))
                    .and_then(|path| td_ui::open::file(&path, self.browser.as_deref()));
                self.status = match opened {
                    Ok(_) => format!("Opened digest ({} articles)", self.visible.len()),
                    Err(e) => format!("Failed to open browser: {}", e),
                }
                .into();
            }
            Err(e) => {
                self.status = format!("Failed to write digest: {}", e).into();
            }
        }
        self.pending_redraw = true;
    }

    fn mark_current_article_read(&mut self, cmd_tx: &mpsc::Sender<BackendCommand>) {
        if let Some(article) = self.current_article().filter(|article| !article.read) {
            self.queue_read(article.hash.clone(), true, cmd_tx);
        }
    }

    fn reload_feeds_from_cache(&mut self, cache: &Cache) {
        let mut latest_ts = None;
        let mut latest_str = None;
        let pending_read_mutations = &self.pending_read_mutations;
        for row in &mut self.feeds {
            row.hashes = cache.get_feed_index(&row.url).unwrap_or_default();
            row.unread = Self::unread_count(cache, &row.hashes, pending_read_mutations);
            if let Some(meta) = cache.get_feed_meta(&row.url) {
                row.last_updated = normalize_datetime_to_local(&meta.last_fetched);
                row.last_error = None;
                if let Some(ts) = datetime_sort_key(Some(&meta.last_fetched)) {
                    if latest_ts.map(|cur| ts > cur).unwrap_or(true) {
                        latest_ts = Some(ts);
                        latest_str = Some(meta.last_fetched.clone());
                    }
                }
            }
        }
        if let Some(s) = latest_str {
            self.last_updated = Some(s);
        }
    }

    fn reload_articles(&mut self, cache: &Cache) {
        let selected_hash = self.selected_list_article_hash();
        self.articles.clear();
        if let Some(scope) = self.selected_feed_scope.as_ref() {
            match scope {
                FeedScope::Feed(url) => {
                    self.articles = self
                        .feeds
                        .iter()
                        .find(|row| &row.url == url)
                        .into_iter()
                        .flat_map(|row| &row.hashes)
                        .filter_map(|hash| cache.get_head(hash))
                        .collect();
                }
                FeedScope::All | FeedScope::Unread => {
                    let unread_only = matches!(scope, FeedScope::Unread);
                    let pending_read_mutations = &self.pending_read_mutations;
                    let mut per_feed: Vec<std::vec::IntoIter<ArticleHead>> = self
                        .feeds
                        .iter()
                        .map(|feed| {
                            feed.hashes
                                .iter()
                                .filter_map(|hash| cache.get_head(hash))
                                .filter(|a| {
                                    !unread_only
                                        || Self::is_unread_with_pending(a, pending_read_mutations)
                                })
                                .collect::<Vec<_>>()
                                .into_iter()
                        })
                        .collect();
                    loop {
                        let mut progressed = false;
                        for heads in &mut per_feed {
                            if let Some(article) = heads.next() {
                                self.articles.push(article);
                                progressed = true;
                            }
                        }
                        if !progressed {
                            break;
                        }
                    }
                }
            }
        }
        Self::apply_pending_read_mutations(&mut self.articles, &self.pending_read_mutations);
        self.refresh_open_article(cache);
        let unread_oldest_first =
            matches!(self.selected_feed_scope.as_ref(), Some(FeedScope::Unread));
        self.articles.sort_by(|a, b| {
            let a_ts = datetime_sort_key(a.published.as_deref()).unwrap_or(i64::MIN);
            let b_ts = datetime_sort_key(b.published.as_deref()).unwrap_or(i64::MIN);
            if unread_oldest_first {
                a_ts.cmp(&b_ts).then_with(|| a.title.cmp(&b.title))
            } else {
                b_ts.cmp(&a_ts).then_with(|| a.title.cmp(&b.title))
            }
        });
        self.refilter(cache);
        if let Some(hash) = selected_hash {
            self.select_visible_article_by_hash(&hash);
        }
        let visible_len = self.visible.len();
        if self.selected_article >= visible_len {
            self.selected_article = visible_len.saturating_sub(1);
        }
    }

    fn unread_count(
        cache: &Cache,
        hashes: &[String],
        pending: &HashMap<String, (u64, bool)>,
    ) -> usize {
        hashes
            .iter()
            .filter_map(|hash| cache.get_head(hash))
            .filter(|article| Self::is_unread_with_pending(article, pending))
            .count()
    }

    fn recount_displayed_unread(&mut self, cache: &Cache) {
        for row in &mut self.feeds {
            row.unread = Self::unread_count(cache, &row.hashes, &self.pending_read_mutations);
        }
    }

    fn is_unread_with_pending(
        article: &ArticleHead,
        pending_read_mutations: &HashMap<String, (u64, bool)>,
    ) -> bool {
        !pending_read_mutations
            .get(&article.hash)
            .map(|&(_, read)| read)
            .unwrap_or(article.read)
    }

    fn apply_pending_read_mutations(
        articles: &mut [ArticleHead],
        pending_read_mutations: &HashMap<String, (u64, bool)>,
    ) {
        for article in articles {
            if let Some((_, read)) = pending_read_mutations.get(&article.hash).copied() {
                article.read = read;
            }
        }
    }

    /// The open article's read state as it is now; its text never changes.
    fn refresh_open_article(&mut self, cache: &Cache) {
        let Some(open) = self.open_article.as_mut() else {
            return;
        };
        let pending = self.pending_read_mutations.get(&open.hash);
        let listed = self.articles.iter().find(|head| head.hash == open.hash);
        if let Some(read) = pending
            .map(|&(_, read)| read)
            .or_else(|| listed.map(|head| head.read))
            .or_else(|| cache.get_head(&open.hash).map(|head| head.read))
        {
            open.read = read;
        }
    }

    fn select_visible_article_by_hash(&mut self, hash: &str) -> bool {
        if let Some(selected) = self
            .visible
            .iter()
            .position(|&idx| self.articles.get(idx).is_some_and(|a| a.hash == hash))
        {
            self.selected_article = selected;
            true
        } else {
            false
        }
    }

    /// Works `visible` out again, for articles or a search that changed:
    /// the texts searched are read from the store, one at a time. One the
    /// store dropped since is searched by its title.
    fn refilter(&mut self, cache: &Cache) {
        let query = self.search.text().to_lowercase();
        let shows = |head: &ArticleHead| {
            let text = cache.get_article(&head.hash);
            let (description, content) = text.as_ref().map_or(("", ""), |article| {
                (article.description.as_str(), article.content.as_str())
            });
            format!(
                "{} {} {}",
                head.title.to_lowercase(),
                description.to_lowercase(),
                content.to_lowercase()
            )
            .contains(&query)
        };
        self.visible = self
            .articles
            .iter()
            .enumerate()
            .filter(|(_, head)| query.is_empty() || shows(head))
            .map(|(index, _)| index)
            .collect();
    }

    fn current_article(&self) -> Option<Current<'_>> {
        let open = self.open_article.as_ref();
        if let Some(article) = open.filter(|_| self.view == View::Article) {
            return Some(Current {
                hash: &article.hash,
                link: &article.link,
                published: article.published.as_deref(),
                read: article.read,
            });
        }
        self.selected_list_article().map(|head| Current {
            hash: &head.hash,
            link: &head.link,
            published: head.published.as_deref(),
            read: head.read,
        })
    }

    fn selected_list_article(&self) -> Option<&ArticleHead> {
        self.articles.get(*self.visible.get(self.selected_article)?)
    }

    fn selected_list_article_hash(&self) -> Option<String> {
        self.selected_list_article()
            .map(|article| article.hash.clone())
    }

    /// Opens the selected article whole from the store, read as the list
    /// shows it: a mark may still be on its way there.
    fn sync_open_article_to_selection(&mut self, cache: &Cache) {
        self.open_article = self.selected_list_article().and_then(|head| {
            cache.get_article(&head.hash).map(|article| Article {
                read: head.read,
                ..article
            })
        });
    }

    fn apply_article_read(&mut self, hash: &str, read: bool) {
        for article in self.articles.iter_mut().filter(|a| a.hash == hash) {
            article.read = read;
        }
        if let Some(article) = self
            .open_article
            .as_mut()
            .filter(|article| article.hash == hash)
        {
            article.read = read;
        }
    }

    fn feed_row_count(&self) -> usize {
        self.feeds.len() + 3
    }

    fn log_row_index(&self) -> usize {
        self.feeds.len() + 2
    }

    fn scope_for_selected_feed(&self) -> FeedScope {
        if self.selected_feed == 0 {
            FeedScope::All
        } else if self.selected_feed == 1 {
            FeedScope::Unread
        } else if self.selected_feed >= self.log_row_index() {
            FeedScope::All
        } else {
            // Rows 2.. are the feeds; a row past them scopes to everything.
            self.selected_feed
                .checked_sub(2)
                .and_then(|i| self.feeds.get(i))
                .map_or(FeedScope::All, |feed| FeedScope::Feed(feed.url.clone()))
        }
    }

    fn total_articles(&self) -> usize {
        self.feeds.iter().map(|f| f.hashes.len()).sum()
    }

    fn total_unread(&self) -> usize {
        self.feeds.iter().map(|f| f.unread).sum()
    }

    fn log_path(&self) -> Option<PathBuf> {
        match self.log_tab {
            LogTab::News => crate::log::news_log_path(),
            LogTab::Debug => crate::log::debug_log_path(),
        }
    }

    /// The shown log's path for the header and errors, or why there is none.
    fn log_name(&self) -> String {
        self.log_path().map_or_else(
            || td_ui::xdg::Base::Cache.missing(),
            |path| path.display().to_string(),
        )
    }

    /// How many lines the shown log has, or nothing for one that cannot be
    /// read: `count_log` over this log's kept count and resume point.
    fn current_log_entry_count(&self) -> Option<usize> {
        let tab = log_tab_index(self.log_tab);
        count_log(
            &self.log_path()?,
            self.log_count.get(tab)?,
            self.log_window_hint.get(tab)?,
        )
    }
}

/// `text` as the pane's document admits it: CRLF is one newline, a
/// control scalar other than newline and tab (a feed may carry one in a
/// title) is the replacement character, a leading byte order mark goes,
/// and the text is cut at the document's size ceiling.
fn pane_source(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut source = String::with_capacity(text.len());
    for c in text.replace("\r\n", "\n").chars() {
        let shown = match c {
            '\n' | '\t' => c,
            c if c <= '\u{1f}' || c == '\u{7f}' => '\u{fffd}',
            c => c,
        };
        if source.len() + shown.len_utf8() > td_ui::editor_text::MAX_FILE_BYTES {
            break;
        }
        source.push(shown);
    }
    source
}

/// The document pane's rectangle, none for a body with no room.
fn pane_rect(body: Rect) -> Option<Rect> {
    (body.width > 0 && body.height > 0).then_some(body)
}

/// `index` moved by `by` within `count`, the extremes meaning the ends.
fn step(index: usize, by: isize, count: usize) -> usize {
    let last = count.saturating_sub(1);
    match by {
        isize::MIN => 0,
        isize::MAX => last,
        _ => index.saturating_add_signed(by).min(last),
    }
}

/// The reader's frame as a composition: what the window paints and what
/// a test reads back.
struct Frame<'a> {
    app: &'a App,
}

impl Composition for Frame<'_> {
    fn surface(&self) -> Surface {
        self.app.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let app = self.app;
        let layout = app.layout();
        if let Some(clip) = damage.intersection(app.surface.bounds()) {
            sink(Draw {
                clip,
                primitive: Primitive::Fill {
                    rect: app.surface.bounds(),
                    color: PAPER,
                },
            });
        }
        layout.bar.emit(damage, sink);
        if let Some(field) = layout.search {
            field.emit(
                app.search.field("Search", app.search_mode, app.search_mode),
                damage,
                sink,
            );
        }
        if let Some(list) = layout.list {
            let rows = app.list_rows_shown(list);
            let (first, selected, total) = app.list_selection();
            list.emit(
                rows.iter().map(|(label, meta, marked)| Item {
                    label: label.as_str(),
                    meta: meta.as_str(),
                    enabled: true,
                    marked: *marked,
                }),
                first,
                selected,
                total,
                damage,
                sink,
            );
        }
        if let Some(strip) = layout.strip {
            strip.emit([("News", false), ("Debug", false)], damage, sink);
        }
        if layout.pane.is_some() {
            if let Ok(scene) = app.pane.scene(&[]) {
                scene.emit(damage, sink);
            }
        }
        layout.status.emit(app.status_line().chars(), damage, sink);
    }
}

/// An article as the pane shows it: its title, source and link, the
/// rendered body, and the links it carries, numbered as the picker does.
fn article_text(article: &Article, urls: &[String], columns: usize) -> String {
    let mut text = String::new();
    text.push_str(&views::strip_newlines(&article.title));
    text.push('\n');
    let published = article
        .published
        .as_deref()
        .and_then(normalize_datetime_to_local)
        .unwrap_or_else(|| "No date".to_string());
    text.push_str(&format!(
        "{} · {}\n",
        views::strip_newlines(&article.feed_name),
        published
    ));
    text.push('\n');
    let html = if article.content.trim().is_empty() {
        article.description.as_str()
    } else {
        article.content.as_str()
    };
    let body = td_html::to_text_within(html.as_bytes(), columns.max(20), HTML_LIMITS);
    // The renderer's reference definitions (`[1]: https://...`) are
    // dropped: the Links section below lists the same URLs.
    let mut rendered: Vec<&str> = body
        .lines()
        .filter(|line| !is_reference_link_def(line))
        .collect();
    while rendered.last().is_some_and(|line| line.is_empty()) {
        rendered.pop();
    }
    for line in rendered {
        text.push_str(line);
        text.push('\n');
    }
    if !urls.is_empty() {
        text.push_str("\nLinks:\n");
        for (index, url) in urls.iter().enumerate() {
            text.push_str(&format!("  [{}] {}\n", index + 1, url));
        }
    }
    text
}

/// Detect markdown reference link definitions like `[1]: https://example.com`
/// the renderer emits, so we can strip them from rendered output.
fn is_reference_link_def(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return false;
    }
    if let Some(bracket_end) = trimmed.find("]: ") {
        let label = &trimmed[1..bracket_end];
        // Reference labels are numeric, as the renderer numbers them
        label.chars().all(|c| c.is_ascii_digit()) && !label.is_empty()
    } else {
        false
    }
}

/// The links an article carries, as the picker numbers them: its own link,
/// then the `href`s and the plain URLs of the part of its HTML that
/// `HTML_LIMITS` lets a rendering read, each once.
fn article_links(article: &Article) -> Vec<String> {
    let mut links = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if !article.link.is_empty() {
        seen.insert(article.link.clone());
        links.push(article.link.clone());
    }
    let html = if article.content.trim().is_empty() {
        &article.description
    } else {
        &article.content
    };
    let read = HTML_LIMITS.read(html);
    let text = td_html::to_text_within(read.as_bytes(), 200, HTML_LIMITS);
    for url in extract_href_urls(read)
        .into_iter()
        .chain(extract_plain_urls(&text))
    {
        if seen.insert(url.clone()) {
            links.push(url);
        }
    }
    links
}

fn extract_href_urls(html: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let needle = "href=\"";
    let mut pos = 0;
    while let Some(start) = html[pos..].find(needle) {
        let url_start = pos + start + needle.len();
        pos = url_start;
        if let Some(end) = html[url_start..].find('"') {
            let url = &html[url_start..url_start + end];
            if url.starts_with("http://") || url.starts_with("https://") {
                urls.push(url.to_string());
            }
            pos = url_start + end + 1;
        }
    }
    urls
}

fn extract_plain_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"') {
        let word = word.trim_end_matches(['.', ',', ')', ']', ';']);
        if (word.starts_with("http://") || word.starts_with("https://")) && word.len() > 10 {
            urls.push(word.to_string());
        }
    }
    urls
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn find_next_unread_visible_index<F>(
    visible_indices: &[usize],
    selected_visible_idx: usize,
    mut is_unread: F,
) -> Option<usize>
where
    F: FnMut(usize) -> bool,
{
    if selected_visible_idx >= visible_indices.len() {
        return None;
    }

    for (idx, &vi) in visible_indices
        .iter()
        .enumerate()
        .skip(selected_visible_idx + 1)
    {
        if is_unread(vi) {
            return Some(idx);
        }
    }

    visible_indices
        .iter()
        .enumerate()
        .take(selected_visible_idx)
        .rev()
        .find(|&(_, &vi)| is_unread(vi))
        .map(|(idx, _)| idx)
}

fn refresh_status(
    reports: &[FeedRefreshReport],
    successes: usize,
    errors: usize,
    new_total: usize,
) -> String {
    if reports.is_empty() {
        return "No feeds refreshed".to_string();
    }
    if let [report] = reports {
        if let Some(error) = report.error.as_ref() {
            return format!("Fetch error: {}", error);
        }
        if report.new_articles == 0 {
            format!("{}: no new items", report.feed_name)
        } else {
            format!(
                "{}: {} new item(s), {} total ({} unread)",
                report.feed_name, report.new_articles, report.total, report.unread
            )
        }
    } else if errors == 0 {
        if new_total == 0 {
            format!("Refresh complete: {} feeds, no new items", successes)
        } else {
            format!(
                "Refresh complete: {} feeds, {} new item(s)",
                successes, new_total
            )
        }
    } else {
        format!(
            "Refresh complete: {} feeds, {} new item(s), {} error(s)",
            successes, new_total, errors
        )
    }
}

/// The scanner's read size: the most of a log a frame holds at once.
const LOG_CHUNK: usize = 64 * 1024;

/// The log's line count, kept in `known` and counted onward from the
/// length already counted, the log being written only by appending. A
/// log shorter than the one counted was truncated: its count and the
/// view's resume point in `hint` are dropped, since the bytes there are
/// not what they were, and it is counted afresh. A log truncated and
/// regrown past its counted length between two frames is not told
/// apart. Nothing for a log that cannot be read: one still as long as
/// the one counted keeps its count, the bytes counted being there yet,
/// and one that is not there keeps nothing.
fn count_log(
    path: &std::path::Path,
    known: &Cell<Option<LogCount>>,
    hint: &Cell<Option<(usize, u64)>>,
) -> Option<usize> {
    // A log that is not there is not the one counted: what comes to the
    // path next is counted from its start.
    let Some(len) = std::fs::metadata(path).ok().map(|meta| meta.len()) else {
        known.set(None);
        hint.set(None);
        return None;
    };
    let counted = known.get().filter(|counted| counted.len <= len);
    if counted.is_none() {
        known.set(None);
        hint.set(None);
    }
    if let Some(counted) = counted.filter(|counted| counted.len == len) {
        return Some(counted.total());
    }
    let mut count = counted.unwrap_or(LogCount::NONE);
    let (newlines, last, read) = count_newlines_from(path, count.len)?;
    count.newlines += newlines;
    count.len += read;
    if let Some(last) = last {
        count.ends_with_newline = last;
    }
    known.set(Some(count));
    Some(count.total())
}

/// Newlines from byte `from` of the file to its end, whether the last byte
/// read was one, and how many bytes were read; nothing for a file that
/// cannot be read, which is not a count.
fn count_newlines_from(path: &std::path::Path, from: u64) -> Option<(usize, Option<bool>, u64)> {
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0u8; LOG_CHUNK];
    let (mut newlines, mut last, mut read_total) = (0usize, None, 0u64);
    loop {
        let read = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => return None,
        };
        let chunk = buf.get(..read).unwrap_or_default();
        newlines += chunk.iter().filter(|&&byte| byte == b'\n').count();
        last = chunk.last().map(|&byte| byte == b'\n');
        read_total += read as u64;
    }
    Some((newlines, last, read_total))
}

/// `rows` lines of the log from line `start`, each cut to `width` columns,
/// read through one buffer from `from`, a line's index and the offset it
/// begins at, which may be the file's start or a line already found: a
/// line keeps at most the bytes `width` columns can need, so a line of any
/// length costs a frame a bounded amount, the lines skipped keep nothing,
/// and a line the log wrote in bytes that are not UTF-8 shows with the
/// replacement character. With the window comes where its first line
/// began, for the next frame to resume from. Nothing for a file that
/// cannot be read.
fn log_window(
    path: &std::path::Path,
    start: usize,
    rows: usize,
    width: usize,
    from: (usize, u64),
) -> Option<(Vec<String>, (usize, u64))> {
    let mut file = std::fs::File::open(path).ok()?;
    let (mut index, mut position) = from;
    file.seek(SeekFrom::Start(position)).ok()?;
    // Four bytes a character is the most UTF-8 needs.
    let keep = width.saturating_mul(4);
    let mut buf = vec![0u8; LOG_CHUNK];
    let mut window = Vec::with_capacity(rows);
    let mut line: Vec<u8> = Vec::new();
    let mut line_start = position;
    let mut first = None;
    let mut open = false;
    while window.len() < rows {
        let read = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => return None,
        };
        let mut chunk = buf.get(..read).unwrap_or_default();
        while !chunk.is_empty() && window.len() < rows {
            let end = chunk.iter().position(|&byte| byte == b'\n');
            let piece = chunk.get(..end.unwrap_or(chunk.len())).unwrap_or_default();
            if index >= start {
                first.get_or_insert((index, line_start));
                let room = keep.saturating_sub(line.len());
                line.extend_from_slice(piece.get(..piece.len().min(room)).unwrap_or_default());
            }
            open = true;
            match end {
                Some(at) => {
                    if index >= start {
                        window.push(finish_log_line(&mut line, width));
                    }
                    index += 1;
                    open = false;
                    position += at as u64 + 1;
                    line_start = position;
                    chunk = chunk.get(at + 1..).unwrap_or_default();
                }
                None => {
                    position += piece.len() as u64;
                    chunk = &[];
                }
            }
        }
    }
    if open && index >= start && window.len() < rows {
        first.get_or_insert((index, line_start));
        window.push(finish_log_line(&mut line, width));
    }
    Some((window, first.unwrap_or((index, line_start))))
}

fn finish_log_line(line: &mut Vec<u8>, width: usize) -> String {
    let text = String::from_utf8_lossy(line);
    let shown = views::truncate(text.trim_end_matches('\r'), width);
    line.clear();
    shown
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    use crate::cache::Cache;
    use crate::config::{Config, FeedConfig, UiConfig};
    use crate::feed::FeedMeta;
    use crate::testing::tempdir;
    use std::sync::mpsc;
    use td_ui::window::Refusal;

    /// A clipboard that records the copies it is asked, or refuses them.
    #[derive(Default)]
    pub(super) struct Board {
        pub(super) refuse: bool,
        pub(super) copies: Vec<Arc<str>>,
        pub(super) pastes: usize,
    }

    impl Clipboard for Board {
        fn available(&self) -> bool {
            true
        }
        fn has_text(&self) -> bool {
            !self.refuse
        }
        fn pasting(&self) -> bool {
            false
        }
        fn copy(&mut self, text: Arc<str>) -> Result<(), Refusal> {
            if self.refuse {
                return Err(Refusal::NoSerial);
            }
            self.copies.push(text);
            Ok(())
        }
        fn paste(&mut self) -> Result<(), Refusal> {
            if self.refuse {
                return Err(Refusal::NoSelection);
            }
            self.pastes += 1;
            Ok(())
        }
    }

    const FEED_URL: &str = "https://example.com/feed";
    const FEED_NAME: &str = "Example Feed";
    const ARTICLE_HASH: &str = "a1";

    /// The article body is rendered here and the reference definitions the
    /// renderer appends are stripped, because the Links section below the
    /// body lists the same URLs. That only works while the definitions look
    /// like `[n]: url`, which is a property of the renderer, so it is
    /// asserted against the renderer rather than assumed.
    #[test]
    fn the_renderer_marks_links_the_way_the_stripper_reads_them() {
        let html = concat!(
            r#"<p>Hello <a href="https://example.com/x">there</a>"#,
            r#" and <a href="https://example.com/y">here</a>.</p>"#
        );
        let text = td_html::to_text(html.as_bytes(), 60);
        let definitions: Vec<&str> = text
            .lines()
            .filter(|line| is_reference_link_def(line))
            .collect();
        assert_eq!(
            definitions,
            ["[1]: https://example.com/x", "[2]: https://example.com/y"]
        );
        // What is left is the prose, with the link text in place.
        let body: Vec<&str> = text
            .lines()
            .filter(|line| !is_reference_link_def(line) && !line.is_empty())
            .collect();
        assert_eq!(body, ["Hello [there][1] and [here][2]."]);
        // Nothing else is mistaken for a definition.
        assert!(!is_reference_link_def("[a]: https://example.com/x"));
        assert!(!is_reference_link_def("[1] https://example.com/x"));
    }

    /// An article is rendered within `HTML_LIMITS`: short paragraphs deep
    /// in quotes, whose output grows fastest with its markup, stop at the
    /// output budget, and markup past the input limit is never read; each
    /// ends the body with the renderer's notice.
    #[test]
    fn an_article_is_rendered_within_its_limits() {
        let article = |content: String| Article {
            hash: ARTICLE_HASH.to_string(),
            title: "Title".to_string(),
            link: String::new(),
            description: String::new(),
            content,
            published: None,
            feed_name: FEED_NAME.to_string(),
            read: false,
        };
        let notice = format!("\n{}\n", td_html::CUT_NOTICE);
        let mut nested = "<blockquote>".repeat(62);
        nested.push_str(&"<p>x</p>".repeat(HTML_LIMITS.input / 9));
        assert!(nested.len() <= HTML_LIMITS.input);
        let body = td_html::to_text_within(nested.as_bytes(), 80, HTML_LIMITS);
        let twice = td_html::Limits {
            output: 2 * HTML_LIMITS.output,
            ..HTML_LIMITS
        };
        let more = td_html::to_text_within(nested.as_bytes(), 80, twice);
        assert!(body.ends_with(&notice) && more.len() > body.len());
        let text = article_text(&article(nested), &[], 80);
        assert!(text.ends_with(&format!("\n\n{body}")), "{}", text.len());
        assert!(text.contains(&format!("{}x\n", "> ".repeat(30))));
        let mut long = "<p>start</p>".to_string();
        long.push_str(&" ".repeat(HTML_LIMITS.input - long.len()));
        long.push_str("<p>beyond</p>");
        let text = article_text(&article(long), &[], 80);
        assert!(text.ends_with(&notice) && text.contains("start"));
        assert!(!text.contains("beyond"));
    }

    /// The limits as measured against the jail (README.md, "Memory"): a
    /// rendering's peak is at most 100 bytes per byte of input read and
    /// 1.25 per byte of output budget (td-html/DESIGN.md, "Resident
    /// rendering cost"), and the pane keeps the last article's text, at
    /// most its budget, while the next renders. `BASELINE` is td-news's own
    /// resident memory at 2880x1800 with td-ui's three window buffers, and
    /// `MEMORY_HIGH` the jail's in recipes/src/recipes/news.rs, both
    /// reviewed by hand when either changes.
    #[test]
    fn the_html_limits_fit_the_jail() {
        const BASELINE: usize = 91_000_000;
        const MEMORY_HIGH: usize = 128 << 20;
        let rendering = 100 * HTML_LIMITS.input + HTML_LIMITS.output * 5 / 4;
        let kept = HTML_LIMITS.output;
        assert!(BASELINE + rendering + kept < MEMORY_HIGH);
    }

    /// The links listed are those of the part of the article a rendering
    /// reads and keeps: an `href` past the input limit and a plain URL past
    /// the output budget are not scanned, so a long article of distinct
    /// links costs no more than its rendering.
    #[test]
    fn an_article_s_links_are_scanned_within_its_limits() {
        let article = |content: String| Article {
            hash: ARTICLE_HASH.to_string(),
            title: "Title".to_string(),
            link: "https://own.example/".to_string(),
            description: String::new(),
            content,
            published: None,
            feed_name: FEED_NAME.to_string(),
            read: false,
        };
        let mut html =
            "<a href=\"https://early.example/\">e</a> https://plain.example/x".to_string();
        html.push_str(&" ".repeat(HTML_LIMITS.input - html.len()));
        html.push_str("<a href=\"https://beyond.example/\">b</a>");
        assert_eq!(
            article_links(&article(html)),
            [
                "https://own.example/",
                "https://early.example/",
                "https://plain.example/x"
            ]
        );
        // Some 20 MiB of output, past the budget but within the default.
        let mut nested = "<blockquote>".repeat(62);
        nested.push_str(&"<p>x</p>".repeat(2_500));
        nested.push_str("<p>https://late.example/page</p>");
        let whole = td_html::to_text(nested.as_bytes(), 200);
        assert!(whole.contains("https://late.example/page"));
        assert_eq!(article_links(&article(nested)), ["https://own.example/"]);
    }

    #[test]
    fn a_log_is_counted_and_shown_in_bounded_pieces() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("log");
        let count = |from: u64| count_newlines_from(&path, from).unwrap();
        let total = |from: u64, known: LogCount| {
            let (newlines, last, read) = count(from);
            LogCount {
                len: known.len + read,
                newlines: known.newlines + newlines,
                ends_with_newline: last.unwrap_or(known.ends_with_newline),
            }
        };
        for (content, expected) in [("", 0), ("a\n", 1), ("a\nb", 2), ("a\nb\n", 2), ("\n\n", 2)] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(total(0, LogCount::NONE).total(), expected, "{content:?}");
            assert_eq!(content.lines().count(), expected, "{content:?}");
        }
        // A log that grew is counted onward from where the count stopped.
        std::fs::write(&path, "a\nb").unwrap();
        let known = total(0, LogCount::NONE);
        assert_eq!((known.len, known.total()), (3, 2));
        std::fs::write(&path, "a\nb\nc\n").unwrap();
        let grown = total(known.len, known);
        assert_eq!((grown.len, grown.total()), (6, 3));
        // A window: cut to the width, a carriage return dropped, bytes that
        // are not UTF-8 replaced, past the read size, and the last line
        // unterminated.
        let mut big = "x\n".repeat(100_000).into_bytes();
        big.extend_from_slice(b"wide\xffline\r\nlast");
        std::fs::write(&path, &big).unwrap();
        assert_eq!(total(0, LogCount::NONE).total(), 100_002);
        let window =
            |start, rows, width, from| log_window(&path, start, rows, width, from).unwrap();
        assert_eq!(
            window(99_999, 5, 3, (0, 0)),
            (
                vec!["x".to_string(), "wid".into(), "las".into()],
                (99_999, 199_998)
            )
        );
        // Resumed from a line already found, the same window.
        assert_eq!(
            window(100_000, 1, 80, (99_999, 199_998)),
            (vec!["wide\u{FFFD}line".to_string()], (100_000, 200_000))
        );
        assert_eq!(window(100_002, 5, 80, (0, 0)).0, Vec::<String>::new());
        // The resume point is used, not merely consistent with a scan from
        // the start; and with three-byte lines, 65,536 being one past a
        // multiple of three, window lines straddle the reads.
        std::fs::write(&path, "a\nb\nc\n").unwrap();
        assert_eq!(window(0, 3, 80, (0, 4)).0, ["c"]);
        std::fs::write(&path, "ab\n".repeat(60_000)).unwrap();
        let found = window(50_000, 3, 80, (0, 0));
        assert_eq!(found, (vec!["ab".to_string(); 3], (50_000, 150_000)));
        assert_eq!(window(50_001, 1, 80, found.1).1, (50_001, 150_003));
        // Lines that straddle the read size, terminated and not: a count
        // that closed each chunk's last line would be off by the chunks.
        let straddling = "ab\n".repeat(50_000);
        std::fs::write(&path, &straddling).unwrap();
        assert_eq!(total(0, LogCount::NONE).total(), straddling.lines().count());
        let unterminated = format!("{}tail", "y\n".repeat(50_000));
        std::fs::write(&path, &unterminated).unwrap();
        assert_eq!(total(0, LogCount::NONE).total(), 50_001);
        assert_eq!(window(50_000, 2, 80, (0, 0)).0, ["tail"]);
        // A file that cannot be read is not a count of zero.
        let missing = dir.path().join("missing");
        assert!(count_newlines_from(&missing, 0).is_none());
        assert!(log_window(&missing, 0, 1, 1, (0, 0)).is_none());
        // The kept count follows growth and starts over, dropping the
        // view's resume point, when the log shrank.
        let known = Cell::new(None);
        let hint = Cell::new(None);
        std::fs::write(&path, "a\nb\nc\n").unwrap();
        assert_eq!(count_log(&path, &known, &hint), Some(3));
        hint.set(Some((2, 4)));
        std::fs::write(&path, "a\nb\nc\nd").unwrap();
        assert_eq!(count_log(&path, &known, &hint), Some(4));
        assert_eq!(hint.get(), Some((2, 4)));
        std::fs::write(&path, "x\n").unwrap();
        assert_eq!(count_log(&path, &known, &hint), Some(1));
        assert_eq!(hint.get(), None);
        assert_eq!(count_log(&missing, &known, &hint), None);
        // A shrunk log whose recount fails keeps no count to resume from:
        // a directory has a length, and a read of it fails. Regrown past
        // the counted length, the log is counted from its start.
        let known = Cell::new(None);
        let hint = Cell::new(None);
        std::fs::write(&path, "ab\n".repeat(3_000)).unwrap();
        assert_eq!(count_log(&path, &known, &hint), Some(3_000));
        hint.set(Some((1_500, 4_500)));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() < 9_000);
        assert_eq!(count_log(&path, &known, &hint), None);
        assert_eq!(
            (known.get().map(|count| count.len), hint.get()),
            (None, None)
        );
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, "abcd\n".repeat(2_000)).unwrap();
        assert_eq!(count_log(&path, &known, &hint), Some(2_000));
        // Gone, then back and longer: counted from its start too.
        hint.set(Some((1_000, 5_000)));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(count_log(&path, &known, &hint), None);
        assert_eq!(
            (known.get().map(|count| count.len), hint.get()),
            (None, None)
        );
        std::fs::write(&path, "abcde\n".repeat(2_000)).unwrap();
        assert_eq!(count_log(&path, &known, &hint), Some(2_000));
    }

    #[test]
    fn next_unread_scans_downward_first() {
        let visible = vec![0, 1, 2, 3, 4];
        let unread = [false, false, false, true, true];
        let next = find_next_unread_visible_index(&visible, 1, |article_idx| unread[article_idx]);
        assert_eq!(next, Some(3));
    }

    #[test]
    fn next_unread_falls_back_upward() {
        let visible = vec![0, 1, 2, 3, 4];
        let unread = [false, true, false, false, false];
        let next = find_next_unread_visible_index(&visible, 2, |article_idx| unread[article_idx]);
        assert_eq!(next, Some(1));
    }

    #[test]
    fn next_unread_returns_none_when_missing() {
        let visible = vec![0, 1, 2, 3, 4];
        let unread = [false, false, false, false, false];
        let next = find_next_unread_visible_index(&visible, 2, |article_idx| unread[article_idx]);
        assert_eq!(next, None);
    }

    #[test]
    fn marking_read_snapshots_the_selected_hashes_before_the_worker_runs() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.path().join("news.tdkv")).unwrap();
        seed_cache(&cache, false);
        let mut app = App::new(&test_config(), &cache, true).unwrap();
        let (send, receive) = mpsc::channel();
        app.handle_key(Key::Char('u'), "u", &cache, &send);
        let BackendCommand::MarkFeedRead { hashes, .. } = receive.try_recv().unwrap() else {
            panic!("expected a mark-read command")
        };
        assert!(hashes.iter().eq([ARTICLE_HASH]));
        let mut other = app.feeds[0].clone();
        other.url = "https://example.org/other".into();
        other.hashes = vec!["other".into()];
        app.feeds.push(other);
        let mut duplicate = app.feeds[0].clone();
        duplicate.hashes = vec!["duplicate".into()];
        app.feeds.push(duplicate);
        for selected in [0, 1, 2, 3, 4] {
            app.selected_feed = selected;
            let expected: &[&str] = match selected {
                2 | 4 => &[ARTICLE_HASH, "duplicate"],
                3 => &["other"],
                _ => &[ARTICLE_HASH, "other", "duplicate"],
            };
            // The worker's copy and the reader's own, two each, and room
            // to keep the latter.
            for attempts in 0..=5 {
                app.admission = td_alloc::Alloc::new(attempts);
                app.pending_feed_marks = Vec::new();
                app.status = "".into();
                app.pending_redraw = false;
                app.handle_key(Key::Char('u'), "u", &cache, &send);
                assert!(app.pending_redraw);
                if attempts < 5 {
                    assert_eq!(app.status, "Selection too large");
                    assert!(receive.try_recv().is_err());
                } else {
                    let BackendCommand::MarkFeedRead { hashes, .. } = receive.try_recv().unwrap()
                    else {
                        panic!("expected a mark-read command")
                    };
                    assert_eq!(app.status, "Marking read...");
                    assert!(hashes.iter().eq(expected.iter().copied()));
                }
            }
        }
    }

    /// Marks the worker has not got to, behind a slow fetch, are saved as
    /// the window closes, each article's latest, and the worker's own
    /// late write of an older one is refused.
    #[test]
    fn marks_that_wait_for_the_worker_are_saved_at_the_close() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("news.tdkv");
        let cache = Cache::open_at(path.clone()).unwrap();
        seed_two_unread_articles(&cache);
        let mut app = App::new(&test_config(), &cache, true).unwrap();
        let (send, receive) = mpsc::channel();
        let mut press = |chords: &[&str]| {
            for chord in chords {
                let input = Input::Key {
                    chord,
                    repeat: false,
                };
                app.input(input, &cache, &send);
            }
        };
        // The feed read, then one of its articles, still shown as unread,
        // read and unread again.
        press(&["Down", "Down", "u", "Return", "Return", "u"]);
        let own = app.open_article.as_ref().unwrap().hash.clone();
        assert!(cache.list_unread_articles().len() == 2, "nothing is saved");
        app.finish(&cache).unwrap();
        let unread = |cache: &Cache| -> Vec<String> {
            let unread = cache.list_unread_articles();
            unread.into_iter().map(|article| article.hash).collect()
        };
        assert_eq!(unread(&cache), [own.as_str()]);
        let mut late = 0;
        while let Ok(command) = receive.try_recv() {
            let refused = match command {
                BackendCommand::MarkFeedRead { hashes, .. } => cache.mark_read(hashes.iter(), true),
                BackendCommand::MarkRead { hash, read, .. } => cache.mark_read([hash], read),
                _ => continue,
            };
            assert!(refused.is_err());
            late += 1;
        }
        assert_eq!(late, 3);
        drop((app, cache));
        assert_eq!(unread(&Cache::open_at(path).unwrap()), [own.as_str()]);

        // A feed marked after its article was marked unread is read whole.
        let cache = Cache::open_at(dir.path().join("other.tdkv")).unwrap();
        seed_two_unread_articles(&cache);
        let mut app = App::new(&test_config(), &cache, true).unwrap();
        app.selected_feed_scope = Some(FeedScope::All);
        app.queue_read(ARTICLE_HASH.into(), false, &send);
        app.selected_feed = 2;
        assert_eq!(app.mark_feed_read(&send), "Marking read...");
        app.finish(&cache).unwrap();
        assert!(unread(&cache).is_empty());
    }

    #[test]
    fn bulk_selection_preserves_arbitrary_hashes_across_a_refresh() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.path().join("news.tdkv")).unwrap();
        let mut app = App::new(&test_config(), &cache, true).unwrap();
        let expected = ["", "é\0𝄞", "repeat", "repeat", ""];
        app.feeds[0].hashes = expected.iter().map(|s| s.to_string()).collect();
        let selected = app.selected_hashes(&td_alloc::Alloc::new(2)).unwrap();
        app.feeds[0].hashes.clear();
        assert!(app
            .selected_hashes(&td_alloc::Alloc::new(0))
            .unwrap()
            .iter()
            .next()
            .is_none());
        assert!(selected.iter().eq(expected));
    }

    #[test]
    fn pending_read_survives_refresh_reload_before_backend_ack() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        app.selected_feed_scope = Some(FeedScope::Feed(FEED_URL.to_string()));
        app.reload_articles(&cache);

        app.toggle_current_read(&cache, &cmd_tx);
        assert!(app.articles[0].read);

        app.handle_backend(
            BackendResponse::RefreshCompleted {
                manual: true,
                reports: Ok(vec![FeedRefreshReport {
                    feed_url: FEED_URL.to_string(),
                    feed_name: FEED_NAME.to_string(),
                    fetched_at: Some("2026-04-29 12:00:00".to_string()),
                    new_articles: 0,
                    total: 1,
                    unread: 1,
                    error: None,
                }]),
            },
            &cache,
        );

        assert!(app.articles[0].read);
        assert_eq!(app.feeds[0].unread, 0);
        assert_eq!(
            app.pending_read_mutations
                .get(ARTICLE_HASH)
                .map(|&(_, read)| read),
            Some(true)
        );
    }

    #[test]
    fn a_delayed_manual_report_displays_only_its_own_articles() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("cache")).unwrap();
        seed_cache(&cache, false);
        let mut app = App::new(&test_config(), &cache, false).unwrap();
        app.selected_feed_scope = Some(FeedScope::Feed(FEED_URL.into()));
        let mut newer = cache.get_article(ARTICLE_HASH).unwrap();
        newer.hash = "later".into();
        cache.put_articles(&[newer]);
        cache.put_feed_index(FEED_URL, &["later".into(), ARTICLE_HASH.into()]);
        app.handle_backend(
            BackendResponse::RefreshCompleted {
                manual: true,
                reports: Ok(vec![FeedRefreshReport {
                    feed_url: FEED_URL.into(),
                    feed_name: FEED_NAME.into(),
                    fetched_at: None,
                    new_articles: 0,
                    total: 1,
                    unread: 1,
                    error: None,
                }]),
            },
            &cache,
        );
        assert_eq!(app.feeds[0].hashes, [ARTICLE_HASH]);
        assert_eq!(app.feeds[0].unread, 1);
        assert_eq!(app.articles.len(), 1);
        assert_eq!(app.articles[0].hash, ARTICLE_HASH);
    }

    /// Hold an automatic fetch, queue a manual fetch and a feed mark, then
    /// release the two network replies one at a time. The child owns the
    /// fetch socket and XDG environment for this test alone.
    #[test]
    fn marking_during_a_fetch_leaves_new_arrivals_unread() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::time::Duration;

        if std::env::var_os("TD_NEWS_FETCH_RACE_CHILD").is_none() {
            let dir = tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ui::tests::marking_during_a_fetch_leaves_new_arrivals_unread",
                ])
                .current_dir(dir.path())
                .env("XDG_RUNTIME_DIR", ".")
                .env("XDG_CACHE_HOME", dir.path())
                .env("TD_NEWS_FETCH_RACE_CHILD", "1")
                .status()
                .unwrap();
            assert!(status.success());
            let reopened = Cache::open_at(dir.join("news.tdkv")).unwrap();
            assert!(reopened.get_article(ARTICLE_HASH).unwrap().read);
            assert_eq!(reopened.list_unread_articles().len(), 2);
            return;
        }

        std::fs::create_dir("td-fetch").unwrap();
        let listener = UnixListener::bind("td-fetch/socket").unwrap();
        let (requests, accepted) = mpsc::channel();
        std::thread::spawn(move || {
            for peer in listener.incoming().take(2) {
                let mut reader = BufReader::new(peer.unwrap());
                reader
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut line = String::new();
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\n" {
                        break;
                    }
                }
                requests.send(reader.into_inner()).unwrap();
            }
        });
        let cache = Cache::open_at(PathBuf::from("./news.tdkv")).unwrap();
        seed_cache(&cache, false);
        let config = test_config();
        let mut app = App::new(&config, &cache, false).unwrap();
        app.selected_feed = 2;
        let (tx, rx) = crate::backend::spawn(&config, cache.clone(), false);
        let wait = Duration::from_secs(5);
        let mut automatic = accepted.recv_timeout(wait).unwrap();
        app.handle_key(Key::Char('g'), "g", &cache, &tx);
        app.handle_key(Key::Char('u'), "u", &cache, &tx);
        let reply = |peer: &mut std::os::unix::net::UnixStream, title: &str| {
            let xml = format!("<rss><channel><title>Feed</title><item><title>{title}</title><link>https://example.com/{title}</link></item></channel></rss>");
            write!(peer, "td-fetch 1\nstatus 200\nbody {}\n\n{xml}", xml.len()).unwrap();
        };
        reply(&mut automatic, "automatic");
        drop(automatic);
        let mut manual = accepted.recv_timeout(wait).unwrap();
        app.handle_backend(rx.recv_timeout(wait).unwrap(), &cache);
        assert_eq!(
            app.feeds[0].hashes.len(),
            1,
            "automatic reply consumed the manual request"
        );
        reply(&mut manual, "manual");
        drop(manual);
        app.handle_backend(rx.recv_timeout(wait).unwrap(), &cache);
        app.handle_backend(rx.recv_timeout(wait).unwrap(), &cache);
        assert_eq!((app.feeds[0].hashes.len(), app.feeds[0].unread), (3, 2));
        assert!(cache.get_article(ARTICLE_HASH).unwrap().read);
        assert_eq!(cache.list_unread_articles().len(), 2);
        tx.send(BackendCommand::Shutdown).unwrap();
        drop(tx);
        assert!(matches!(
            rx.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    /// Under `--offline` a refresh asks nothing of the worker and says so,
    /// in both lists; without it a worker that is gone is said too.
    #[test]
    fn a_refresh_offline_or_without_a_worker_says_so() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("news.tdkv")).unwrap();
        seed_cache(&cache, false);
        for offline in [true, false] {
            let mut app = App::new(&test_config(), &cache, offline).unwrap();
            let (send, receive) = mpsc::channel();
            for (chord, online) in [
                ("g", "Refreshing feeds..."),
                ("G", "Refreshing feeds..."),
                ("Down", "Refreshing feeds..."),
                ("Down", "Refreshing feeds..."),
                ("g", "Refreshing Example Feed..."),
                ("Return", "Refreshing Example Feed..."),
                ("g", "Refreshing Example Feed..."),
                ("G", "Refreshing feeds..."),
            ] {
                let input = Input::Key {
                    chord,
                    repeat: false,
                };
                app.input(input, &cache, &send);
                assert_eq!(app.status, if offline { OFFLINE } else { online });
            }
            assert_eq!(receive.try_iter().count(), if offline { 0 } else { 5 });
            drop(receive);
            app.handle_key(Key::Char('g'), "g", &cache, &send);
            assert_eq!(app.status, if offline { OFFLINE } else { WORKER_GONE });
        }
    }

    /// A press on a list row selects it, the action bar's labels stand
    /// for keys, a press below the last row is nothing, and with the
    /// mouse off in the configuration a press is nothing at all.
    #[test]
    fn a_press_selects_the_feed_row_under_it_and_a_bar_label_is_its_key() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        app.selected_feed = 1;
        let layout = app.layout();
        let list = layout.list.expect("list");
        let press = |app: &mut App, x: i64, y: i64| {
            for phase in [PointerPhase::Press, PointerPhase::Release] {
                let input = Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: false,
                    follow: false,
                };
                app.input(input, &cache, &cmd_tx);
            }
        };
        let row = |index: usize| list.row(index).expect("row");
        press(&mut app, 10, row(0).y + 3);
        assert_eq!(app.selected_feed, 0);
        let last = app.feed_row_count() - 1;
        press(&mut app, 10, row(last).y + 3);
        assert_eq!(app.selected_feed, last);
        press(&mut app, 10, row(last + 1).y + 3);
        assert_eq!(app.selected_feed, last, "below the last row");
        // The bar's "Help" is the `?` key, which asks for the key list.
        let help = layout.bar.header(4).expect("help label");
        press(&mut app, help.x + 2, help.y + 2);
        assert!(std::mem::take(&mut app.show_keys));
        assert_eq!(app.view, View::FeedList);
        app.mouse_config = false;
        press(&mut app, 10, row(0).y + 3);
        assert_eq!(app.selected_feed, last, "the mouse off");
    }

    /// The link picker's bar has the Help label every other bar has: a
    /// press on it asks the window for the key list and leaves the
    /// picker as it was.
    #[test]
    fn the_link_pickers_help_label_asks_for_the_key_list() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        for chord in ["Down", "Down", "Return", "Return"] {
            let input = Input::Key {
                chord,
                repeat: false,
            };
            app.input(input, &cache, &cmd_tx);
        }
        assert_eq!(app.view, View::Article);
        app.article_urls = vec!["https://a.test/".into(), "https://b.test/".into()];
        app.url_picking = true;
        app.url_cursor = 1;
        let layout = app.layout();
        let index = LINKS_LABELS
            .iter()
            .position(|label| *label == keys::BUTTON)
            .expect("a Help label");
        let help = layout.bar.header(index).expect("help label");
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            let input = Input::Pointer {
                phase,
                x: help.x + 2,
                y: help.y + 2,
                extend: false,
                follow: false,
            };
            app.input(input, &cache, &cmd_tx);
        }
        assert!(std::mem::take(&mut app.show_keys));
        assert!(app.url_picking, "the picker stays");
        assert_eq!(app.url_cursor, 1);
        assert_eq!(app.view, View::Article);
    }

    /// A Control-press on a link in an opened article opens it through the
    /// configured browser, the status saying what the opener answered, and
    /// is no press of the pane's: the caret stays, and the next press is a
    /// first click. Off a link it is a plain press, as it is in the log,
    /// whose lines are cut at the pane's width; with the mouse off in the
    /// configuration it is nothing.
    #[test]
    fn a_control_press_on_a_link_opens_it_and_elsewhere_is_a_plain_press() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        // A browser that cannot start: the test opens nothing.
        let browser = "/nonexistent/td-news-browser";
        app.browser = Some(browser.to_string());
        for chord in ["Down", "Down", "Return", "Return"] {
            let input = Input::Key {
                chord,
                repeat: false,
            };
            app.input(input, &cache, &cmd_tx);
        }
        assert_eq!(app.view, View::Article);
        app.prepare_frame();
        let pointer = |app: &mut App, x: i64, y: i64, follow: bool| {
            for phase in [PointerPhase::Press, PointerPhase::Release] {
                let input = Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: false,
                    follow: follow && phase == PointerPhase::Press,
                };
                app.input(input, &cache, &cmd_tx);
            }
        };
        let rect = app.layout().pane.expect("a pane");
        let (tab, revision) = app.pane_target().expect("the article");
        let text = app.pane.editor().document(tab).unwrap().text().to_string();
        let mut on = Vec::new();
        let mut off = Vec::new();
        for dy in (0..i64::from(rect.height)).step_by(4) {
            for dx in (0..i64::from(rect.width)).step_by(4) {
                let (x, y) = (rect.x + dx, rect.y + dy);
                match app.pane.link_at(tab, revision, x, y).unwrap() {
                    Some(range) => {
                        assert_eq!(&text[range], "https://example.com/1");
                        on.push((x, y));
                    }
                    None => off.push((x, y)),
                }
            }
        }
        let first = *on.first().expect("the link is shown");
        let row: Vec<_> = on.iter().filter(|point| point.1 == first.1).collect();
        let middle = *row[row.len() / 2];
        let off = *off
            .iter()
            .find(|point| point.1 == first.1 && point.0 > row[row.len() - 1].0)
            .expect("the row goes on past the link");
        let selection = |app: &App| {
            let tab = app.pane_tab.expect("a document in the pane");
            app.pane.editor().document(tab).unwrap().selection()
        };
        // Without Control a press on the link is the pane's.
        pointer(&mut app, middle.0, middle.1, false);
        let placed = selection(&app);
        assert!(placed.caret > text.find("https://").unwrap(), "{placed:?}");
        // With Control it opens the link, and the caret stays.
        app.status = "".into();
        pointer(&mut app, first.0, first.1, true);
        assert!(
            app.status
                .starts_with(&format!("Failed to open browser: {browser}: ")),
            "{}",
            app.status
        );
        assert_eq!(selection(&app), placed, "the press was not the pane's");
        assert!(!app.pane_drag);
        // A plain press on the link just after the followed one is a first
        // click, not the second of a pair with the press before it.
        pointer(&mut app, middle.0, middle.1, false);
        assert_eq!(selection(&app), placed, "a first click, not a word");
        // With Control off a link it is a plain press.
        app.status = "".into();
        pointer(&mut app, off.0, off.1, true);
        assert_ne!(selection(&app), placed);
        assert!(app.status.is_empty(), "{}", app.status);
        // With the mouse off nothing opens.
        app.mouse_config = false;
        pointer(&mut app, first.0, first.1, true);
        assert!(app.status.is_empty(), "{}", app.status);
        // A listed link is opened however it ends: its ends are the
        // markup's, not the text rule's; its scheme in any case.
        for listed in [
            "https://en.wikipedia.org/wiki/Rust_(language)",
            "HTTPS://example.com/article",
        ] {
            app.article_urls = vec![listed.to_string()];
            app.open_url(0);
            assert!(
                app.status
                    .starts_with(&format!("Failed to open browser: {browser}: ")),
                "{listed}: {}",
                app.status
            );
        }
        // In the log a Control-press on a link is a plain press.
        app.mouse_config = true;
        app.view = View::Log;
        app.set_pane_text(PaneText::NoArticle, "fetch https://e.example/log\n");
        let layout = app.layout();
        app.place_pane(&layout);
        let rect = layout.pane.expect("the log's pane");
        let (tab, revision) = app.pane_target().expect("the log");
        let at = (0..i64::from(rect.height))
            .step_by(4)
            .flat_map(|dy| {
                (0..i64::from(rect.width))
                    .step_by(4)
                    .map(move |dx| (rect.x + dx, rect.y + dy))
            })
            .find(|&(x, y)| matches!(app.pane.link_at(tab, revision, x, y), Ok(Some(_))))
            .expect("the log's link is shown");
        let before = selection(&app);
        app.status = "".into();
        pointer(&mut app, at.0, at.1, true);
        assert!(app.status.is_empty(), "{}", app.status);
        assert_ne!(selection(&app), before, "a plain press");
    }

    /// While Control is held over a link in an opened article the pane
    /// underlines the link a Control-press there would follow, asking a
    /// redraw only when what is underlined changes; off it, outside the
    /// pane, with the mouse off or in the log, nothing is.
    #[test]
    fn control_held_over_a_link_underlines_it_where_a_press_would_follow() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        for chord in ["Down", "Down", "Return", "Return"] {
            let input = Input::Key {
                chord,
                repeat: false,
            };
            app.input(input, &cache, &cmd_tx);
        }
        assert_eq!(app.view, View::Article);
        app.prepare_frame();
        let points = |app: &App| -> Vec<(i64, i64)> {
            let rect = app.layout().pane.expect("a pane");
            (0..i64::from(rect.height))
                .step_by(4)
                .flat_map(|dy| {
                    (0..i64::from(rect.width))
                        .step_by(4)
                        .map(move |dx| (rect.x + dx, rect.y + dy))
                })
                .collect()
        };
        let (tab, revision) = app.pane_target().expect("the article");
        let (on, off): (Vec<_>, Vec<_>) = points(&app)
            .into_iter()
            .partition(|&(x, y)| matches!(app.pane.link_at(tab, revision, x, y), Ok(Some(_))));
        assert!(on.len() > 1, "the link is shown");
        let link = app.pane.link_at(tab, revision, on[0].0, on[0].1).unwrap();
        let hover = |app: &mut App, at: Option<(i64, i64)>| {
            app.pending_redraw = false;
            app.input(Input::Hover(at), &cache, &cmd_tx);
            app.pending_redraw
        };
        assert!(hover(&mut app, Some(on[0])));
        assert_eq!(app.pane.hovered_link(), link);
        assert!(!hover(&mut app, Some(on[1])), "the same link");
        assert!(hover(&mut app, Some(off[0])));
        assert_eq!(app.pane.hovered_link(), None);
        assert!(hover(&mut app, Some(on[0])));
        let rect = app.layout().pane.expect("a pane");
        assert!(hover(&mut app, Some((rect.x, rect.y - 1))));
        assert_eq!(app.pane.hovered_link(), None, "outside the pane");
        assert!(hover(&mut app, Some(on[0])));
        assert!(hover(&mut app, None));
        assert_eq!(app.pane.hovered_link(), None);
        // With the mouse off a press follows nothing, so nothing shows.
        app.mouse_config = false;
        assert!(!hover(&mut app, Some(on[0])));
        // Turned on between inputs, the frame finds the point again.
        app.mouse_config = true;
        app.prepare_frame();
        assert_eq!(app.pane.hovered_link(), link);
        // The log's lines are cut at the pane's width: none is followed,
        // so none is underlined.
        assert!(hover(&mut app, None));
        app.view = View::Log;
        app.set_pane_text(PaneText::NoArticle, "fetch https://e.example/log\n");
        let layout = app.layout();
        app.place_pane(&layout);
        let (tab, revision) = app.pane_target().expect("the log");
        let at = points(&app)
            .into_iter()
            .find(|&(x, y)| matches!(app.pane.link_at(tab, revision, x, y), Ok(Some(_))))
            .expect("the log's link is shown");
        assert!(!hover(&mut app, Some(at)));
        assert_eq!(app.pane.hovered_link(), None);
    }

    /// `[ui].scrolloff` keeps that many rows shown past the selection as it
    /// moves down and up a list, the window stopping at the list's ends;
    /// its default keeps none, the least move that shows the selection.
    #[test]
    fn scrolloff_keeps_rows_shown_past_the_selection() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let mut config = test_config();
        config.feeds = (0..40)
            .map(|index| FeedConfig {
                name: format!("Feed {index}"),
                url: format!("https://example.com/{index}/rss"),
            })
            .collect();
        config.ui.scrolloff = 3;
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        let key = |app: &mut App, chord: &str| {
            let input = Input::Key {
                chord,
                repeat: false,
            };
            app.input(input, &cache, &cmd_tx);
            app.prepare_frame();
        };
        app.prepare_frame();
        let rows = app.list_rows();
        assert!(rows > 8 && rows < app.feed_row_count(), "{rows}");
        // Down to the row three above the window's last: still at the top.
        for _ in 0..rows - 4 {
            key(&mut app, "Down");
        }
        assert_eq!((app.selected_feed, app.feed_first), (rows - 4, 0));
        // One more and the window follows, three rows kept below.
        key(&mut app, "Down");
        assert_eq!((app.selected_feed, app.feed_first), (rows - 3, 1));
        key(&mut app, "Down");
        assert_eq!((app.selected_feed, app.feed_first), (rows - 2, 2));
        // At the end the window stops and the last rows are shown.
        key(&mut app, "End");
        let last = app.feed_row_count() - 1;
        assert_eq!((app.selected_feed, app.feed_first), (last, last + 1 - rows));
        // Up through the kept rows leaves the window; past them it follows.
        for _ in 0..rows - 4 {
            key(&mut app, "Up");
        }
        assert_eq!(app.feed_first, last + 1 - rows);
        key(&mut app, "Up");
        assert_eq!(app.feed_first, last - rows);
        // Without the key, the selection reaches the window's last row
        // before it moves.
        config.ui.scrolloff = 0;
        let mut app = App::new(&config, &cache, true).expect("app");
        for _ in 0..rows - 1 {
            key(&mut app, "Down");
        }
        assert_eq!((app.selected_feed, app.feed_first), (rows - 1, 0));
        key(&mut app, "Down");
        assert_eq!((app.selected_feed, app.feed_first), (rows, 1));
    }

    /// A wheel frame moves a list's selection by its rows and the log's
    /// window likewise; the page keys move by what the layout shows.
    #[test]
    fn a_wheel_frame_moves_the_selection_and_the_log_window_by_its_rows() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        let wheel = |app: &mut App, rows: isize| {
            app.input(Input::Wheel { rows, columns: 0 }, &cache, &cmd_tx);
        };
        let key = |app: &mut App, chord: &str| {
            let input = Input::Key {
                chord,
                repeat: false,
            };
            app.input(input, &cache, &cmd_tx);
        };
        wheel(&mut app, 1);
        assert_eq!(app.selected_feed, 1);
        wheel(&mut app, -3);
        assert_eq!(app.selected_feed, 0);
        key(&mut app, "End");
        assert_eq!(app.selected_feed, app.feed_row_count() - 1);
        app.view = View::Log;
        wheel(&mut app, 1);
        assert_eq!(app.log_scroll, 1);
        let page = app.pane_rows();
        let pane = app.layout().pane.expect("pane");
        assert_eq!(page, pane.height as usize / 16, "rows of sixteen pixels");
        assert!(page > 1, "{page}");
        key(&mut app, "PageDown");
        assert_eq!(app.log_scroll, 1 + page);
        wheel(&mut app, -1);
        assert_eq!(app.log_scroll, page);
        key(&mut app, "Home");
        assert_eq!(app.log_scroll, 0);
        // End follows the log's end across frames; a step up leaves it
        // from the window last shown.
        key(&mut app, "End");
        app.prepare_frame();
        assert_eq!(app.log_scroll, usize::MAX);
        let start = app.log_start;
        wheel(&mut app, -1);
        assert_eq!(
            app.log_scroll,
            start.saturating_sub(1),
            "from the window shown"
        );
    }

    /// What the pane is given is what it admits: a control scalar in a
    /// title, a CRLF body and a leading byte order mark load, shown with
    /// the replacement character and one newline; the read state is the
    /// status row's, so a toggle changes it without reloading the
    /// document.
    #[test]
    fn the_pane_admits_a_feeds_text_and_the_status_follows_the_read_state() {
        assert_eq!(
            pane_source("\u{feff}A\u{7f}B\r\nC\u{1}\tD\n"),
            "A\u{fffd}B\nC\u{fffd}\tD\n"
        );
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        app.set_pane_text(PaneText::NoArticle, "x\u{7f}y");
        let tab = app.pane_tab.expect("loaded");
        let document = app.pane.editor().document(tab).expect("document");
        assert_eq!(document.text(), "x\u{fffd}y");
        app.selected_feed_scope = Some(FeedScope::Feed(FEED_URL.to_string()));
        app.reload_articles(&cache);
        app.enter_article_view(&cache, &cmd_tx);
        let shown = |app: &mut App| {
            app.prepare_frame();
            td_ui::driven::text(&Frame { app }).expect("text").2
        };
        // The status row is the frame's last line, the state leading it.
        let status = |text: &str| text.lines().last().unwrap_or("").trim().to_string();
        let text = shown(&mut app);
        assert!(status(&text).starts_with("read | "), "{text}");
        let tab = app.pane_tab;
        app.input(
            Input::Key {
                chord: "u",
                repeat: false,
            },
            &cache,
            &cmd_tx,
        );
        let text = shown(&mut app);
        assert!(status(&text).starts_with("unread | "), "{text}");
        assert_eq!(app.pane_tab, tab, "the document is not reloaded");
        assert_eq!(app.pane.editor().tabs().count(), 1);
    }

    /// The frame reads back as text: the feed rows with their counts and
    /// the status, then the article list, then an opened article in the
    /// pane, read-only, with its links numbered as the picker numbers
    /// them; a chord the reader does not claim reaches the pane and edits
    /// nothing there.
    #[test]
    fn the_frame_shows_the_feeds_and_an_opened_article_in_the_pane() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        let key = |app: &mut App, chord: &str| {
            let input = Input::Key {
                chord,
                repeat: false,
            };
            app.input(input, &cache, &cmd_tx);
        };
        let shown = |app: &mut App| {
            app.prepare_frame();
            td_ui::driven::text(&Frame { app }).expect("text").2
        };
        let text = shown(&mut app);
        for expected in [
            "[All]",
            "[Unread]",
            FEED_NAME,
            "1 unread of 1",
            "[Log]",
            "Offline mode",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        key(&mut app, "Down");
        key(&mut app, "Down");
        key(&mut app, "Return");
        assert_eq!(app.view, View::ArticleList);
        let text = shown(&mut app);
        assert!(text.contains("First"), "{text}");
        assert!(text.contains("Search"), "{text}");
        key(&mut app, "Return");
        assert_eq!(app.view, View::Article);
        let text = shown(&mut app);
        for expected in ["First", FEED_NAME, "content", "[1] https://example.com/1"] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        let tab = app.pane_tab.expect("the pane holds the article");
        let document = app.pane.editor().document(tab).expect("document");
        assert!(document.read_only());
        let revision = document.revision();
        key(&mut app, "Tab");
        key(&mut app, "Delete");
        let document = app.pane.editor().document(tab).expect("document");
        assert_eq!(document.revision(), revision, "the pane is not edited");
        assert_eq!(
            app.pane.editor().tabs().count(),
            1,
            "one document at a time"
        );
        // A copy with nothing selected is said; the whole article
        // selected and copied is the clipboard's, offered while the
        // chord is delivered, and what the clipboard answered is the
        // status.
        key(&mut app, "C-c");
        assert!(app.copy.is_none());
        assert!(shown(&mut app).contains("Nothing selected to copy"));
        key(&mut app, "C-a");
        key(&mut app, "C-c");
        let copied = app.copy.clone().expect("the selection");
        assert!(copied.contains("content"), "{copied}");
        assert!(copied.contains("[1] https://example.com/1"), "{copied}");
        let mut board = Board::default();
        app.serve_clipboard(&mut board);
        assert_eq!(board.copies, [copied]);
        assert!(app.copy.is_none());
        assert!(shown(&mut app).contains("Copied to the clipboard"));
        key(&mut app, "C-c");
        board.refuse = true;
        app.serve_clipboard(&mut board);
        assert_eq!(board.copies.len(), 1);
        let text = shown(&mut app);
        assert!(
            text.contains("Copy refused: the clipboard answers a key or button press only"),
            "{text}"
        );
        key(&mut app, "Down");
        assert!(
            !shown(&mut app).contains("Copy refused"),
            "the next key clears the note"
        );
        // No clipboard at all is said too: the reader has no kill ring to
        // fall back on.
        key(&mut app, "C-a");
        key(&mut app, "C-c");
        assert!(app.copy.is_some());
        app.serve_clipboard(&mut td_ui::window::NoClipboard);
        assert!(app.copy.is_none());
        assert!(
            shown(&mut app).contains("Copy refused: the compositor offers no clipboard"),
            "{}",
            shown(&mut app)
        );
        // Back to the list: the pane's article is closed with the view.
        key(&mut app, "q");
        assert_eq!(app.view, View::ArticleList);
        assert!(app.open_article.is_none());
        let text = shown(&mut app);
        assert!(text.contains(&format!("{FEED_NAME}: 1 articles")), "{text}");
        // A selection past the clipboard's ceiling is refused before the
        // clipboard is asked, with the reason: the article's pane, holding
        // a text that long until the next frame.
        key(&mut app, "Return");
        assert_eq!(app.view, View::Article);
        app.set_pane_text(
            PaneText::NoArticle,
            &"x".repeat(td_ui::editor_clipboard::MAX_BYTES + 1),
        );
        key(&mut app, "C-a");
        key(&mut app, "C-c");
        assert!(app.copy.is_none());
        let text = shown(&mut app);
        assert!(
            text.contains("Copy refused: the selection is past the clipboard's 1024 KiB ceiling"),
            "{text}"
        );
        // A repeat of the chord, a held key, asks the clipboard nothing:
        // the clipboard takes a selection at a press only. The frame
        // above put the article back in the pane.
        assert!(matches!(app.pane_text, PaneText::Article { .. }));
        key(&mut app, "C-a");
        app.input(
            Input::Key {
                chord: "C-c",
                repeat: true,
            },
            &cache,
            &cmd_tx,
        );
        assert!(app.copy.is_none(), "a repeat asks nothing");
        key(&mut app, "C-c");
        assert!(app.copy.is_some(), "the press asks");
    }

    #[test]
    fn stale_article_mutation_does_not_override_newer_pending_toggle() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        app.selected_feed_scope = Some(FeedScope::Feed(FEED_URL.to_string()));
        app.reload_articles(&cache);

        app.toggle_current_read(&cache, &cmd_tx);
        app.toggle_current_read(&cache, &cmd_tx);

        app.handle_backend(
            BackendResponse::ArticleMutation {
                hash: ARTICLE_HASH.to_string(),
                id: 1,
                result: Ok(()),
            },
            &cache,
        );
        assert!(!app.articles[0].read);
        assert_eq!(
            app.pending_read_mutations
                .get(ARTICLE_HASH)
                .map(|&(_, read)| read),
            Some(false)
        );

        app.handle_backend(
            BackendResponse::ArticleMutation {
                hash: ARTICLE_HASH.to_string(),
                id: 2,
                result: Ok(()),
            },
            &cache,
        );
        assert!(!app.articles[0].read);
        assert!(!app.pending_read_mutations.contains_key(ARTICLE_HASH));
    }

    #[test]
    fn an_old_matching_reply_cannot_clear_a_newer_toggle_and_a_failure_restores_the_cache() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("news.tdkv")).unwrap();
        seed_cache(&cache, false);
        let mut app = App::new(&test_config(), &cache, true).unwrap();
        app.selected_feed_scope = Some(FeedScope::Feed(FEED_URL.into()));
        app.reload_articles(&cache);
        app.sync_open_article_to_selection(&cache);
        let (tx, _rx) = mpsc::channel();
        for _ in 0..3 {
            app.toggle_current_read(&cache, &tx);
        }
        for (id, read) in [(1, true), (2, false)] {
            cache.mark_read([ARTICLE_HASH], read).unwrap();
            app.handle_backend(
                BackendResponse::ArticleMutation {
                    hash: ARTICLE_HASH.into(),
                    id,
                    result: Ok(()),
                },
                &cache,
            );
            app.reload_articles(&cache);
            assert!(app.articles[0].read && app.open_article.as_ref().unwrap().read);
            assert_eq!(app.feeds[0].unread, 0);
        }
        app.handle_backend(
            BackendResponse::ArticleMutation {
                hash: ARTICLE_HASH.into(),
                id: 3,
                result: Err("No space left on device".into()),
            },
            &cache,
        );
        assert!(!app.articles[0].read && !app.open_article.as_ref().unwrap().read);
        assert_eq!(app.feeds[0].unread, 1);
        assert!(app.pending_read_mutations.is_empty());
        assert!(app.status.contains("No space"));
    }

    /// The search is a text field: the caret moves in it, a press places
    /// it, a paste goes in at it, a selection is copied or cut, Escape
    /// gives the whole list back with the article selected, and Return
    /// keeps what was found.
    #[test]
    fn the_search_is_edited_at_its_caret_and_left_with_escape_or_return() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("news.tdkv")).unwrap();
        seed_two_unread_articles(&cache);
        let mut app = App::new(&test_config(), &cache, true).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut board = Board::default();
        let take = |app: &mut App, board: &mut Board, input: Input<'_>| {
            app.input(input, &cache, &tx);
            app.serve_clipboard(board);
            app.prepare_frame();
        };
        let press = |app: &mut App, board: &mut Board, chords: &[&str]| {
            for chord in chords {
                let repeat = false;
                take(app, board, Input::Key { chord, repeat });
            }
        };
        press(
            &mut app,
            &mut board,
            &["Down", "Down", "Return", "Down", "C-f"],
        );
        assert!(app.search_mode);
        let selected = app.selected_list_article_hash().unwrap();
        press(
            &mut app,
            &mut board,
            &["i", "s", "t", "Home", "f", "End", "Space", "Backspace"],
        );
        assert_eq!((app.search.text(), app.search.caret()), ("fist", 4));
        assert!(app.visible.is_empty());
        press(&mut app, &mut board, &["Left", "Backspace", "r", "s"]);
        assert_eq!((app.search.text(), app.visible.len()), ("first", 1));
        // Its keys are its own: what would quit or open is typed.
        press(&mut app, &mut board, &["C-a", "q", "?"]);
        assert_eq!(app.search.text(), "q?");
        assert!(!app.show_keys && app.view == View::ArticleList);

        press(&mut app, &mut board, &["C-c"]);
        assert_eq!(app.note.as_deref(), Some("Nothing selected to copy"));
        press(&mut app, &mut board, &["C-a", "C-c", "C-x"]);
        assert_eq!(app.search.text(), "");
        assert_eq!(app.visible.len(), 2);
        assert!(board.copies.iter().all(|copy| &**copy == "q?"));
        assert_eq!(board.copies.len(), 2);

        // Held, C-x cuts what its press did and nothing more, and what
        // the press said stays.
        let held = |app: &mut App, board: &mut Board, chord| {
            let repeat = true;
            take(app, board, Input::Key { chord, repeat });
        };
        assert_eq!(app.note.as_deref(), Some("Copied to the clipboard"));
        held(&mut app, &mut board, "C-x");
        assert_eq!(app.note.as_deref(), Some("Copied to the clipboard"));
        press(&mut app, &mut board, &["a", "b", "C-a"]);
        for chord in ["C-x", "C-c", "C-v"] {
            held(&mut app, &mut board, chord);
            assert_eq!(app.search.text(), "ab", "{chord}");
            assert_eq!(app.search.selection(), Some((0, 2)), "{chord}");
        }
        assert_eq!((board.copies.len(), board.pastes), (2, 0));
        // Any other key repeats.
        press(&mut app, &mut board, &["End"]);
        held(&mut app, &mut board, "Backspace");
        held(&mut app, &mut board, "Backspace");
        assert_eq!(app.search.text(), "");

        press(&mut app, &mut board, &["C-v"]);
        assert_eq!(board.pastes, 1);
        app.input(Input::Paste("Second\n"), &cache, &tx);
        assert_eq!((app.search.text(), app.visible.len()), ("Second", 1));
        app.input(Input::Paste("two\nlines"), &cache, &tx);
        assert_eq!(app.search.text(), "Second");
        assert!(app
            .note
            .as_deref()
            .is_some_and(|n| n.contains("line break")));
        // Only the line's own end is left out; the rest is taken as it is.
        for text in ["\nfoo", "\tfoo", "foo\t\n"] {
            app.note = None;
            app.input(Input::Paste(text), &cache, &tx);
            assert_eq!(app.search.text(), "Second", "{text:?}");
            assert!(app.note.is_some(), "{text:?}");
        }
        app.input(Input::Paste(" art \r\n"), &cache, &tx);
        assert_eq!(app.search.text(), "Second art ");
        press(
            &mut app,
            &mut board,
            &[
                "Backspace",
                "Backspace",
                "Backspace",
                "Backspace",
                "Backspace",
            ],
        );
        assert_eq!(app.search.text(), "Second");
        board.refuse = true;
        press(&mut app, &mut board, &["C-v"]);
        assert!(app
            .note
            .as_deref()
            .is_some_and(|n| n.starts_with("Paste refused: ")));

        // A press puts the caret under the pointer, and a drag selects.
        let field = app.layout().search.unwrap().rect();
        let y = field.y + i64::from(field.height) / 2;
        for (phase, x) in [
            (PointerPhase::Press, field.x + 1),
            (PointerPhase::Move, field.x + i64::from(field.width) - 1),
            (PointerPhase::Release, 0),
        ] {
            let input = Input::Pointer {
                phase,
                x,
                y,
                extend: false,
                follow: false,
            };
            app.input(input, &cache, &tx);
        }
        assert_eq!(app.search.selection(), Some((0, 6)));
        assert!(!app.search_drag);

        press(&mut app, &mut board, &["Escape"]);
        assert!(!app.search_mode);
        assert_eq!((app.search.text(), app.visible.len()), ("", 2));
        assert!(app.selected_list_article_hash().is_some());
        press(&mut app, &mut board, &["Home", "Down"]);
        assert_eq!(app.selected_list_article_hash(), Some(selected));
        press(&mut app, &mut board, &["/", "f", "i", "r", "Return"]);
        assert!(!app.search_mode);
        assert_eq!((app.search.text(), app.visible.len()), ("fir", 1));
        // Out of the search a paste has nowhere to go.
        app.input(Input::Paste("more"), &cache, &tx);
        assert_eq!(app.search.text(), "fir");
    }

    /// The list holds no texts: a search reads them from the store, and
    /// opening an article takes it from there whole, or says so when a
    /// refresh dropped it since it was listed.
    #[test]
    fn the_list_leaves_the_texts_in_the_store() {
        let dir = tempdir().unwrap();
        let cache = Cache::open_at(dir.join("news.tdkv")).unwrap();
        seed_two_unread_articles(&cache);
        let mut app = App::new(&test_config(), &cache, true).unwrap();
        let (tx, _rx) = mpsc::channel();
        let press = |app: &mut App, chord: &str| {
            let input = Input::Key {
                chord,
                repeat: false,
            };
            app.input(input, &cache, &tx);
        };
        let shown = |app: &mut App| {
            app.prepare_frame();
            td_ui::driven::text(&Frame { app }).unwrap().2
        };
        for chord in ["Down", "Down", "Return"] {
            press(&mut app, chord);
        }
        assert_eq!((app.view, app.visible.len()), (View::ArticleList, 2));
        // Only one of the two has this in its text, and neither title.
        let first = cache.get_article(ARTICLE_HASH).unwrap();
        cache.put_articles(&[Article {
            content: "<p>A Heron</p>".into(),
            ..first
        }]);
        for chord in ["/", "h", "e", "r", "o", "n"] {
            press(&mut app, chord);
        }
        assert_eq!(app.visible.len(), 1);
        for chord in ["Return", "Return"] {
            press(&mut app, chord);
        }
        assert!(shown(&mut app).contains("A Heron"));
        assert_eq!(
            app.open_article.as_ref().map(|a| a.hash.as_str()),
            Some(ARTICLE_HASH)
        );
        // Dropped between its listing and its opening.
        press(&mut app, "q");
        cache.forget_article(ARTICLE_HASH);
        press(&mut app, "Return");
        assert_eq!(app.view, View::Article);
        let text = shown(&mut app);
        assert!(text.contains(NOT_KEPT), "{text}");
        assert!(text.contains("https://example.com/1"), "{text}");
        press(&mut app, "b");
        assert_eq!(app.status, "No URLs in article");
    }

    #[test]
    fn article_view_keeps_open_article_when_unread_reload_drops_it() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_two_unread_articles(&cache);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut app = App::new(&config, &cache, true).expect("app");
        app.selected_feed_scope = Some(FeedScope::Unread);
        app.reload_articles(&cache);
        assert!(app.select_visible_article_by_hash(ARTICLE_HASH));

        app.sync_open_article_to_selection(&cache);
        app.view = View::Article;
        app.mark_current_article_read(&cmd_tx);
        app.reload_articles(&cache);

        assert_eq!(
            app.current_article().map(|article| article.hash.as_str()),
            Some(ARTICLE_HASH)
        );
        assert_eq!(
            app.selected_list_article()
                .map(|article| article.hash.as_str()),
            Some("a2")
        );
    }

    pub(super) fn test_config() -> Config {
        Config {
            ui: UiConfig::default(),
            feeds: vec![FeedConfig {
                name: FEED_NAME.to_string(),
                url: FEED_URL.to_string(),
            }],
        }
    }

    pub(super) fn seed_cache(cache: &Cache, read: bool) {
        cache.put_articles(&[Article {
            hash: ARTICLE_HASH.to_string(),
            title: "First".to_string(),
            link: "https://example.com/1".to_string(),
            description: "desc".to_string(),
            content: "content".to_string(),
            published: Some("2026-04-29 10:00:00".to_string()),
            feed_name: FEED_NAME.to_string(),
            read,
        }]);
        cache.put_feed_index(FEED_URL, &[ARTICLE_HASH.to_string()]);
        cache.put_feed_meta(&FeedMeta {
            url: FEED_URL.to_string(),
            title: FEED_NAME.to_string(),
            last_fetched: "2026-04-29 11:00:00".to_string(),
        });
    }

    fn seed_two_unread_articles(cache: &Cache) {
        let second_hash = "a2".to_string();
        cache.put_articles(&[
            Article {
                hash: ARTICLE_HASH.to_string(),
                title: "First".to_string(),
                link: "https://example.com/1".to_string(),
                description: "desc".to_string(),
                content: "content".to_string(),
                published: Some("2026-04-29 10:00:00".to_string()),
                feed_name: FEED_NAME.to_string(),
                read: false,
            },
            Article {
                hash: second_hash.clone(),
                title: "Second".to_string(),
                link: "https://example.com/2".to_string(),
                description: "desc".to_string(),
                content: "content".to_string(),
                published: Some("2026-04-29 09:00:00".to_string()),
                feed_name: FEED_NAME.to_string(),
                read: false,
            },
        ]);
        cache.put_feed_index(FEED_URL, &[ARTICLE_HASH.to_string(), second_hash]);
        cache.put_feed_meta(&FeedMeta {
            url: FEED_URL.to_string(),
            title: FEED_NAME.to_string(),
            last_fetched: "2026-04-29 11:00:00".to_string(),
        });
    }
}
