//! The window (DESIGN.md, "The window"): td-ui's widget window over the
//! view, asking the render thread for the tiles it shows one at a time,
//! keeping those painted in a cache of `MAX_CACHED`, and drawing each
//! page's tiles as pictures over the page's paper.

use core::fmt::Write;

use td_alloc::{Budget, BudgetString, BudgetVec};
use td_pdf_paint::view::{Key, Layout, Placed, View};
use td_ui::picture::Fitted;
use td_ui::raster::{Composition, Draw, Primitive, Raster, Rect, Surface, CHROME};
use td_ui::window::{Clipboard, Flow, Handler, Input};

use crate::intake::Handed;
use crate::render::{Done, Refused, Renderer};
use crate::security::Password;
use crate::text::{PageText, Search, Span, MAX_HITS, MAX_QUERY};
use std::sync::mpsc::{Receiver, TryRecvError};

/// Pages kept ready for selection beside the selection and scan page.
const VISIBLE: usize = 8;
const BAR: usize = 28;
const READING: &str = "Reading page text...";
const NO_TEXT: &str = "No text available on this page";
const UNDRAWN: &str = "Part of a page cannot be drawn";
/// Why a handed document did not open, as the bar says it: fixed text, so
/// nothing of the document's is shown as the window's own words. Each says
/// it is of the document not opened, since another may be shown.
const ENCRYPTED: &str = "Not opened: unsupported PDF encryption";
const NOT_PDF: &str = "Not opened: the file is not a PDF";
const DAMAGED: &str = "Not opened: the PDF is damaged";
const TOO_MUCH: &str = "Not opened: the PDF is too large or complex";
const UNREADABLE: &str = "Not opened: the file could not be read, or is over 256 MiB";
const NO_MEMORY: &str = "Not opened: not enough memory";
const NO_WORKER: &str = "Not opened: td-pdf-view could not start its work";

/// Tiles kept painted at most: a 512-pixel tile is a mebibyte.
pub const MAX_CACHED: usize = 64;
/// The bytes those tiles are charged to.
pub const CACHE_BYTES: usize = (MAX_CACHED + 1) << 20;
/// How far a line's scroll moves, in pixels at scale one.
const LINE: f64 = 48.0;
/// A page's paper until its tiles are painted.
const PAPER: u32 = 0xffffff;
/// The title's room past the name: `" — page N of M"` at td-pdf's
/// `MAX_PAGES` is 28 bytes.
const TITLE_ROOM: usize = 48;
/// The keys the window binds, as its key list (F1) shows them.
const KEYS: &[(&str, &str)] = &[
    ("Up/Down/j/k/wheel", "scroll a line"),
    ("Left/Right/h/l", "scroll a line across"),
    ("PageDown/Space", "scroll down a window less a line"),
    ("PageUp/Backspace", "scroll up a window less a line"),
    ("Home/g/End/G", "go to the top or the end"),
    ("n/C-PageDown", "go to the next page"),
    ("p/C-PageUp", "go to the previous page"),
    ("+/=/C-+/C-=", "zoom in"),
    ("-/C--", "zoom out"),
    ("0/w/C-0", "fit the width"),
    ("C-f", "find text"),
    ("Return/F3/C-g", "next match"),
    ("S-Return/S-F3/C-S-g", "previous match"),
    ("C-u/C-v", "clear or paste in find"),
    ("drag", "select text or pan from blank paper"),
    ("C-a", "select the current page"),
    ("C-c", "copy selected text"),
    ("Escape", "close find or clear marks"),
    ("q/Escape/C-q/C-w", "quit"),
];

/// One tile kept: painted, or refused and not asked for again.
struct Cached {
    key: Key,
    picture: Option<Fitted>,
    _charge: Option<td_alloc::Charge>,
    used: u64,
}

/// What the window starts showing: a document the render thread opened,
/// or none, waiting for the portal to hand it one.
pub enum Shown {
    Document(Renderer, Layout),
    Waiting,
}

/// The documents the portal hands the window, and how `main.rs` reads
/// one, so only it names the filesystem.
pub struct Intake {
    pub documents: Option<Receiver<Handed>>,
    pub read: fn(&Handed, &Budget) -> Result<BudgetVec<u8>, String>,
}

pub struct Viewer {
    name: BudgetString,
    title: BudgetString,
    layout: Layout,
    view: View,
    surface: Surface,
    /// The render thread over the document shown; none while waiting.
    renderer: Option<Renderer>,
    locked: Option<Opened>,
    password: Password,
    checking: bool,
    retry: bool,
    intake: Intake,
    /// Whether the window quit for an intake gone with nothing shown,
    /// which the program ends with a failure for.
    abandoned: bool,
    opening_failure: Option<Refused>,
    /// The worker opening a handed document, while one is.
    opening: Option<Receiver<Answer>>,
    cache: BudgetVec<Cached>,
    asked: Option<Key>,
    clock: u64,
    redraw: bool,
    drag: Option<(i64, i64)>,
    text: BudgetVec<(usize, Option<PageText>)>,
    reading: Option<usize>,
    query: BudgetString,
    finding: bool,
    search: Option<Search>,
    anchor: Option<Span>,
    selection: Option<Span>,
    select_page: Option<usize>,
    reveal_pending: bool,
    message: &'static str,
    active: Fitted,
    other: Fitted,
    quit: bool,
    /// The window's budget, which its key list and what it says of a
    /// failed paint are written under.
    admission: Budget,
}

impl Viewer {
    pub fn new(
        name: BudgetString,
        shown: Shown,
        intake: Intake,
        surface: Surface,
        budget: &Budget,
    ) -> Result<Self, td_alloc::BudgetError> {
        let (renderer, layout) = match shown {
            Shown::Document(renderer, layout) => (Some(renderer), layout),
            Shown::Waiting => (None, Layout::new(budget)?),
        };
        let view = View::new(
            &layout,
            surface.width,
            surface.height,
            surface.scale.value() as f64,
        );
        let tint = |pixel: [u8; 4]| -> Result<Fitted, td_alloc::BudgetError> {
            let mut image =
                Fitted::transparent(budget, 1, 1).ok_or(td_alloc::BudgetError::Limit)?;
            image.bgra.copy_from_slice(&pixel);
            Ok(image)
        };
        let mut viewer = Self {
            active: tint([98, 59, 13, 106])?,
            other: tint([3, 75, 101, 110])?,
            text: td_alloc::BudgetVec::with_capacity(budget, VISIBLE + 2)?,
            reading: None,
            query: td_alloc::BudgetString::with_capacity(budget, 4 * MAX_QUERY)?,
            finding: false,
            search: None,
            anchor: None,
            selection: None,
            select_page: None,
            reveal_pending: false,
            message: "",
            title: td_alloc::BudgetString::with_capacity(budget, name.len() + TITLE_ROOM)?,
            name,
            layout,
            view,
            surface,
            renderer,
            locked: None,
            password: Password::new(),
            checking: false,
            retry: false,
            intake,
            opening: None,
            abandoned: false,
            opening_failure: None,
            cache: td_alloc::BudgetVec::with_capacity(budget, MAX_CACHED)?,
            asked: None,
            clock: 0,
            redraw: true,
            drag: None,
            quit: false,
            admission: budget.try_clone()?,
        };
        if viewer.renderer.as_ref().is_some_and(Renderer::locked) {
            if let Some(renderer) = viewer.renderer.take() {
                viewer.locked = Some(Opened {
                    renderer,
                    layout: Layout::new(budget)?,
                    name: BudgetString::copy(budget, &viewer.name)?,
                    title: td_alloc::BudgetString::with_capacity(
                        budget,
                        viewer.name.len() + TITLE_ROOM,
                    )?,
                });
            }
        }
        viewer.retitle();
        Ok(viewer)
    }

    /// Shows a document a worker opened in place of the one shown: the old
    /// one's render thread let go and its tiles with it.
    fn show(&mut self, opened: Opened) {
        let Opened {
            renderer,
            layout,
            name,
            title,
        } = opened;
        self.cache.clear();
        self.text.clear();
        self.query.clear();
        self.search = None;
        self.reading = None;
        self.select_page = None;
        self.anchor = None;
        self.selection = None;
        self.message = "";
        self.finding = false;
        self.asked = None;
        self.drag = None;
        self.renderer = Some(renderer);
        self.layout = layout;
        let surface = self.surface;
        self.view = View::new(
            &self.layout,
            surface.width,
            surface.height,
            surface.scale.value() as f64,
        );
        self.name = name;
        self.title = title;
        self.moved();
    }

    /// One turn of the intake: a document a worker has opened is shown,
    /// one that did not open is let go and the bar says why, and with no
    /// worker busy one document the portal handed is given to a new one,
    /// so neither reading nor opening it holds the window. An intake gone
    /// with nothing shown or opening leaves the window nothing to wait
    /// for: it quits.
    fn take_handed(&mut self) {
        if self.locked.is_some() {
            self.poll_password();
            return;
        }
        if let Some(opening) = self.opening.as_ref() {
            match opening.try_recv() {
                Ok(Ok(opened)) => {
                    self.opening = None;
                    if opened.renderer.locked() {
                        self.locked = Some(opened);
                        self.redraw = true;
                        self.retitle();
                        return;
                    }
                    self.show(opened);
                }
                Ok(Err(why)) => self.not_opened(why),
                Err(TryRecvError::Empty) => return,
                // The worker ended without a word: it was a fault in it.
                Err(TryRecvError::Disconnected) => self.not_opened(DAMAGED),
            }
        }
        let Some(documents) = self.intake.documents.as_ref() else {
            if self.renderer.is_none() && self.opening.is_none() {
                eprintln!("td-pdf-view: the document intake has gone with nothing shown");
                self.abandoned = true;
                self.quit = true;
            }
            return;
        };
        match documents.try_recv() {
            Ok(handed) => match open(handed, self.intake.read, &self.admission) {
                Ok(opening) => self.opening = Some(opening),
                Err(why) => self.not_opened(why),
            },
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.intake.documents = None,
        }
    }

    fn poll_password(&mut self) {
        let Some(result) = self.locked.as_mut().and_then(|o| o.renderer.unlock()) else {
            return;
        };
        self.checking = false;
        self.redraw = true;
        match result {
            Ok(layout) => {
                self.retry = false;
                if let Some(mut opened) = self.locked.take() {
                    opened.layout = layout;
                    self.show(opened);
                }
            }
            Err(Refused::Pdf(td_pdf::Error::Password)) => self.retry = true,
            Err(why) => {
                let message = why.bar();
                if self.renderer.is_none() && self.intake.documents.is_none() {
                    self.opening_failure = Some(why);
                } else if let Some(locked) = &self.locked {
                    eprintln!("td-pdf-view: {}: {why}", locked.name);
                }
                self.dismiss(message);
            }
        }
    }

    fn dismiss(&mut self, why: &'static str) {
        self.locked = None;
        self.password = Password::new();
        self.retry = false;
        self.checking = false;
        self.redraw = true;
        self.message = why;
        self.retitle();
        if self.renderer.is_none() && self.intake.documents.is_none() {
            self.quit = true;
        }
    }

    fn password_key(&mut self, chord: &str) {
        self.redraw = true;
        match chord {
            "Escape" => self.dismiss("Opening cancelled"),
            _ if self.checking => {}
            "Return" => {
                if let Some(opened) = &self.locked {
                    self.checking = true;
                    opened
                        .renderer
                        .submit(std::mem::replace(&mut self.password, Password::new()));
                }
            }
            "Backspace" => self.password.erase(),
            "C-u" => self.password = Password::new(),
            "Space" => self.password.type_text(" "),
            _ if chord.chars().count() == 1 => self.password.type_text(chord),
            _ => {}
        }
    }

    /// Says why the handed document did not open; one shown stays.
    fn not_opened(&mut self, why: &'static str) {
        self.opening = None;
        self.message = why;
        self.redraw = true;
    }

    /// A failed unlock that closed the only document's window.
    pub fn opening_failure(&self) -> Option<&Refused> {
        self.opening_failure.as_ref()
    }

    /// Whether the window quit because its intake went with nothing shown.
    pub fn abandoned(&self) -> bool {
        self.abandoned
    }

    /// `name — page N of M`, `no pages`, or with no document `no document`,
    /// within the capacity the title was given.
    fn retitle(&mut self) {
        if let Some(locked) = &mut self.locked {
            locked.title.clear();
            let _ = locked.title.push_str_within_capacity(&locked.name);
            let _ = locked.title.push_str_within_capacity(" — password");
            return;
        }
        let pages = self.layout.pages();
        let current = self.view.current(&self.layout) + 1;
        self.title.clear();
        let _ = self.title.push_str_within_capacity(self.name.as_str());
        let mut digits = [0u8; TITLE_ROOM];
        let mut text = Text {
            bytes: &mut digits,
            len: 0,
        };
        let _ = match (pages, self.renderer.is_some()) {
            (_, false) => write!(text, " \u{2014} no document"),
            (0, true) => write!(text, " \u{2014} no pages"),
            _ => write!(text, " \u{2014} page {current} of {pages}"),
        };
        let len = text.len;
        if let Some(said) = digits.get(..len).and_then(|b| core::str::from_utf8(b).ok()) {
            let _ = self.title.push_str_within_capacity(said);
        }
    }

    fn moved(&mut self) {
        self.reveal_pending = false;
        self.redraw = true;
        self.retitle();
        self.schedule();
    }

    fn scroll(&mut self, dx: f64, dy: f64) {
        self.view.scroll(&self.layout, dx, dy);
        self.moved();
    }

    fn line(&self) -> f64 {
        LINE * self.view.scale
    }

    fn page_step(&self) -> f64 {
        (self.view.height as f64 - self.line()).max(self.line())
    }

    fn page_text(&self, page: usize) -> Option<&PageText> {
        self.text.iter().find(|(i, _)| *i == page)?.1.as_ref()
    }

    fn pending(&self) -> Option<usize> {
        let search = self.search.as_ref()?;
        search.pending(self.layout.pages()).then_some(search.next)
    }

    fn visible_text(&self) -> std::ops::Range<usize> {
        let mut first = self.layout.pages();
        let mut end = first;
        self.view.pages(&self.layout, &mut |page, _, _, _, _| {
            first = first.min(page);
            end = page + 1;
        });
        first..end.min(first + VISIBLE)
    }

    fn selected_page(&self) -> Option<usize> {
        self.select_page.or_else(|| self.selection.map(|s| s.page))
    }

    fn needed_text(&self) -> impl Fn(usize) -> bool {
        let visible = self.visible_text();
        let selected = self.selected_page();
        let pending = self.pending();
        move |page| visible.contains(&page) || selected == Some(page) || pending == Some(page)
    }

    // One page per turn. Paint always takes priority. Keep visible text
    // and the selection while a search streams through the other pages.
    fn schedule_text(&mut self) {
        if self.reading.is_some() || self.asked.is_some() {
            return;
        }
        let Some(renderer) = &self.renderer else {
            return;
        };
        let missing = |page: usize| !self.text.iter().any(|(i, _)| *i == page);
        let wanted = self
            .selected_page()
            .filter(|&p| missing(p))
            .or_else(|| self.visible_text().find(|&p| missing(p)));
        if let Some(page) = wanted.or_else(|| self.pending().filter(|&p| missing(p))) {
            self.reading = Some(page);
            renderer.ask_text(page);
        }
    }

    fn keep_text(&mut self, result: Result<PageText, td_pdf::Error>) {
        let Some(page) = self.reading.take() else {
            return;
        };
        if matches!(result, Err(td_pdf::Error::Cancelled)) {
            return;
        }
        if let Err(error) = &result {
            eprintln!("td-pdf-view: page {} text unavailable: {error}", page + 1);
        }
        if self.text.len() >= VISIBLE + 2 {
            let needed = self.needed_text();
            if let Some(i) = self.text.iter().position(|(i, _)| !needed(*i)) {
                self.text.remove(i);
            }
        }
        if self.message == READING && self.selected_page() == Some(page) {
            self.message = if result.is_ok() { "" } else { NO_TEXT };
            self.redraw = true;
        }
        let _ = self.text.push_within_capacity((page, result.ok()));
        if self.select_page == Some(page) {
            self.select_all(page);
        } else if self.reveal_pending && self.selection.is_some_and(|s| s.page == page) {
            self.reveal();
        }
        self.redraw |= self.shown(page);
    }

    fn scan(&mut self) {
        let Some(page) = self.pending() else {
            return;
        };
        let Some((_, text)) = self.text.iter().find(|(i, _)| *i == page) else {
            return;
        };
        let Some(search) = &mut self.search else {
            return;
        };
        let first = search.hits.is_empty();
        search.scan(text.as_ref());
        self.redraw = true;
        if first
            && self.reveal_pending
            && self.finding
            && !search.hits.is_empty()
            && self.select_page.is_none()
            && self.drag.is_none()
            && self.anchor.is_none()
            && self.selection.is_none()
        {
            self.step_match(false);
        }
    }

    fn reveal(&mut self) {
        let Some(span) = self.selection else {
            return;
        };
        let Some((x, y, w, _)) = self.view.page(&self.layout, span.page) else {
            return;
        };
        let Some((left, top)) = self.page_text(span.page).and_then(|p| p.origin(span)) else {
            self.view.go_to(&self.layout, span.page);
            self.moved();
            self.reveal_pending = !self.text.iter().any(|(i, _)| *i == span.page);
            return;
        };
        let view = &mut self.view;
        let px = x + left * view.zoom;
        let py = y + top * view.zoom;
        if px < view.x || px > view.x + view.width as f64 * 0.8 {
            view.x = px - (w.min(view.width) as f64 * 0.1);
        }
        if py < view.y || py > view.y + view.height as f64 - 48.0 * view.scale {
            view.y = py - view.height as f64 * 0.35;
        }
        view.clamp(&self.layout);
        self.moved();
    }

    fn step_match(&mut self, backwards: bool) {
        if let Some(span) = self.search.as_mut().and_then(|s| s.step(backwards)) {
            self.select_page = None;
            self.selection = Some(span);
            self.anchor = None;
            self.reveal();
        }
    }

    fn edit(&mut self, add: &str, erase: bool) {
        self.message = "";
        self.reveal_pending = true;
        if erase {
            self.query.truncate(self.query.len().saturating_sub(1));
        } else {
            for c in add.chars().take(MAX_QUERY - self.query.chars().count()) {
                let c = if c.is_whitespace() { ' ' } else { c };
                let _ = self
                    .query
                    .push_str_within_capacity(c.encode_utf8(&mut [0; 4]));
            }
        }
        self.select_page = None;
        self.search = None;
        if !self.query.trim().is_empty() && self.renderer.is_some() {
            match Search::new(&self.query, &self.admission) {
                Ok(search) => self.search = Some(search),
                Err(_) => self.message = "Not enough memory to search",
            }
        }
        self.selection = None;
        self.anchor = None;
        self.redraw = true;
        self.schedule();
    }

    fn copy(&mut self, clipboard: &mut dyn Clipboard) {
        if self.renderer.as_ref().is_some_and(|r| !r.copy_allowed()) {
            self.message = "Copying disabled by this document";
            return;
        }
        use td_ui::clipboard::{OwnedText, TextError};
        let value = self
            .selection
            .and_then(|s| self.page_text(s.page)?.value.get(s.start..s.end));
        self.message = match value {
            None => match self.selected_page() {
                None => "No text selected",
                Some(page) if self.text.iter().any(|(i, _)| *i == page) => NO_TEXT,
                Some(_) => READING,
            },
            Some("") => "No text selected",
            Some(text) => match OwnedText::copy(&self.admission, text) {
                Err(TextError::TooLong) => "Selection exceeds 1 MiB",
                Err(_) => "Not enough memory to copy",
                Ok(copy) => match clipboard.copy_owned(copy) {
                    Ok(()) => "Copied",
                    Err(_) => "Clipboard unavailable",
                },
            },
        };
        self.redraw = true;
    }

    fn select_all(&mut self, page: usize) {
        self.anchor = None;
        self.reveal_pending = false;
        self.selection = None;
        self.redraw = true;
        if page < self.layout.pages() && !self.text.iter().any(|(i, _)| *i == page) {
            self.select_page = Some(page);
            self.message = READING;
            self.schedule();
            return;
        }
        self.select_page = None;
        self.selection = self
            .page_text(page)
            .filter(|p| !p.value.is_empty())
            .map(|p| Span {
                page,
                start: 0,
                end: p.value.len(),
            });
        self.message = if self.selection.is_some() {
            ""
        } else {
            NO_TEXT
        };
    }

    fn viewport_height(&self) -> usize {
        let height = self.surface.height;
        if self.finding {
            height
                .saturating_sub(BAR * self.surface.scale.value())
                .max(1)
        } else {
            height
        }
    }

    fn find_bar(&mut self, open: bool) {
        if self.finding == open {
            return;
        }
        self.finding = open;
        self.view.height = self.viewport_height();
        self.view.clamp(&self.layout);
        self.moved();
    }

    fn command(&mut self, chord: &str, clipboard: &mut dyn Clipboard) {
        self.message = "";
        self.redraw = true;
        match chord {
            "C-c" => self.copy(clipboard),
            "C-f" => {
                self.find_bar(true);
                self.query.clear();
                self.edit("", false);
            }
            "Escape" if self.finding => self.find_bar(false),
            "Escape"
                if self.selection.is_some()
                    || self.search.is_some()
                    || self.select_page.is_some() =>
            {
                self.select_page = None;
                self.selection = None;
                self.anchor = None;
                self.search = None;
                self.query.clear();
                self.reveal_pending = false;
                self.schedule();
            }
            "F3" | "S-F3" | "C-g" | "C-S-g" => {
                if self.search.is_none() {
                    self.find_bar(true);
                }
                self.step_match(matches!(chord, "S-F3" | "C-S-g"));
            }
            "Return" | "S-Return" if self.finding => self.step_match(chord == "S-Return"),
            "C-v" if self.finding => {
                if clipboard.paste().is_err() {
                    self.message = "Cannot paste";
                }
            }
            "Backspace" if self.finding => self.edit("", true),
            "C-u" if self.finding => {
                self.query.clear();
                self.edit("", false);
            }
            "C-a" => self.select_all(self.view.current(&self.layout)),
            _ if self.finding && chord.chars().count() == 1 => self.edit(chord, false),
            _ => self.key(chord),
        }
    }

    fn point(&self, x: i64, y: i64, anchor: Option<Span>) -> Option<Span> {
        let mut hit = None;
        self.view.pages(&self.layout, &mut |page, px, py, w, h| {
            let dx = x.saturating_sub(px) as f64;
            let dy = y.saturating_sub(py) as f64;
            if let Some(from) = anchor {
                if page != from.page {
                    return;
                }
            } else if dx < 0.0 || dy < 0.0 || dx >= w as f64 || dy >= h as f64 {
                return;
            }
            if let Some(text) = self.page_text(page) {
                hit = text.at(
                    page,
                    dx / self.view.zoom,
                    dy / self.view.zoom,
                    anchor.is_some(),
                );
            }
        });
        hit
    }

    fn key(&mut self, chord: &str) {
        let (line, page) = (self.line(), self.page_step());
        match chord {
            "Down" | "j" => self.scroll(0.0, line),
            "Up" | "k" => self.scroll(0.0, -line),
            "Right" | "l" => self.scroll(line, 0.0),
            "Left" | "h" => self.scroll(-line, 0.0),
            "PageDown" | " " => self.scroll(0.0, page),
            "PageUp" | "Backspace" => self.scroll(0.0, -page),
            "Home" | "g" => self.scroll(0.0, -self.view.y),
            "End" | "G" => {
                let (_, height) = self.view.extent(&self.layout);
                self.scroll(0.0, height)
            }
            "n" | "C-PageDown" => self.turn(1),
            "p" | "C-PageUp" => self.turn(-1),
            "+" | "=" | "C-+" | "C-=" => {
                self.view.step(&self.layout, true);
                self.moved();
            }
            "-" | "C--" => {
                self.view.step(&self.layout, false);
                self.moved();
            }
            "0" | "w" | "C-0" => {
                self.view.fit_width(&self.layout);
                self.moved();
            }
            "q" | "C-q" | "C-w" | "Escape" => self.quit = true,
            _ => {}
        }
    }

    /// To the top of the page `by` from the current one.
    fn turn(&mut self, by: isize) {
        // From the page at the top, where `go_to` puts the page it turns
        // to, so a turn back undoes a turn on, whatever the pages' size.
        let current = self.view.top(&self.layout);
        let last = self.layout.pages().saturating_sub(1);
        let page = current.saturating_add_signed(by).min(last);
        self.view.go_to(&self.layout, page);
        self.moved();
    }

    fn cached(&self, key: &Key) -> Option<usize> {
        self.cache.iter().position(|cached| cached.key == *key)
    }

    /// Takes a painted tile into the room `schedule` made for it.
    fn keep(&mut self, done: Done) {
        if self.asked == Some(done.key) {
            self.asked = None;
        }
        let (picture, charge) = match done.result {
            Ok(painted) => (Some(painted.picture), Some(painted.charge)),
            // A tile stopped because the view moved on is asked again
            // when it is shown.
            Err(td_pdf_paint::Error::Pdf(td_pdf::Error::Cancelled)) => return,
            Err(error) => {
                eprintln!(
                    "td-pdf-view: page {} could not be drawn: {error}",
                    done.key.page + 1
                );
                // Whatever else the bar says is newer to the person.
                if self.message.is_empty() {
                    self.message = UNDRAWN;
                    // Though the cache may have no room for the tile.
                    self.redraw = true;
                }
                (None, None)
            }
        };
        let entry = Cached {
            key: done.key,
            picture,
            _charge: charge,
            used: self.clock,
        };
        if self.cache.len() >= MAX_CACHED && !self.evict() {
            return;
        }
        if let Err(entry) = self.cache.push_within_capacity(entry) {
            drop(entry);
        }
        self.redraw = true;
    }

    /// Lets the tile shown least recently go, if one is not shown now;
    /// whether one went.
    fn evict(&mut self) -> bool {
        let clock = self.clock;
        let oldest = (0..self.cache.len())
            .filter(|&i| self.cache.get(i).is_some_and(|c| c.used != clock))
            .min_by_key(|&i| self.cache.get(i).map(|c| c.used));
        match oldest {
            Some(index) => self.cache.remove(index).is_some(),
            None => false,
        }
    }

    /// Marks the tiles shown as used, asks for the first shown that is
    /// not painted, and cancels a tile asked that is no longer shown.
    /// A tile is asked only once there is room for it among tiles not
    /// shown now, so the cache never lets go of a tile in view to make
    /// room for another, and the tiles of a viewport showing more than
    /// it holds are painted as far as it holds and no further.
    fn schedule(&mut self) {
        self.clock += 1;
        let mut wanted: Option<Placed> = None;
        let mut asked_shown = false;
        let (view, layout) = (self.view, &self.layout);
        let (cache, clock, asked) = (&mut self.cache, self.clock, self.asked);
        view.tiles(layout, &mut |placed| {
            if asked == Some(placed.key) {
                asked_shown = true;
            }
            match cache.iter_mut().find(|cached| cached.key == placed.key) {
                Some(cached) => cached.used = clock,
                None => {
                    if wanted.is_none() && asked != Some(placed.key) {
                        wanted = Some(placed);
                    }
                }
            }
        });
        if self.cache.len() >= MAX_CACHED && self.cache.iter().all(|c| c.used == clock) {
            wanted = None;
        }
        if let Some(page) = self.reading {
            let needed = self.needed_text();
            if wanted.is_some() || !needed(page) {
                if let Some(renderer) = &self.renderer {
                    renderer.cancel();
                }
            }
            return;
        }
        match (self.asked, wanted) {
            (Some(_), _) if !asked_shown => {
                if let Some(renderer) = &self.renderer {
                    renderer.cancel();
                }
            }
            (None, Some(placed)) => {
                if self.renderer.is_none() || (self.cache.len() >= MAX_CACHED && !self.evict()) {
                    return;
                }
                self.asked = Some(placed.key);
                if let Some(renderer) = &self.renderer {
                    renderer.ask(placed.key, placed.tile);
                }
            }
            _ => {}
        }
        self.schedule_text();
    }

    fn shown(&self, page: usize) -> bool {
        let mut shown = false;
        self.view
            .pages(&self.layout, &mut |i, _, _, _, _| shown |= i == page);
        shown
    }
}

/// A document a worker opened for the window: its render thread, layout,
/// name and title room.
struct Opened {
    renderer: Renderer,
    layout: Layout,
    name: BudgetString,
    title: BudgetString,
}

/// What a handed document's worker sends: the document opened, or what the
/// bar says of it.
type Answer = Result<Opened, &'static str>;

/// Reads and opens a document the portal handed the window on a worker of
/// its own, which sends its `Answer`, the reason in full said on stderr;
/// what the bar says when no worker could be had.
fn open(
    handed: Handed,
    read: fn(&Handed, &Budget) -> Result<BudgetVec<u8>, String>,
    admission: &Budget,
) -> Result<Receiver<Answer>, &'static str> {
    let Ok(admission) = admission.try_clone() else {
        eprintln!("td-pdf-view: {}: no room to open it", handed.name);
        return Err(NO_MEMORY);
    };
    let (sender, opening) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new().spawn(move || {
        let said = |why: &dyn core::fmt::Display, bar: &'static str| {
            eprintln!("td-pdf-view: {}: {why}", handed.name);
            bar
        };
        let _ = sender.send(opened(&handed, read, &admission, &said));
    });
    match spawned {
        Ok(_) => Ok(opening),
        Err(why) => {
            eprintln!("td-pdf-view: no worker to open a document: {why}");
            Err(NO_WORKER)
        }
    }
}

impl Refused {
    /// What the bar says of a handed document refused so.
    fn bar(&self) -> &'static str {
        use td_pdf::Error as Pdf;
        match self {
            Self::Pdf(Pdf::Encrypted | Pdf::Password) => ENCRYPTED,
            Self::Pdf(Pdf::NotPdf) => NOT_PDF,
            Self::Pdf(Pdf::Work | Pdf::Bound(_)) => TOO_MUCH,
            Self::Pdf(Pdf::Resources) | Self::Resources => NO_MEMORY,
            Self::Pdf(Pdf::Structure | Pdf::Syntax | Pdf::Filter(_)) => DAMAGED,
            Self::Pdf(Pdf::Cancelled) | Self::Thread => NO_WORKER,
        }
    }
}

/// What a handed document's worker does: everything that can fail, under
/// budgets of the document's own and the window's, each failure `said`
/// with its reason and the bar's words for it, which it answers.
fn opened(
    handed: &Handed,
    read: fn(&Handed, &Budget) -> Result<BudgetVec<u8>, String>,
    admission: &Budget,
    said: &dyn Fn(&dyn core::fmt::Display, &'static str) -> &'static str,
) -> Answer {
    let document = Budget::new(crate::render::HANDED_BYTES).map_err(|e| said(&e, NO_MEMORY))?;
    let bytes = read(handed, &document).map_err(|e| said(&e, UNREADABLE))?;
    let cache = Budget::new(CACHE_BYTES).map_err(|e| said(&e, NO_MEMORY))?;
    let (renderer, layout) =
        crate::render::start(bytes, document, admission, cache).map_err(|e| said(&e, e.bar()))?;
    let name = BudgetString::copy(admission, &handed.name).map_err(|e| said(&e, NO_MEMORY))?;
    let room = name.len().saturating_add(TITLE_ROOM);
    let title =
        td_alloc::BudgetString::with_capacity(admission, room).map_err(|e| said(&e, NO_MEMORY))?;
    Ok(Opened {
        renderer,
        layout,
        name,
        title,
    })
}

/// The key list's sections under `admission`: room for the one section
/// is taken before its rows are made, so a list that cannot be held
/// makes nothing and shows the window's own keys alone.
fn key_sections(admission: &impl td_alloc::Reservations) -> Vec<td_ui::keys::Section> {
    let mut sections = Vec::new();
    if td_alloc::reserve_vec_exact(admission, &mut sections, 1).is_err() {
        return sections;
    }
    // Its rows under the same admission, as the section itself.
    let Ok(mut rows) = td_alloc::with_capacity_in(admission, KEYS.len()) else {
        return Vec::new();
    };
    for &pair in KEYS {
        // Within the room just taken, so none takes more.
        let _ = td_alloc::push_in(admission, &mut rows, td_ui::keys::row(pair));
    }
    let section = td_ui::keys::Section { title: "PDF", rows };
    let _ = td_alloc::push_in(admission, &mut sections, section);
    sections
}

/// A fixed buffer `write!` fills, as much as fits.
struct Text<'b> {
    bytes: &'b mut [u8],
    len: usize,
}

impl core::fmt::Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(core::fmt::Error)?;
        let room = self.bytes.get_mut(self.len..end).ok_or(core::fmt::Error)?;
        room.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl Handler for Viewer {
    fn app_id(&self) -> &str {
        "td-pdf-view"
    }

    fn title(&self) -> &str {
        if let Some(locked) = &self.locked {
            return &locked.title;
        }
        self.title.as_str()
    }

    fn input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> Flow {
        match input {
            Input::Key { chord, .. } if self.locked.is_some() => self.password_key(chord),
            Input::Key { chord, .. } => self.command(chord, clipboard),
            Input::Focus(false) if self.locked.is_some() => {
                self.password = Password::new();
                self.redraw = true;
            }
            _ if self.locked.is_some() && !matches!(input, Input::Close | Input::Resize(_)) => {}
            Input::Paste(text) if self.finding => self.edit(text, false),
            Input::Wheel { rows, columns } => {
                let line = self.line();
                self.scroll(columns as f64 * line, rows as f64 * line);
            }
            Input::Pointer {
                phase,
                x,
                y,
                follow,
                ..
            } => {
                use td_ui::driven::PointerPhase;
                match phase {
                    PointerPhase::Press => {
                        if self.finding && y >= self.view.height as i64 {
                            return Flow::Continue;
                        }
                        self.message = "";
                        self.reveal_pending = false;
                        self.anchor = if follow { None } else { self.point(x, y, None) };
                        if !follow {
                            self.select_page = None;
                            self.selection = self.anchor;
                        }
                        self.drag = self.anchor.is_none().then_some((x, y));
                        self.redraw = true;
                    }
                    PointerPhase::Move => {
                        if let Some(from) = self.anchor {
                            if let Some(to) = self.point(x, y, Some(from)) {
                                self.selection = Some(from.through(to));
                                self.redraw = true;
                            }
                        }
                        if let Some((from_x, from_y)) = self.drag {
                            self.drag = Some((x, y));
                            self.scroll(
                                from_x.saturating_sub(x) as f64,
                                from_y.saturating_sub(y) as f64,
                            );
                        }
                    }
                    PointerPhase::Release => {
                        let engaged = self.anchor.is_some() || self.drag.is_some();
                        if let Some(from) = self.anchor.take() {
                            if let Some(to) = self.point(x, y, Some(from)) {
                                self.selection = Some(from.through(to));
                                self.redraw = true;
                            }
                        }
                        self.drag = None;
                        // Closing Find can move the last page under the pointer.
                        if engaged {
                            self.find_bar(false);
                        }
                    }
                }
            }
            Input::CancelPointer | Input::Focus(false) => {
                self.drag = None;
                self.anchor = None;
            }
            Input::Resize(surface) => {
                self.surface = surface;
                let scale = surface.scale.value() as f64;
                self.view
                    .fit_to(&self.layout, surface.width, self.viewport_height(), scale);
                self.moved();
            }
            Input::Close => self.quit = true,
            _ => {}
        }
        match self.quit {
            true => Flow::Quit,
            false => Flow::Continue,
        }
    }

    fn poll(&mut self, _now: u64) -> Flow {
        if let Some(done) = self.renderer.as_ref().and_then(Renderer::take) {
            self.keep(done);
            self.schedule();
        }
        if let Some(result) = self.renderer.as_ref().and_then(Renderer::take_text) {
            self.keep_text(result);
            self.schedule();
        }
        self.scan();
        self.schedule_text();
        self.take_handed();
        match self.quit {
            true => Flow::Quit,
            false => Flow::Continue,
        }
    }

    fn wait_ms(&self, _now: u64) -> u64 {
        if self.checking
            || self.opening.is_some()
            || self.asked.is_some()
            || self.reading.is_some()
            || self.pending().is_some()
        {
            8
        } else {
            100
        }
    }

    fn needs_redraw(&self) -> bool {
        self.redraw
    }

    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.redraw = false;
        raster
            .paint(&Frame { viewer: self }, surface.bounds())
            .map_err(|error| {
                td_alloc::format_in(&self.admission, format_args!("{error}")).unwrap_or_default()
            })
    }

    fn keys(&self) -> Vec<td_ui::keys::Section> {
        key_sections(&self.admission)
    }

    fn notice(&mut self, message: &str) {
        eprintln!("td-pdf-view: window: {message}");
    }
}

struct Frame<'v> {
    viewer: &'v Viewer,
}

fn rect(x: i64, y: i64, width: usize, height: usize) -> Rect {
    Rect {
        x,
        y,
        width: u32::try_from(width).unwrap_or(u32::MAX),
        height: u32::try_from(height).unwrap_or(u32::MAX),
    }
}

const ACTIVE: u64 = u64::MAX;
const OTHER: u64 = ACTIVE - 1;

impl Frame<'_> {
    fn highlights(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let v = self.viewer;
        // Even a page that overprints a full-page glyph thousands of
        // times cannot ask the window to blend without a pixel bound.
        let mut remaining = v
            .surface
            .width
            .saturating_mul(v.surface.height)
            .saturating_mul(2);
        v.view.pages(&v.layout, &mut |page, x, y, _, _| {
            let Some(text) = v.page_text(page) else {
                return;
            };
            let selection = v.selection.filter(|s| s.page == page);
            let hits = v.search.as_ref().map_or(&[][..], |s| s.on(page));
            if selection.is_none() && hits.is_empty() {
                return;
            }
            text.marks((x, y, v.view.zoom), selection, hits, |area, active| {
                let Some(clip) = area.intersection(damage) else {
                    return;
                };
                let pixels = (clip.width as usize).saturating_mul(clip.height as usize);
                if pixels > remaining {
                    return;
                }
                remaining -= pixels;
                sink(Draw {
                    clip,
                    primitive: Primitive::Image {
                        id: if active { ACTIVE } else { OTHER },
                        rect: clip,
                    },
                });
            });
        });
    }

    fn bar(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        use td_ui::raster::{fill, text_run, GlyphStyle, INK};
        let v = self.viewer;
        let mut status = [0; 96];
        let prompt = v.locked.is_some();
        let line = if prompt {
            if v.checking {
                "Checking password…"
            } else if v.retry {
                "Incorrect. Password  "
            } else {
                "PDF password  "
            }
        } else if !v.message.is_empty() {
            v.message
        } else if v.finding {
            let mut count = Text {
                bytes: &mut status,
                len: 0,
            };
            if let Some(search) = &v.search {
                let suffix = if search.hits.len() == MAX_HITS {
                    "+"
                } else if v.pending().is_some() {
                    "..."
                } else {
                    ""
                };
                let partial = if search.incomplete { " incomplete" } else { "" };
                let _ = write!(
                    count,
                    "{}/{}{suffix}{partial}  ",
                    search.current.map_or(0, |i| i + 1),
                    search.hits.len()
                );
            }
            let _ = write!(count, "Find  ");
            let n = count.len;
            status
                .get(..n)
                .and_then(|b| core::str::from_utf8(b).ok())
                .unwrap_or("Find  ")
        } else {
            return;
        };
        let scale = v.surface.scale;
        let unit = scale.value();
        let y = v.surface.height.saturating_sub(BAR * unit) as i64;
        let bar = rect(0, y, v.surface.width, BAR * unit);
        fill(bar, CHROME, damage, sink);
        let show = !prompt && v.finding && v.message.is_empty();
        let query = if show { v.query.as_str() } else { "" };
        let cells = v.surface.width / (8 * unit);
        let skip = query
            .chars()
            .count()
            .saturating_sub(cells.saturating_sub(line.len() + 2));
        let chars = line
            .chars()
            .chain(query.chars().skip(skip))
            .chain(std::iter::repeat_n('*', v.password.count()))
            .chain((show || (prompt && !v.checking)).then_some('|'));
        text_run(
            scale,
            chars,
            (8 * unit as i64, y + 6 * unit as i64),
            bar,
            GlyphStyle::regular(INK, CHROME),
            damage,
            sink,
        );
    }
}

impl Composition for Frame<'_> {
    fn surface(&self) -> Surface {
        self.viewer.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let viewer = self.viewer;
        let bounds = viewer.surface.bounds();
        td_ui::raster::fill(bounds, CHROME, damage, sink);
        let (view, layout) = (&viewer.view, &viewer.layout);
        view.pages(layout, &mut |_, x, y, w, h| {
            td_ui::raster::fill(rect(x, y, w, h), PAPER, damage, sink);
        });
        view.tiles(layout, &mut |placed| {
            let Some(index) = viewer.cached(&placed.key) else {
                return;
            };
            let place = rect(placed.x, placed.y, placed.tile.width, placed.tile.height);
            if let Some(clip) = place.intersection(damage) {
                sink(Draw {
                    clip,
                    primitive: Primitive::Image {
                        id: index as u64,
                        rect: place,
                    },
                });
            }
        });
        self.highlights(damage, sink);
        self.bar(damage, sink);
    }

    fn picture_scaled(&self, id: u64, with: &mut dyn FnMut(&Fitted, usize)) {
        let v = self.viewer;
        let size = v.surface.width.max(v.surface.height);
        match id {
            ACTIVE => with(&v.active, size),
            OTHER => with(&v.other, size),
            _ => self.picture(id, &mut |picture| with(picture, 1)),
        }
    }

    fn picture(&self, id: u64, with: &mut dyn FnMut(&Fitted)) {
        let index = usize::try_from(id).unwrap_or(usize::MAX);
        if let Some(picture) = self
            .viewer
            .cache
            .get(index)
            .and_then(|cached| cached.picture.as_ref())
        {
            with(picture);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_list_is_spelled_as_the_keymap_spells_it() {
        let sections = [td_ui::keys::Section::new("PDF", KEYS)];
        assert_eq!(td_ui::keys::check(&sections), Vec::<String>::new());
    }

    #[test]
    fn the_title_suffix_fits_its_room_at_the_most_pages() {
        let mut bytes = [0u8; TITLE_ROOM];
        let mut text = Text {
            bytes: &mut bytes,
            len: 0,
        };
        let pages = td_pdf::MAX_PAGES;
        assert!(write!(text, " \u{2014} page {pages} of {pages}").is_ok());
        // Past its room, nothing more is written.
        let mut tiny = [0u8; 4];
        let mut text = Text {
            bytes: &mut tiny,
            len: 0,
        };
        assert!(write!(text, "page 1").is_err());
    }

    #[test]
    fn the_key_list_is_made_under_its_admission_or_not_at_all() {
        // The section and its rows are two reservations: either refused,
        // the list is empty.
        for attempts in [0, 1] {
            let refusing = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
            assert!(key_sections(&refusing).is_empty(), "{attempts}");
        }
        let admitting = Budget::with_reservation_limit(1 << 20, 2).unwrap();
        let sections = key_sections(&admitting);
        assert_eq!(sections.len(), 1);
        assert_eq!(td_ui::keys::check(&sections), Vec::<String>::new());
    }

    #[derive(Default)]
    struct Offered(Option<td_ui::clipboard::OwnedText>);

    impl Clipboard for Offered {
        fn available(&self) -> bool {
            true
        }
        fn has_text(&self) -> bool {
            self.0.is_some()
        }
        fn pasting(&self) -> bool {
            false
        }
        fn copy(&mut self, _: std::sync::Arc<str>) -> Result<(), td_ui::window::Refusal> {
            panic!("unbudgeted clipboard")
        }
        fn copy_owned(
            &mut self,
            text: td_ui::clipboard::OwnedText,
        ) -> Result<(), td_ui::window::Refusal> {
            self.0 = Some(text);
            Ok(())
        }
        fn paste(&mut self) -> Result<(), td_ui::window::Refusal> {
            Ok(())
        }
    }

    fn finish(viewer: &mut Viewer) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            viewer.poll(0);
            if viewer.asked.is_none() && viewer.reading.is_none() && viewer.pending().is_none() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn find_steps_across_evicted_pages_and_copy_uses_the_original_text() {
        let budget = Budget::new(64 << 20).unwrap();
        let (mut viewer, documents) = waiting(&budget);
        let mut offer = Offered::default();
        documents.send(handed("book.pdf")).unwrap();
        viewer.poll(0);
        settle(&mut viewer);
        viewer.command("C-f", &mut offer);
        for chord in ["a", "b", " ", "c"] {
            viewer.command(chord, &mut offer);
        }
        finish(&mut viewer);
        assert_eq!(viewer.search.as_ref().unwrap().hits.len(), 12);
        assert_eq!(viewer.selection.unwrap().page, 0);
        viewer.command("C-c", &mut offer);
        assert_eq!(offer.0.as_ref().unwrap().as_str(), "Ab C");
        viewer.command("S-Return", &mut offer);
        finish(&mut viewer);
        assert_eq!(viewer.selection.unwrap().page, 11);
        assert_eq!(viewer.view.current(&viewer.layout), 11);
        viewer.command("Return", &mut offer);
        finish(&mut viewer);
        assert_eq!(viewer.selection.unwrap().page, 0);
        viewer.command("C-u", &mut offer);
        viewer.input(Input::Paste(" \n"), &mut offer);
        assert!(viewer.search.is_none());
        viewer.command("C-u", &mut offer);
        viewer.input(Input::Paste("ab c\nnext"), &mut offer);
        assert_eq!(viewer.query.as_str(), "ab c next");
        finish(&mut viewer);
        viewer.command("Escape", &mut offer);
        viewer.command("C-+", &mut offer);
        finish(&mut viewer);
        viewer.command("C-c", &mut offer);
        assert_eq!(offer.0.as_ref().unwrap().as_str(), "Ab C\nNext");
        viewer.command("C-c", &mut td_ui::window::NoClipboard);
        assert_eq!(viewer.message, "Clipboard unavailable");
        assert!(viewer.selection.is_some());
        viewer.command("Escape", &mut offer);
        assert!(viewer.selection.is_none());
        viewer.command("C-f", &mut offer);
        viewer.input(Input::Paste(&"é".repeat(300)), &mut offer);
        assert_eq!(viewer.query.chars().count(), MAX_QUERY);
        viewer.command("Backspace", &mut offer);
        assert_eq!(viewer.query.chars().count(), MAX_QUERY - 1);
        documents.send(handed("good.pdf")).unwrap();
        viewer.poll(0);
        settle(&mut viewer);
        assert!(viewer.query.is_empty() && viewer.search.is_none() && viewer.selection.is_none());
    }

    #[test]
    fn a_backwards_drag_selects_text_and_blank_paper_still_pans() {
        use td_ui::window::PointerPhase::*;
        let budget = Budget::new(64 << 20).unwrap();
        let (mut viewer, documents) = waiting(&budget);
        let mut offer = Offered::default();
        documents.send(handed("book.pdf")).unwrap();
        viewer.poll(0);
        settle(&mut viewer);
        finish(&mut viewer);
        let (x, y, _, _) = viewer.view.page(&viewer.layout, 0).unwrap();
        let zoom = viewer.view.zoom;
        let pointer = |phase, u: f64, v: f64| Input::Pointer {
            phase,
            x: (x + u * zoom) as i64,
            y: (y + v * zoom) as i64,
            extend: false,
            follow: false,
        };
        viewer.input(pointer(Press, 26.0, 27.0), &mut offer);
        viewer.input(pointer(Move, 18.0, 27.0), &mut offer);
        viewer.input(pointer(Release, 11.0, 27.0), &mut offer);
        viewer.command("C-c", &mut offer);
        assert_eq!(offer.0.as_ref().unwrap().as_str(), "Ab C");
        viewer.command("C-a", &mut offer);
        viewer.command("C-c", &mut offer);
        assert_eq!(offer.0.as_ref().unwrap().as_str(), "Ab C\nNext");
        let controlled = Input::Pointer {
            phase: Press,
            x: 50,
            y: 90,
            extend: false,
            follow: true,
        };
        viewer.input(controlled, &mut offer);
        viewer.input(pointer(Move, 11.0, 25.0), &mut offer);
        viewer.input(pointer(Release, 11.0, 25.0), &mut offer);
        assert!(viewer.selection.is_some());
        viewer.input(pointer(Press, 100.0, 70.0), &mut offer);
        viewer.input(pointer(Move, 100.0, 30.0), &mut offer);
        assert!(viewer.selection.is_none() && viewer.view.y > 0.0);
    }

    #[test]
    fn select_page_waits_for_text_and_find_leaves_room_for_the_final_line() {
        let budget = Budget::new(64 << 20).unwrap();
        let (mut viewer, documents) = waiting(&budget);
        let mut offer = Offered::default();
        documents.send(handed("book.pdf")).unwrap();
        viewer.poll(0);
        settle(&mut viewer);
        // The current page at this zoom is beyond the visible text cache.
        viewer.view.zoom_to(&viewer.layout, 0.1, (0.0, 0.0));
        viewer.moved();
        let current = viewer.view.current(&viewer.layout);
        assert!(current >= VISIBLE);
        viewer.command("C-a", &mut offer);
        viewer.command("C-c", &mut offer);
        assert_eq!(viewer.message, "Reading page text...");
        finish(&mut viewer);
        assert_eq!(viewer.message, "");
        assert_eq!(viewer.selection.unwrap().page, current);
        viewer.command("C-c", &mut offer);
        assert_eq!(offer.0.as_ref().unwrap().as_str(), "Ab C\nNext");
        viewer.command("w", &mut offer);
        viewer.command("C-f", &mut offer);
        viewer.edit("next", false);
        finish(&mut viewer);
        viewer.command("S-Return", &mut offer);
        finish(&mut viewer);
        let height = viewer.surface.height;
        assert!(viewer.view.height <= height - 28);
        viewer.command("End", &mut offer);
        finish(&mut viewer);
        let (x, y, _, _) = viewer.view.page(&viewer.layout, 11).unwrap();
        let zoom = viewer.view.zoom;
        let pointer = |phase| Input::Pointer {
            phase,
            x: (x - viewer.view.x + 11.0 * zoom) as i64,
            y: (y - viewer.view.y + 27.0 * zoom) as i64,
            extend: false,
            follow: false,
        };
        let press = pointer(td_ui::window::PointerPhase::Press);
        let release = pointer(td_ui::window::PointerPhase::Release);
        viewer.input(press, &mut offer);
        viewer.input(release, &mut offer);
        viewer.command("C-c", &mut offer);
        assert_eq!(offer.0.as_ref().unwrap().as_str(), "A");
        assert_eq!(viewer.view.height, height);
    }

    #[test]
    fn scrolling_away_from_an_evicted_match_wins_over_its_late_reply() {
        let budget = Budget::new(64 << 20).unwrap();
        let (mut viewer, documents) = waiting(&budget);
        let mut offer = Offered::default();
        documents.send(handed("book.pdf")).unwrap();
        viewer.poll(0);
        settle(&mut viewer);
        viewer.command("C-f", &mut offer);
        viewer.edit("next", false);
        finish(&mut viewer);
        assert!(viewer.page_text(2).is_none());
        viewer.command("Return", &mut offer);
        viewer.command("Return", &mut offer);
        assert_eq!(viewer.selection.unwrap().page, 2);
        viewer.command("C-c", &mut offer);
        assert_eq!(viewer.message, "Reading page text...");
        viewer.command("End", &mut offer);
        finish(&mut viewer);
        assert_eq!(viewer.view.current(&viewer.layout), 11);
        viewer.command("C-c", &mut offer);
        assert_eq!(offer.0.as_ref().unwrap().as_str(), "Next");
    }

    fn document(pages: usize) -> Vec<u8> {
        let content = "BT /F 10 Tf 3 Tr 10 70 Td [(A) -100 (b) -400 (C)] TJ 0 -15 Td (Next) Tj ET";
        let kids = (0..pages)
            .map(|i| format!("{} 0 R ", 5 + i))
            .collect::<String>();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"),
            format!("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 65 /LastChar 122 /Widths [{}] >>", "500 ".repeat(58)),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        ];
        for _ in 0..pages {
            objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F 3 0 R >> >> /Contents 4 0 R >>".to_string());
        }
        let size = objects.len() + 1;
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let at = out.len();
        let mut table = format!("xref\n0 {size}\n0000000000 65535 f\r\n");
        for offset in offsets {
            table += &format!("{offset:010} 00000 n\r\n");
        }
        table += &format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n");
        out.extend_from_slice(table.as_bytes());
        out
    }

    /// The test reader offers a single page and a book larger than the
    /// text cache, and documents that do not open.
    fn read(handed: &Handed, budget: &Budget) -> Result<BudgetVec<u8>, String> {
        let bytes = match handed.name.as_str() {
            "good.pdf" => document(1),
            "locked.pdf" => crate::security::tests::locked_pdf(),
            "corrupt.pdf" => crate::security::tests::corrupt_pdf(),
            "book.pdf" => document(12),
            "encrypted.pdf" => String::from_utf8(document(1))
                .unwrap()
                .replace("/Root 1 0 R", "/Root 1 0 R /Encrypt 1 0 R")
                .into_bytes(),
            "damaged.pdf" => b"%PDF-1.7\n1 0 obj".to_vec(),
            "letter.pdf" => b"Dear reader".to_vec(),
            _ => return Err("no such copy".into()),
        };
        let mut held = BudgetVec::with_capacity(budget, bytes.len()).unwrap();
        held.try_extend_from_slice(&bytes).unwrap();
        Ok(held)
    }

    fn handed(name: &str) -> Handed {
        Handed {
            directory: "18c-1".into(),
            name: name.into(),
        }
    }

    /// Polls until the handed document taken has opened or failed: the
    /// worker runs on its own thread.
    fn settle(viewer: &mut Viewer) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            viewer.poll(0);
            if viewer.opening.is_none() && !viewer.checking {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "never opened");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn waiting(budget: &Budget) -> (Viewer, std::sync::mpsc::SyncSender<Handed>) {
        let (documents, window) = std::sync::mpsc::sync_channel(4);
        let intake = Intake {
            documents: Some(window),
            read,
        };
        let surface = Surface::new(640, 480, td_ui::raster::Scale::default()).unwrap();
        let name = BudgetString::copy(budget, "td-pdf-view").unwrap();
        let viewer = Viewer::new(name, Shown::Waiting, intake, surface, budget).unwrap();
        (viewer, documents)
    }

    #[test]
    fn rejected_permissions_fail_the_command_but_cancellation_does_not() {
        let budget = Budget::new(64 << 20).unwrap();
        for cancel in [false, true] {
            let (mut v, sender) = waiting(&budget);
            sender.send(handed("corrupt.pdf")).unwrap();
            settle(&mut v);
            v.intake.documents = None;
            if cancel {
                v.password_key("Escape");
            } else {
                for key in ["r", "e", "a", "d", "Return"] {
                    v.password_key(key);
                }
                settle(&mut v);
            }
            assert!(v.quit);
            assert_eq!(v.opening_failure().is_some(), !cancel);
        }
    }

    #[test]
    fn passwords_stay_out_of_the_search_and_cancel_keeps_the_old_document() {
        let budget = Budget::new(64 << 20).unwrap();
        let (mut v, sender) = waiting(&budget);
        sender.send(handed("good.pdf")).unwrap();
        settle(&mut v);
        sender.send(handed("locked.pdf")).unwrap();
        settle(&mut v);
        assert!(v.locked.is_some());
        assert!(v.title().contains("locked.pdf"));
        v.password_key("Escape");
        assert!(v.title().contains("good.pdf"));
        sender.send(handed("locked.pdf")).unwrap();
        settle(&mut v);
        for key in ["é", "Backspace", "x", "Return"] {
            v.password_key(key);
        }
        settle(&mut v);
        assert!(v.retry);
        assert_eq!(v.password.count(), 0);
        for key in ["r", "e", "a", "d", "Return"] {
            v.password_key(key);
        }
        settle(&mut v);
        assert!(v.locked.is_none());
        assert!(v.title().contains("locked.pdf"));
        assert!(v.query.is_empty());
        assert!(!v.renderer.as_ref().unwrap().copy_allowed());
    }

    /// A viewer started with no document waits, titled so; a document the
    /// portal hands it is opened off the window's thread and shown, its
    /// name the title's; one that does not open leaves the shown one; and
    /// a gone intake is let go while a document is shown.
    #[test]
    fn a_handed_document_replaces_the_one_shown() {
        let budget = Budget::new(64 << 20).unwrap();
        let (mut viewer, documents) = waiting(&budget);
        assert_eq!(viewer.title(), "td-pdf-view \u{2014} no document");
        assert_eq!(viewer.poll(0), Flow::Continue);
        documents.send(handed("good.pdf")).unwrap();
        viewer.poll(0);
        settle(&mut viewer);
        assert!(viewer.renderer.is_some());
        assert_eq!(viewer.layout.pages(), 1);
        assert_eq!(viewer.title(), "good.pdf \u{2014} page 1 of 1");
        documents.send(handed("missing.pdf")).unwrap();
        viewer.poll(0);
        settle(&mut viewer);
        assert_eq!(viewer.title(), "good.pdf \u{2014} page 1 of 1");
        drop(documents);
        assert_eq!(viewer.poll(0), Flow::Continue);
        assert!(viewer.intake.documents.is_none());
    }

    /// A handed document that does not open is said in the bar, on a frame
    /// drawn for it, in a window with nothing shown and over a document,
    /// which stays; the next key takes it away, and so does a document
    /// that opens.
    #[test]
    fn a_handed_document_that_does_not_open_is_said_in_the_bar() {
        let budget = Budget::new(64 << 20).unwrap();
        for shown in [false, true] {
            let (mut viewer, documents) = waiting(&budget);
            if shown {
                documents.send(handed("good.pdf")).unwrap();
                viewer.poll(0);
                settle(&mut viewer);
                finish(&mut viewer);
            }
            let title = viewer.title().to_string();
            for (name, said) in [
                ("encrypted.pdf", ENCRYPTED),
                ("damaged.pdf", DAMAGED),
                ("letter.pdf", NOT_PDF),
                ("missing.pdf", UNREADABLE),
            ] {
                viewer.redraw = false;
                documents.send(handed(name)).unwrap();
                viewer.poll(0);
                settle(&mut viewer);
                assert_eq!(viewer.message, said, "{name}");
                assert!(viewer.needs_redraw(), "{name}");
                assert_eq!(viewer.title(), title, "{name}");
                assert_eq!(viewer.renderer.is_some(), shown, "{name}");
                viewer.command("Home", &mut Offered::default());
                assert_eq!(viewer.message, "", "{name}");
            }
            // No worker to be had.
            viewer.redraw = false;
            viewer.not_opened(NO_WORKER);
            assert!(viewer.needs_redraw() && viewer.message == NO_WORKER);
            documents.send(handed("good.pdf")).unwrap();
            viewer.poll(0);
            settle(&mut viewer);
            assert_eq!(viewer.message, "");
        }
    }

    /// A tile the painter refuses is said in the bar, unless it says
    /// something else.
    #[test]
    fn a_page_that_cannot_be_drawn_is_said_in_the_bar() {
        let budget = Budget::new(64 << 20).unwrap();
        let (mut viewer, documents) = waiting(&budget);
        documents.send(handed("good.pdf")).unwrap();
        viewer.poll(0);
        settle(&mut viewer);
        finish(&mut viewer);
        let key = viewer.cache.first().unwrap().key;
        for (before, after) in [("", UNDRAWN), ("Copied", "Copied")] {
            viewer.cache.clear();
            viewer.message = before;
            let result = Err(td_pdf_paint::Error::Tile);
            viewer.keep(Done { key, result });
            assert_eq!(viewer.message, after);
        }
        // With the cache full of tiles in view it is drawn at once too.
        viewer.cache.clear();
        while viewer.cache.len() < MAX_CACHED {
            let shown = Cached {
                key,
                picture: None,
                _charge: None,
                used: viewer.clock,
            };
            assert!(viewer.cache.push_within_capacity(shown).is_ok());
        }
        viewer.message = "";
        viewer.redraw = false;
        let result = Err(td_pdf_paint::Error::Tile);
        viewer.keep(Done { key, result });
        assert_eq!(viewer.cache.len(), MAX_CACHED);
        assert!(viewer.needs_redraw() && viewer.message == UNDRAWN);
    }

    /// An intake gone while nothing is shown leaves the window nothing to
    /// wait for: it quits.
    #[test]
    fn a_waiting_window_whose_intake_goes_quits() {
        let budget = Budget::new(64 << 20).unwrap();
        let (mut viewer, documents) = waiting(&budget);
        drop(documents);
        assert_eq!(viewer.poll(0), Flow::Continue);
        assert_eq!(viewer.poll(0), Flow::Quit);
        assert!(viewer.abandoned());
    }
}
