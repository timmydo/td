//! The browser in its window (DESIGN.md §8): the address row, the page
//! and the status row; the history; and each navigation's fetch on a
//! thread of its own, which hands the reply to the one render thread to
//! be parsed, styled and laid out (DESIGN.md §10), and waits for it, its
//! document taken when the window next polls. The window paints, finds,
//! selects and copies from the laid page; a new width, scale or face asks
//! the render thread to lay it out again. A save into Downloads runs on a
//! worker's thread too.

use std::borrow::Cow;
use std::fmt;
use std::fs::File;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use td_alloc::{Budget, BudgetShared};
use td_html::document::NodeId;
use td_ui::chrome::{Status, Strip, TabHit, TextEntry, ROW};
use td_ui::clipboard::{OwnedText, TextError};
use td_ui::control_socket::Socket;
use td_ui::control_worker::Worker as Control;
use td_ui::driven::{self, Payload};
use td_ui::entry_model::{Action, EntryModel, Outcome};
use td_ui::keys::Section;
use td_ui::picture::Fitted;
use td_ui::prose::{Faces, FontData, Metrics};
use td_ui::raster::{
    fill, Draw, Primitive, Raster, Rect, Scale, Surface, TextFamily, CHROME, PAPER,
};
use td_ui::window::{Clipboard, Flow, Handler, Input, PointerPhase};
use td_ui::CELL_WIDTH;
use td_url::{Reference, Url};

use crate::blocking::{self, Blocking, Lists, Screen, Tally};
use crate::bookmarks;
use crate::cookies::{self, Context, Cookies};
use crate::document::script::storage;
use crate::document::{self, Answer, Body, Document, Dropped, Lane, Made, Renderer, MAX_MARKUP};
use crate::fetch;
use crate::fonts::{self, Fonts};
use crate::forms::Forms;
use crate::history;
use crate::pages;
use crate::pick::{self, Picked, Picker};
use crate::pictures::{self, Pictures};
use crate::profile::{self, Forgetting, Profile, Unkept};
use crate::save;
use crate::shown;
use crate::subresource::{self, Slots};
use crate::suggest;
use crate::tabs::{Tabs, MAX_TABS};
use td_page::controls::State as _;
use td_page::fonts::Measure;
use td_page::page::{Laid, Want};
use td_page::paint::{self, Marks, Scratch};
use td_page::pipeline::{self, Again, Refusal, Rung};
use td_page::selection::{Click, Pointer, Press, DRAG_SCROLL_MS};
use td_page::text;
use td_page::tree::Source;
use td_page::view::{self, Anchor, Pane, Selection, View};
#[cfg(test)]
use td_page::{
    selection::{DRAG_SCROLL_LINES, NEAR},
    text::Place,
};
use td_ui::prose::PageFaces;

mod address;
mod behind;
pub mod control;
mod desktop;
mod find;
mod menu;
mod navigation;
pub(crate) mod passkey;
mod script;
mod script_sites;
mod search;
mod session;
mod tab_tools;
mod zoom;

const MAX_ADDRESS: usize = 4096;
const MAX_QUERY: usize = td_page::search::MAX_QUERY;
/// The most bytes of an encoding's label the encoding row takes.
const MAX_LABEL: usize = 64;
/// The most pages each of back and forward keeps.
pub const MAX_HISTORY: usize = 100;
/// The most fetch threads at once, navigations and saves together.
pub const MAX_WORKERS: usize = 4;
/// Cells a `Left` or `Right` press, or a wheel's column, scrolls across.
const ACROSS: i64 = 4;
const LOADING_WAIT_MS: u64 = 50;
/// The most of the control socket's requests one turn answers.
const CONTROL_PER_TURN: usize = 4;
/// Links the portal handed td-web opened each turn: as many as may wait.
const LINKS_PER_TURN: usize = 4;
/// How often an idle window looks for a link the portal handed td-web: a
/// quarter second, which a person does not wait on, rather than the
/// loading pace for the whole life of the shipped program; and while a
/// td-pdf-view `Ctrl+O` started runs, for its refusal of the document.
const LINKS_WAIT_MS: u64 = 250;
const IDLE_WAIT_MS: u64 = 1000;
/// The least viewport, in ems of td-ui's prose size: a narrower pane
/// shows the page's left and scrolls across it.
pub const MIN_WRAP_EMS: i64 = 8;
/// The most bytes a copy takes.
pub const MAX_COPY: usize = td_ui::clipboard::MAX_BYTES;
const MULTI_CLICK_MS: u64 = td_ui::messages::MULTI_CLICK_MS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Focus {
    Address,
    Page,
    Find,
    /// The row choosing the encoding the page is decoded in.
    Encoding,
    /// The row naming the folder the page's bookmark is filed in.
    Folder,
}

/// A history entry: the page's URL, its fragment and the top's place;
/// the answer to a form's POST, that form's body, which going to it again
/// sends again, asked first (DESIGN.md §11, "Forms").
#[derive(Debug, PartialEq)]
struct Entry {
    url: Url,
    fragment: Option<String>,
    top: Option<Anchor>,
    posted: Option<Posted>,
    /// The encoding the person chose for its page, kept as it is gone back
    /// to (DESIGN.md §5, "Encodings").
    encoding: Option<td_charset::Encoding>,
    /// How fetching it again stands to its site: the person's choice for
    /// a page shown, but, for one a navigation was cut short going to, as
    /// that navigation stood ("Cookies" under State).
    context: Context,
    /// Automatic session restoration keeps the original GET's context
    /// even where an explicit history step would be same-site.
    resume: Option<fetch::Resent>,
    /// Its page's source shown, not the page (DESIGN.md, "Source").
    source: bool,
}

/// A form's POST kept for its history entry: its body in its encoding,
/// in the window's budget (history outlives the page that sent it), and
/// how the POST that answered went, which sending it again keeps. A body
/// that carried chosen files or a passkey reply is not kept (`body` none): its answer
/// is not sent again, its files to be chosen again.
#[derive(Debug, PartialEq)]
struct Posted {
    once: bool,
    body: Option<BudgetShared<crate::submit::Body>>,
    resent: fetch::Resent,
}

fn unavailable_post(post: Option<&Posted>) -> &'static str {
    if post.is_some_and(|p| p.once) {
        "Use a new passkey challenge to submit again"
    } else {
        FILES_NOT_KEPT
    }
}

impl Posted {
    /// The same POST, its body shared, not copied; none past the budget.
    fn try_share(&self) -> Option<Self> {
        let body = match &self.body {
            Some(body) => Some(body.try_clone().ok()?),
            None => None,
        };
        Some(Self {
            body,
            once: self.once,
            resent: self.resent.share(),
        })
    }

    /// As a navigation sends it: none for a body not kept.
    fn post(&self) -> Option<fetch::Post<'_>> {
        let body = self.body.as_ref()?;
        Some(fetch::Post {
            body: body.bytes(),
            media: body.content_type(),
            public: self.resent.public,
            origin: body.origin(),
            tainted: self.resent.tainted,
        })
    }

    /// Drop file and passkey bodies when their answer arrives.
    fn kept(self) -> Self {
        Self {
            once: self.once,
            body: self.body.filter(|body| !self.once && !body.holds_files()),
            resent: self.resent,
        }
    }
}

impl Entry {
    /// A copy to go to: its URL and fragment in `admission`'s storage,
    /// its form's body shared; none past it.
    fn try_copy(&self, admission: &impl td_alloc::Reservations) -> Option<Self> {
        Some(Self {
            url: copy_url(admission, &self.url)?,
            fragment: match &self.fragment {
                Some(name) => Some(td_alloc::string_in(admission, name).ok()?),
                None => None,
            },
            top: self.top,
            posted: match &self.posted {
                Some(posted) => Some(posted.try_share()?),
                None => None,
            },
            encoding: self.encoding,
            context: self.context,
            resume: self.resume.as_ref().map(fetch::Resent::share),
            source: self.source,
        })
    }

    /// The bytes it holds beside itself: its URL's text and its fragment
    /// (a form's body is charged where it is made).
    fn held_bytes(&self) -> usize {
        address_bytes(&self.url, self.fragment.as_deref())
    }
}

fn address_bytes(url: &Url, fragment: Option<&str>) -> usize {
    url.origin().len()
        + url.path_and_query().len()
        + url.destination.host.len()
        + fragment.map_or(0, str::len)
}

/// The bytes a history list holds: its places and its entries' text.
fn list_bytes(list: &[Entry], capacity: usize) -> usize {
    capacity * std::mem::size_of::<Entry>() + list.iter().map(Entry::held_bytes).sum::<usize>()
}

/// A tab not shown (DESIGN.md, "Tabs"): its history and the entry of
/// the page it showed or was going to, and the page itself while it is
/// kept; shown again, that page, else the entry loaded as a reload does.
struct Parked {
    behind: behind::Behind,
    tab: Option<storage::Tab>,
    back: Vec<Entry>,
    forward: Vec<Entry>,
    /// None for a tab that never had a page. It is fetched, when the tab
    /// is shown, in its own context: a link opened behind, or a
    /// navigation cut short, as it stood to its site; a page shown as the
    /// person's choice, as a reload is.
    here: Option<Entry>,
    /// What the tab strip names it by.
    label: td_alloc::BudgetString,
    /// Its page, kept whole while the root has room for it.
    kept: Option<Kept>,
    /// What its history and entry hold, charged to the window's budget
    /// while it is parked.
    _held: td_alloc::Charge,
}

impl Parked {
    /// A background link or restored address has no history or live page.
    pub(super) fn from_entry(budget: &Budget, entry: Entry) -> Option<Self> {
        let mut name = [0u8; MAX_TAB_LABEL];
        let shown = shown::bare(&entry.url, ADDRESS_LABEL);
        let label = td_alloc::format_into(&mut name, format_args!("{shown}")).ok()?;
        Some(Self {
            tab: None,
            back: Vec::new(),
            forward: Vec::new(),
            label: td_alloc::BudgetString::copy(budget, label).ok()?,
            behind: behind::Behind::Idle,
            _held: budget.charge(entry.held_bytes()).ok()?,
            here: Some(entry),
            kept: None,
        })
    }
}

/// What a tab left gives back: its history, the entry of the page it
/// showed or was going to, and the page itself where it was kept.
struct Left {
    back: Vec<Entry>,
    forward: Vec<Entry>,
    here: Option<Entry>,
    page: Option<Current>,
}

/// A parked tab's page kept whole (DESIGN.md, "Tabs"): shown again, it is
/// shown as it was left, nothing fetched.
struct Kept {
    page: Current,
    title: String,
    /// When its tab was left, by the window's count of tabs left: the
    /// least is let go first.
    left: u64,
}

/// The most parked tabs that keep their page.
const MAX_KEPT: usize = 4;

/// The headroom the page root keeps for the tab shown before any parked
/// tab's page: td-page's page and sheets terms, the ceilings a page made
/// beside the page shown takes its tree, layout and sheets within.
const KEEP_RESERVE: usize = td_page::memory::PAGE + td_page::memory::SHEETS;

/// The bytes a page holds in the root: its budget's, its terms' among it.
fn held_by(page: &Current) -> usize {
    match &page.doc.body {
        Body::Page(page) => page.budget.used(),
        Body::Picture(picture) => picture.budget().used(),
        Body::Blank | Body::Resources => 0,
    }
}

/// The most bytes of a tab's name the strip is given.
const MAX_TAB_LABEL: usize = 96;
/// The most cells of an address as a tab's name, its marks of a cut
/// three bytes each.
const ADDRESS_LABEL: usize = MAX_TAB_LABEL - 6;
/// The bytes of a name in the strip with its loading mark.
const STRIP_NAME: usize = MAX_TAB_LABEL + LOADING_MARK.len();

/// The name of a tab not shown: `title` cut at a character to
/// `MAX_TAB_LABEL` bytes.
fn tab_label(title: &str) -> &str {
    let mut end = title.len().min(MAX_TAB_LABEL);
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    title.get(..end).unwrap_or_default()
}

/// The mark a loading tab's name carries in the strip.
const LOADING_MARK: &str = "… ";

/// `label` after `mark`, in `buffer`, cut at a character to fit it.
fn marked<'b>(buffer: &'b mut [u8], mark: &str, label: &str) -> &'b str {
    let mut len = 0;
    for c in mark.chars().chain(label.chars()) {
        let Some(to) = buffer.get_mut(len..len + c.len_utf8()) else {
            break;
        };
        c.encode_utf8(to);
        len += c.len_utf8();
    }
    buffer
        .get(..len)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .unwrap_or_default()
}

/// What the status row says when a tab would pass `MAX_TABS`.
const TABS_FULL: &str = "at most 32 tabs are open; Ctrl+W closes one";
const _: () = assert!(MAX_TABS == 32, "TABS_FULL names the bound");
/// What it says when the window's budget refuses to keep a tab.
const NO_ROOM_FOR_TAB: &str = "no memory to keep the tab; it stays shown";

const FORM_BLOCKED: &str = "form blocked by content security policy";

/// The prompt a form carrying a password over plain http waits under.
const PASSWORD_PROMPT: &str =
    "this form sends a password unencrypted (http): Enter sends it, any other key does not";

/// The prompt a step or reload to a POST's answer waits under.
const RESEND_PROMPT: &str =
    "this page is a form's answer: Enter sends the form again, any other key does not";

impl Pending {
    /// `Ok`, to wait on the person, where `waits`; else `Err`, to be done
    /// at once.
    fn wait_if(self, waits: bool) -> Result<Self, Self> {
        if waits {
            Ok(self)
        } else {
            Err(self)
        }
    }
}

/// What waits on the person's `Enter` under a prompt.
#[derive(Debug)]
enum Pending {
    /// A form's GET, carrying a password over plain http.
    Get(Reference),
    /// A form's POST, carrying a password over plain http: its URL, the
    /// fragment its action named, its body, and its cookies' context.
    Post(
        Url,
        Option<String>,
        BudgetShared<crate::submit::Body>,
        Context,
    ),
    /// A history step or reload that sends a form again.
    Resend(Motion),
}

/// What an entry made of a key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Edited {
    /// Not its key.
    Ignored,
    /// Its key, its text as it was.
    Taken,
    /// Its text changed.
    Changed,
}

/// What the person does to a focused form control.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ControlAct {
    /// Space: a check box toggled, a radio button checked.
    Toggle,
    /// Up or Down: a select's option before or after, not past its ends.
    Step(bool),
    /// A click: as Space, a select's next option, round at its end.
    Click,
    /// Enter: a file input pressed, as Space and a click press it;
    /// nothing to another control.
    Enter,
}

/// A file input whose files the person is choosing: the input, the
/// chooser's answer to come, and the flag that tells the chooser its page
/// was let go, set as this drops with the page.
struct Picking {
    node: NodeId,
    answer: Receiver<Picked>,
    gone: BudgetShared<AtomicBool>,
}

impl Drop for Picking {
    fn drop(&mut self) {
        self.gone.store(true, Ordering::SeqCst);
    }
}

/// A bookmarks file being chosen in td-portal's chooser (DESIGN.md §6,
/// "Bookmarks"): its answer to come, and the flag that closes its
/// dialog once the window lets it go.
struct Importing {
    answer: Receiver<Picked>,
    gone: BudgetShared<AtomicBool>,
}

impl Drop for Importing {
    fn drop(&mut self) {
        self.gone.store(true, Ordering::SeqCst);
    }
}

/// A chooser thread alive, counted in the window's `choosers` until it
/// ends.
struct LiveChooser(BudgetShared<AtomicUsize>);

impl Drop for LiveChooser {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What a press says while a choice let go still ends.
const STILL_ENDING: &str = "the last choice of files is still ending; try again shortly";

/// What the status row says while the person chooses files.
const CHOOSING: &str = "choosing files in td-portal's file chooser";

/// What a reload or history step to the answer of a form that sent
/// files says: their bytes were not kept.
const FILES_NOT_KEPT: &str =
    "the form is not sent again: its files are not kept; choose them again on its page";

/// Said when the jar forgot its cookies and the profile refused to.
const FORGOT_IN_MEMORY: &str =
    "the cookies are forgotten for this run, but the profile refused to forget them; tried again";
/// Said when the profile forgot them but the disk refused the rewrite
/// that takes their bytes out of its file.
const FORGOT_NOT_REWRITTEN: &str =
    "the cookies are forgotten, but their bytes stay in the profile's file until a rewrite \
     the disk refused; tried again";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Motion {
    New,
    /// New, its address the person's choice, which the address row names
    /// while it loads. Converted to New when starting the fetch.
    Chosen,
    /// Converted to New when starting the fetch.
    Form,
    Back,
    Forward,
    Reload,
    Refresh,
    /// The page shown's reader view, made beside it (DESIGN.md,
    /// "Reader view").
    Reader,
}

type Arrival = (Document, Option<String>);

const FETCHING: u8 = 0;
const WRITING: u8 = 1;
const STOPPED: u8 = 2;
const SYNCING: u8 = 3;
const PUBLISHING: u8 = 4;

struct SaveState {
    total: AtomicUsize,
    written: AtomicUsize,
    phase: AtomicU8,
    admission: td_alloc::Alloc,
    /// The cells of the list of downloads as it began, which its messages
    /// are cut for: the status row has more.
    columns: usize,
}

struct Saving {
    progress: (u8, usize),
    source: menu::downloads::Source,
    visible: bool,
    answer: Receiver<Option<Cow<'static, str>>>,
    state: Arc<SaveState>,
    thread: JoinHandle<()>,
}

struct Loading {
    activity: Option<BudgetShared<document::script::Activity>>,
    url: Url,
    fragment: Option<String>,
    motion: Motion,
    top: Option<Anchor>,
    /// Taken to be let go on the render thread when it is stopped.
    answer: Option<Receiver<Option<Arrival>>>,
    stopped: Stopped,
    /// The fetch's ask for room for a picture, and the window's answer:
    /// whether it let the page shown go (DESIGN.md §10, "Memory").
    room: Receiver<()>,
    released: Sender<bool>,
    /// Room given for a picture, owed to the fetch once what was let go
    /// has left the window: whether the page shown was let go.
    owed: Option<bool>,
    /// A reload of the page let go for a picture's room: stopped or
    /// overtaken, its entry is held again.
    restores: bool,
    /// A form's body the navigation POSTs, kept for its history entry
    /// when it answers as a POST.
    posted: Option<Posted>,
    /// The encoding the person chose for the page, kept for its entry.
    encoding: Option<td_charset::Encoding>,
    /// How its first hop stands to its site, kept in its entry when it
    /// is cut short.
    request: fetch::Resent,
    /// Its page's source is shown, not the page.
    source: bool,
    /// Told once the page waits for its sheets.
    styles: Receiver<()>,
    styling: bool,
    /// What the navigation and its page had blocked, the page's once it
    /// is shown.
    tally: Tally,
    /// The address row names it while the page shown stays: the person
    /// chose it, and has not used that page since.
    named: bool,
}

/// A navigation's stop flag, raised when its `Loading` goes.
struct Stopped(Arc<AtomicBool>, Option<BudgetShared<AtomicBool>>);

impl Stopped {
    fn cancel(&self) {
        if let Some(background) = &self.1 {
            background.store(true, Ordering::SeqCst);
        }
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A navigation's channels to the window, on its fetch thread.
struct Told {
    send: Sender<Option<Arrival>>,
    room: Sender<()>,
    released: Receiver<bool>,
    styles: Sender<()>,
}

/// Who chose a navigation, which decides how its first hop stands to
/// its site (DESIGN.md §6, "Cookies").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chooser {
    /// The person: an address typed, or given on the command line or
    /// the control seam, a reload, a history step, a save.
    Person,
    /// The page shown, by a link or a picture.
    Page,
    /// Another program, by a link the portal handed td-web.
    Elsewhere,
}

/// What a navigation's fetch thread fetches its page and its sheets with,
/// and how its first hop stands to the site that led to it.
struct Sheets {
    refresh: bool,
    cache: Option<fetch::cache::Access>,
    behind: Option<behind::Job>,
    script: Option<script_sites::Permit>,
    fetcher: fetch::Shared,
    cookies: cookies::Shared,
    /// The window's blocking, and what the navigation's page had blocked.
    blocking: Blocking,
    tally: Tally,
    request: fetch::Resent,
    slots: Slots,
    wait: Duration,
    /// The encoding the person chose for the page, if any.
    encoding: Option<td_charset::Encoding>,
    /// The form body the navigation POSTs.
    post: Option<Posted>,
    /// The page's source is shown, not the page.
    source: bool,
    /// That source as the page shown holds it, decoded, and the status its
    /// page was answered with: nothing is fetched (DESIGN.md, "Source").
    held: Option<(Vec<u8>, u16)>,
}

impl Drop for Stopped {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// A relayout the render thread is making.
struct Relayout {
    answer: Answer,
    cancel: document::Cancel,
    /// The top's place when it was asked.
    top: Option<Anchor>,
    /// The focused link's element when it was asked.
    focused: Option<NodeId>,
    /// What it lays the page out for.
    want: Want,
    /// The old layout was let go first.
    let_go: bool,
    states: Option<(bool, bool, bool)>,
}

impl Drop for Relayout {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

enum Target {
    Label(NodeId),
    Link(usize, bool),
    Image(NodeId, bool),
}

/// Whether `node`'s picture is drawn in what `laid` lays: not a box
/// drawn with nothing in it, its copy refused or its drawing measured
/// only, which the status row counts not shown.
fn drawn_in(laid: Option<&BudgetShared<Laid>>, node: NodeId) -> bool {
    !laid.is_some_and(|laid| laid.refused(node) || laid.measured(node))
}

struct Clock {
    epoch: Instant,
    #[cfg(test)]
    fixed: Option<u64>,
}

impl Clock {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            #[cfg(test)]
            fixed: None,
        }
    }

    fn now(&self) -> u64 {
        #[cfg(test)]
        if let Some(fixed) = self.fixed {
            return fixed;
        }
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// The focused text field's or text area's editor (DESIGN.md §10, "Form
/// controls"): made when it takes the focus, let go with its caret when
/// the focus leaves, its text written into the page's forms at each
/// change.
struct Field {
    node: NodeId,
    draft: Option<desktop::Draft>,
    /// A public field's value before the first user edit.
    before_edit: Option<td_alloc::BudgetString>,
    entry: EntryModel,
    /// A text area's: its lines its own, `Return` a line break.
    area: bool,
    /// A text area's lines wrapped at its width (not `wrap=off`): its
    /// line keys move by the rows it shows.
    wrap: bool,
    password: bool,
    /// A password's characters shown (`Ctrl+Shift+H`), until the focus
    /// leaves it.
    shown: bool,
    readonly: bool,
    /// Its `maxlength`, in UTF-16 code units, where HTML applies it.
    most: Option<usize>,
}

/// Types `value`'s scalars as a field (or, `area`, a text area) keeps
/// them into `entry` at its caret, over its selection, while they fit
/// `room` UTF-16 code units (`maxlength`'s measure): how many went in,
/// and whether all did, the room or the entry's byte limit stopping the
/// rest. In chunks of up to `TYPED_CHUNK` bytes, each pasted whole, so
/// a text area's 64 KiB costs a walk of the entry a chunk, not a scalar;
/// a chunk past the entry's limit goes in scalar by scalar until it
/// stops.
fn type_into(entry: &mut EntryModel, value: &str, room: usize, area: bool) -> (usize, bool) {
    use td_page::controls::{area_scalars, field_scalars};
    let (mut lines, mut line) = (area_scalars(value), field_scalars(value));
    let scalars: &mut dyn Iterator<Item = char> = if area { &mut lines } else { &mut line };
    let mut scalars = scalars.peekable();
    let mut chunk = [0u8; TYPED_CHUNK];
    let mut typed = 0;
    let mut left = room;
    loop {
        let (mut len, mut n, mut roomless) = (0, 0, false);
        while let Some(&c) = scalars.peek() {
            let Some(rest) = left.checked_sub(c.len_utf16()) else {
                roomless = true;
                break;
            };
            let Some(to) = chunk.get_mut(len..len + c.len_utf8()) else {
                break;
            };
            c.encode_utf8(to);
            len += c.len_utf8();
            left = rest;
            n += 1;
            scalars.next();
        }
        let Some(text) = chunk.get(..len).and_then(|b| core::str::from_utf8(b).ok()) else {
            return (typed, false);
        };
        if text.is_empty() {
            return (typed, !roomless);
        }
        if entry.paste(text).is_ok() {
            typed += n;
        } else {
            for c in text.chars() {
                if entry.act(Action::Insert(c)).is_err() {
                    return (typed, false);
                }
                typed += 1;
            }
        }
        if roomless {
            return (typed, false);
        }
    }
}

/// The most bytes `type_into` pastes into an editor at once.
const TYPED_CHUNK: usize = 256;

/// A text's length in UTF-16 code units, `maxlength`'s measure (HTML
/// §4.10.18.4.4).
fn units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// The UTF-16 code units of an entry's text outside its selection: what
/// typing over the selection keeps.
fn kept_units(entry: &EntryModel) -> usize {
    let text = entry.text();
    let total = units(text);
    let Some((from, to)) = entry.selection() else {
        return total;
    };
    let selected: usize = text
        .chars()
        .skip(from)
        .take(to.saturating_sub(from))
        .map(char::len_utf16)
        .sum();
    total.saturating_sub(selected)
}

/// `entry` holding `value` as its editor takes it (a text area's, `area`),
/// its caret at its end.
fn refill(entry: &mut EntryModel, value: &str, area: bool) {
    entry.clear();
    let _ = type_into(entry, value, usize::MAX, area);
}

struct Current {
    refresh: Option<u64>,
    doc: Document,
    task: Option<script::PageTask>,
    fragment: Option<String>,
    view: View,
    excerpt: Option<desktop::Continuation>,
    /// The measure the shown layout was laid with: its faces, scale and
    /// body family, so replayed advances agree with it.
    measure: Option<Measure>,
    relayout: Option<Relayout>,
    /// A relayout wanted while one runs: the newest only.
    again: bool,
    /// The page's own styles are shown; `F9` clears it for this page.
    styles: bool,
    /// The last relayout was refused and the old layout kept.
    kept: bool,
    find_refused: bool,
    /// The last paint was cut by one of its bounds.
    cut: bool,
    fitted: PictureFit,
    /// Paper left where a page was let go for a picture's room: the
    /// entry of the page it was, for history, a reload and a stop.
    held: Option<Entry>,
    /// The page's inline pictures (DESIGN.md §10, "Subresources").
    pictures: Option<Pictures>,
    /// The page's own fonts (DESIGN.md, "Web fonts"), and whether
    /// those its first layout wanted were looked for.
    fonts: Option<Fonts>,
    fonts_asked: bool,
    /// A navigation cancelled the relayout that ran beside the layout
    /// shown: laid again once no navigation is out.
    relay_after: bool,
    /// The want last laid again for copies refused beside the old
    /// layout's: once a want, so a shortage never loops.
    refit: Option<Want>,
    /// The next relayout is asked though it wants what the layout shown
    /// was laid for: the old layout's copies, let go ahead of it on the
    /// lane, leave room for those refused.
    refitting: bool,
    pending_style: Option<BudgetShared<td_page::tree::Tree>>,
    /// A script publication superseded the pending input's snapshot.
    pending_hit_test: bool,
    keyboard_focus: bool,
    reveal_target: bool,
    restore_target: Option<(Anchor, i64)>,
    /// What the person changed of the page's form controls.
    forms: Forms,
    /// The focused text field's editor.
    field: Option<Field>,
    /// What waits on the person under its prompt: `Enter` does it, any
    /// other key does not.
    pending: Option<(Pending, &'static str)>,
    /// The page as the answer to a form's POST: that form's body, kept
    /// for its history entry.
    posted: Option<Posted>,
    /// The encoding the person chose for the page shown, if any.
    encoding: Option<td_charset::Encoding>,
    /// What the page had blocked, its navigation's hops and its
    /// subresources; none for a page no navigation brought.
    tally: Option<Tally>,
    /// What of it the status row was last drawn for.
    told: usize,
    /// A file input whose files the person is choosing, dropped with the
    /// page.
    picking: Option<Picking>,
}

impl Current {
    fn visible_url(&self) -> Option<&Url> {
        let fetched = self.doc.url.as_ref()?;
        Some(
            self.doc
                .script
                .as_ref()
                .and_then(|s| s.history.as_ref())
                .map_or(fetched, |h| &h.position.current.url),
        )
    }

    fn new(mut doc: Document, fragment: Option<String>) -> Self {
        let fragment = match doc.script.as_mut().and_then(|s| s.history.as_mut()) {
            Some(history) => history.position.fragment.take(),
            None => fragment,
        };
        Self {
            refresh: None,
            doc,
            task: None,
            fragment,
            excerpt: None,
            view: View {
                controls: true,
                ..View::default()
            },
            forms: Forms::default(),
            picking: None,
            field: None,
            pending: None,
            posted: None,
            encoding: None,
            tally: None,
            told: 0,
            measure: None,
            relayout: None,
            again: false,
            styles: true,
            kept: false,
            find_refused: false,
            cut: false,
            fitted: PictureFit::Empty,
            held: None,
            pictures: None,
            fonts: None,
            fonts_asked: false,
            relay_after: false,
            refit: None,
            refitting: false,
            pending_style: None,
            pending_hit_test: false,
            keyboard_focus: false,
            reveal_target: false,
            restore_target: None,
        }
    }

    fn laid(&self) -> Option<&BudgetShared<Laid>> {
        self.doc.page()?.laid.as_ref()
    }
}

#[derive(Default)]
enum PictureFit {
    #[default]
    Empty,
    Ready(td_page::memory::Resident<Fitted>),
    Failed,
}
impl PictureFit {
    fn get_or_fit(
        &mut self,
        fit: impl FnOnce() -> Option<td_page::memory::Resident<Fitted>>,
    ) -> Option<&Fitted> {
        if matches!(self, Self::Empty) {
            *self = fit().map_or(Self::Failed, Self::Ready);
        }
        match self {
            Self::Ready(image) => Some(image),
            _ => None,
        }
    }
}

/// The measure `doc`'s layout was laid with, made anew in `slot` when
/// the layout's scale or face changed and given the layout's own fonts
/// (`Measure::follow`), and a handle on the layout: every place, hit
/// and selection over it replays through td-page's `text` and `view`,
/// which take any `FontMetrics` and follow nothing themselves.
fn measure_of<'m>(
    doc: &Document,
    slot: &'m mut Option<Measure>,
    renderer: &Renderer,
) -> Option<(BudgetShared<Laid>, &'m mut Measure)> {
    let laid = doc.page()?.laid.as_ref()?.try_clone().ok()?;
    let want = laid.want;
    let fits = slot
        .as_ref()
        .is_some_and(|m| m.scale().value() == usize::from(want.scale) && m.body() == want.body);
    if !fits {
        let scale = Scale::new(want.scale).unwrap_or_default();
        *slot = Some(Measure::from_data(
            renderer.fonts(),
            scale,
            want.body,
            renderer.budget(),
        ));
    }
    let measure = slot.as_mut()?;
    measure.follow(&laid);
    Some((laid, measure))
}

/// The image `item` is, when it is in no link: one a click opens. An
/// inline-block's placeholder is none, and so is an inline drawing: only
/// an HTML `img` has an address to open. One of `pointer-events: none`
/// takes no point, nor one a pseudo-element's box over its line covers
/// at window point (x, y) (td-page's `Laid::pseudo_over`).
fn unlinked_image(
    laid: &Laid,
    item: Option<text::Item>,
    view: &View,
    pane: &Pane,
    (x, y): (i64, i64),
) -> Option<NodeId> {
    let item = item?;
    let text::Piece::Replaced(i) = item.piece else {
        return None;
    };
    let line = laid.lines().get(text::line_of(laid, item.start))?;
    let replaced = line
        .replaced
        .get(i)
        .filter(|r| !r.atomic && !laid.inert_style(r.style))?;
    let (px, py) = view.point(pane, x, y);
    if laid
        .pseudo_over(line, px, py, view.frame(pane).scroll())
        .is_some()
    {
        return None;
    }
    let node = replaced.node;
    let img = html_img(laid.tree().document(), node).is_some();
    (img && laid.tree().link(node).is_none()).then_some(node)
}

/// `node` as an HTML `img`.
fn html_img(
    document: &td_html::document::Document,
    node: NodeId,
) -> Option<&td_html::document::Element> {
    document
        .node(node)?
        .element()
        .filter(|e| e.namespace == td_html::document::Namespace::Html && e.name.as_str() == "img")
}

/// Steps find's current match, which becomes the selection.
fn step_hit(view: &mut View, laid: &Laid, measure: &mut Measure, pane: &Pane, forward: bool) {
    view.step_hit(laid, measure, pane, forward);
    if !view.hits().is_empty() {
        view.focus = None;
    }
}

/// The static notice a page or picture td-web could not keep shows: rung
/// 4, painted from static text.
fn notice(surface: Surface, page: Rect, bounds: Rect, sink: &mut dyn FnMut(td_ui::raster::Draw)) {
    fill(page, PAPER, bounds, sink);
    td_ui::raster::text_run(
        surface.scale,
        "Page unavailable: memory or decode budget exhausted.".chars(),
        (page.x, page.y),
        page,
        td_ui::raster::GlyphStyle::regular(td_ui::raster::INK, PAPER),
        bounds,
        sink,
    );
}

/// The td-pdf-view processes `Ctrl+O` may run at once: each holds a handle
/// of a kept body while it is written, and a viewer is a process of the
/// caller's.
const MAX_VIEWERS: usize = 4;
/// A viewer that refused its document before any window
/// (`td_ui::viewer::REFUSED`).
const VIEWER_REFUSED: u8 = 1;
/// A viewer that ended unsuccessfully otherwise.
const VIEWER_FAILED: u8 = 2;
/// How long after starting a viewer the window looks for its refusal at
/// `LINKS_WAIT_MS`: it comes before any window, in moments.
const VIEWER_WATCH_MS: u64 = 10_000;

/// What the viewer writers tell the window: how many viewers run, and
/// how the last to end unsuccessfully ended.
#[derive(Default)]
struct Viewers {
    running: AtomicUsize,
    /// 0, or how the last viewer to end unsuccessfully ended:
    /// `VIEWER_REFUSED` or `VIEWER_FAILED`.
    ended: std::sync::atomic::AtomicU8,
}

pub struct App {
    script: bool,
    slow: bool,
    script_sites: script_sites::Choices,
    storage: storage::Window,
    tab: Option<storage::Tab>,
    fetcher: fetch::Shared,
    /// The session's cookies (DESIGN.md §6, "Cookies"), which its
    /// navigations, saves and own-site subresources send and keep.
    cookies: cookies::Shared,
    /// What td-web keeps between runs (DESIGN.md §6, "The profile"), or
    /// why it keeps nothing this run.
    profile: Result<BudgetShared<Profile>, Unkept>,
    /// Whether the window is private (DESIGN.md §6, "Private windows"):
    /// it keeps no history, and its cookies are a jar of its own that the
    /// profile never sees.
    private: bool,
    provider: search::Provider,
    saved_provider: search::Provider,
    /// The window's own jar while it is private, given back when it
    /// leaves; none for a window started private.
    cookies_aside: Option<cookies::Shared>,
    /// The terms every private jar of the window is made from, a
    /// `cookies::TERM` and a `cookies::HEADERS`: a jar a fetch still
    /// holds after the window left private shares them with the next,
    /// so the window's jars hold two terms at most (DESIGN.md §10, "The
    /// jail").
    private_terms: (Budget, Budget),
    /// What the history suggests for the address typed (DESIGN.md §8,
    /// "Suggestions"), the one chosen by `Down` and `Up`, and the text
    /// typed, given back by `Up` from the first.
    suggestions: Option<td_alloc::BudgetVec<suggest::Suggestion>>,
    suggested: Option<usize>,
    suggestion_hint: Option<Cow<'static, str>>,
    window_blurred: bool,
    /// The address row has had the focus since it last named the page.
    address_held: bool,
    passkey: Option<passkey::Prompt>,
    pressed: Option<navigation::Hit>,
    menu: Option<menu::Menu>,
    switcher: Option<tab_tools::Switcher>,
    switcher_paste: bool,
    resume_failed: bool,
    checkpoint_at: u64,
    checkpoint_failed: bool,
    page_cache: Option<fetch::cache::Shared>,
    menu_key: bool,
    /// A held Return that dismissed an AI suggestion must not submit.
    draft_return: bool,
    typed: Option<td_alloc::BudgetString>,
    /// The folder row's text, and the bookmark it files (DESIGN.md §6,
    /// "Bookmarks").
    folders: EntryModel,
    filing: Option<u64>,
    /// A bookmarks file being chosen to import.
    importing: Option<Importing>,
    /// What the session's requests are blocked by, and the sites the
    /// person turned blocking off for (DESIGN.md, "Blocking").
    blocking: Blocking,
    /// Admission for window-side commands and handoffs. The render worker
    /// retains its root while a window operation can use a tighter child.
    window_budget: td_alloc::Budget,
    renderer: Renderer,
    workers: Arc<AtomicUsize>,
    /// The td-pdf-view processes `Ctrl+O` started that have not ended, and
    /// whether one refused its document, as their writer threads tell.
    viewers: BudgetShared<Viewers>,
    /// Until when the window looks for a viewer's refusal at
    /// `LINKS_WAIT_MS` (`VIEWER_WATCH_MS` after the last one started).
    viewer_watch: u64,
    /// Whether the input being handled came through the control seam, not
    /// from the person: `Ctrl+O`, which starts a program, refuses it.
    driven: bool,
    /// The subresource fetches out, every page's.
    slots: Slots,
    /// How long a page waits for its sheets.
    style_wait: Duration,
    /// The bytes of a page's pictures term.
    pictures_term: usize,
    /// The overlap steps one layout's fitted copies take (`FIT_WORK`).
    fit_work: u64,
    /// `PAGE_PAINT_WORK` as a page's pictures are made with, before any
    /// drawing can be posted to spend it.
    #[cfg(test)]
    paint_work: Option<u64>,
    /// How long a picture's fetch is given.
    picture_wait: Duration,
    /// How long each font's fetch is given: `FONT_WAIT`.
    font_wait: Duration,
    /// The most subresource slots its pictures take at once.
    picture_slots: usize,
    surface: Surface,
    focus: Focus,
    address: EntryModel,
    query: EntryModel,
    /// The encoding row's label, as typed.
    encodings: EntryModel,
    current: Current,
    back: Vec<Entry>,
    forward: Vec<Entry>,
    /// The window's tabs: the one shown is the state above, each other
    /// parked (DESIGN.md, "Tabs").
    tabs: Tabs<Parked>,
    /// How many tabs have been left, which dates a page kept.
    left: u64,
    /// The headroom kept for the tab shown before a parked tab's page
    /// (`KEEP_RESERVE`).
    keep_reserve: usize,
    /// The page and its title, kept while its reader view is shown in
    /// its place (DESIGN.md, "Reader view").
    reading: Option<(Current, String)>,
    loading: Option<Loading>,
    message: Option<Cow<'static, str>>,
    saving: Option<Saving>,
    downloads: menu::downloads::Downloads,
    home: Option<PathBuf>,
    pointer: Option<(i64, i64)>,
    hover: Option<usize>,
    /// An image in no link under the pointer, which a click opens.
    hover_image: Option<NodeId>,
    title: String,
    desktop: desktop::Snapshot,
    dark: bool,
    redraw: bool,
    quit: bool,
    show_keys: bool,
    /// The window's own prose metrics, for its body line.
    metrics: Metrics,
    serif: bool,
    zooms: zoom::Sites,
    zooms_aside: zoom::Sites,
    gesture: Pointer<Target>,
    clock: Clock,
    scratch: Scratch,
    /// The seam served on a control socket (`control`), when started
    /// with one.
    control: Option<Control<Payload>>,
    /// The file chooser a file input asks (`pick.rs`).
    picker: &'static dyn Picker,
    /// Chooser threads alive, a choice let go among them until it ends.
    choosers: BudgetShared<AtomicUsize>,
    /// Links the portal hands td-web (`links.rs`), when it takes them.
    links: Option<Receiver<String>>,
    /// A press the seam delivered and has not released: its moves are
    /// the drag's, as the window's are while its button is held.
    driven_press: bool,
}

impl Drop for App {
    /// The job the render thread runs is cancelled before the renderer
    /// joins it, so closing does not wait for a page no one will see.
    fn drop(&mut self) {
        self.end_loading();
        self.stop_task();
        self.stop_script();
        // Parked tabs' pages go on the render thread, as does a page
        // kept beside its reader view.
        self.evict_kept(usize::MAX);
        if let Some((page, _)) = self.reading.take() {
            self.let_go_current(page);
        }
        if let Some(relayout) = &self.current.relayout {
            relayout.cancel.store(true, Ordering::SeqCst);
        }
        if let Some(pictures) = &self.current.pictures {
            pictures.leave();
        }
        if let Some(fonts) = &self.current.fonts {
            fonts.leave();
        }
    }
}

struct Worker(Arc<AtomicUsize>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A navigation's fetch and its document, on its fetch thread. A
/// picture the root has no room for asks the window for room and, given
/// it, is tried once more. A page whose sheets are to be fetched waits
/// for them here (DESIGN.md §10, "Waiting").
fn arrive(
    sheets: &mut Sheets,
    renderer: &Renderer,
    url: Url,
    fragment: Option<String>,
    layout_for: impl FnOnce(&Url) -> Want,
    stopped: &Arc<AtomicBool>,
    told: &Told,
) -> Option<Arrival> {
    // A source the page shown holds, or a reader view written of it, is
    // made into its page with no fetch, in UTF-8, as its label says,
    // under the status its page was answered with.
    if let Some((body, status)) = sheets.held.take() {
        let want = layout_for(&url);
        let reading = (Some("text/html; charset=utf-8"), None, sheets.source, None);
        let budget = renderer.budget();
        return match renderer.navigated_as(
            budget,
            url,
            status,
            reading,
            body,
            want,
            document::Delivery::default(),
            stopped,
        )? {
            Ok(Made::Document(doc)) => Some((doc, fragment)),
            // Not reached: markup td-web wrote or holds, which names no
            // sheet to fetch and is no picture to make room for.
            Ok(Made::Styles(styling)) => {
                renderer.let_go(Dropped::Styling(styling));
                None
            }
            Err(retry) => Some((retry.refused(), fragment)),
        };
    }
    let fetcher = sheets.fetcher.as_ref();
    let gone = || stopped.load(Ordering::SeqCst);
    let post = sheets.post.as_ref().and_then(Posted::post);
    // Its hops are turned off by its first's site, so the key on the
    // notice of a redirect blocked lets the navigation through.
    let screen = Screen::navigation(&sheets.blocking, &sheets.tally, &url.destination.host);
    let mut navigation = fetch::Navigation::new(renderer.budget());
    let response = if let Some(job) = sheets.behind.take() {
        if gone() {
            return None;
        }
        job.receive(&gone)?.map(|(loaded, charge)| {
            navigation.charge = charge;
            loaded
        })
    } else if sheets.refresh {
        fetch::refresh(
            &screen,
            fetcher,
            &sheets.cookies,
            copy_url(renderer.budget(), &url)?,
            sheets.request.share(),
            &gone,
            &mut navigation,
        )
    } else {
        fetch::navigate_with_cache(
            &screen,
            fetcher,
            &sheets.cookies,
            (url.clone(), sheets.request.share()),
            &gone,
            post,
            (sheets.cache.take().as_ref(), &mut navigation),
        )
    };
    match response {
        Ok(mut loaded) => {
            let came = Instant::now();
            let want = layout_for(&loaded.url);
            let fragment = loaded.fragment.or(if loaded.inherit_fragment {
                fragment
            } else {
                None
            });
            let attachment = loaded.reply.attachment();
            let script = sheets
                .script
                .take()
                .filter(|_| attachment.is_none())
                .and_then(|permit| permit.admit(&loaded.url, &loaded.reply, renderer.budget()))
                .map(|mut grant| {
                    // Keep resubmission tied to the original entry, including
                    // the case of a redirect after a POST.
                    if sheets.post.is_none() && loaded.posted.is_none() {
                        grant.enable_history(renderer.budget(), fragment.as_deref());
                    }
                    grant
                });
            let content_type = loaded.reply.header("content-type").map(str::to_string);
            // Moved out, not copied: it names a saved file.
            let disposition = attachment
                .or_else(|| {
                    loaded
                        .reply
                        .headers
                        .iter()
                        .position(|(name, _)| name == "content-disposition")
                })
                .map(|at| loaded.reply.headers.swap_remove(at).1);
            // The name it would be saved under, for whether a reply served
            // as `application/octet-stream` is a PDF: no other type needs it.
            let octets = content_type.as_deref().is_some_and(|kind| {
                kind.split(';').next().is_some_and(|essence| {
                    essence
                        .trim()
                        .eq_ignore_ascii_case("application/octet-stream")
                })
            });
            let name = octets
                .then(|| save::name(renderer.budget(), disposition.as_deref(), &loaded.url).ok())
                .flatten();
            let made = renderer.navigated_as(
                renderer.budget(),
                loaded.url,
                loaded.reply.status,
                (
                    content_type.as_deref(),
                    sheets.encoding,
                    sheets.source,
                    script,
                ),
                loaded.reply.body,
                want,
                document::Delivery {
                    attachment: attachment.is_some(),
                    charge: navigation.charge,
                    name,
                },
                stopped,
            )?;
            let mut doc = match made {
                Ok(Made::Document(doc)) => doc,
                Ok(Made::Styles(styling)) => subresource::gather(
                    &sheets.blocking,
                    &sheets.tally,
                    &sheets.fetcher,
                    &sheets.cookies,
                    renderer,
                    &sheets.slots,
                    styling,
                    &told.styles,
                    came + sheets.wait,
                    stopped,
                )?,
                Err(retry) => {
                    // The window lets the page shown go before it answers.
                    let released = told.room.send(()).is_ok() && told.released.recv() == Ok(true);
                    if released {
                        renderer.retry(retry)?
                    } else {
                        retry.refused()
                    }
                }
            };
            doc.disposition = disposition;
            // A document with no URL, made of a failure, has no entry to
            // send again.
            doc.posted = loaded.posted.filter(|_| doc.url.is_some());
            doc.resume = loaded.resume;
            Some((doc, fragment))
        }
        // Stopped or overtaken: nothing is made, as for a page.
        Err(_) if gone() => None,
        Err(why) => {
            // A source's tab whose fetch failed is a source's still.
            let want = layout_for(&url);
            let mut buffer = [0; td_page::tree::MAX_OWN_TEXT];
            let guidance = if post.is_some() {
                "The form may already have reached the site. Check before sending it again.\nAlt+Left goes back."
            } else {
                "Check the address with Ctrl+L or try again with F5.\nAlt+Left goes back."
            };
            let reason = why.get(..why.floor_char_boundary(3500)).unwrap_or_default();
            let message = td_alloc::format_into(
                &mut buffer,
                format_args!("Could not load this page\n\n{reason}\n\n{guidance}"),
            )
            .unwrap_or(&why);
            let mut doc = renderer.error(Some(url), message, want);
            doc.source = sheets.source;
            Some((doc, fragment))
        }
    }
}

enum ShownAddress<'a> {
    Fetched(Url, Option<String>),
    Written(&'a str),
}

impl ShownAddress<'_> {
    fn pieces(&self) -> impl Iterator<Item = &str> + Clone {
        let (prefix, escaped) = match self {
            Self::Fetched(url, fragment) => {
                let hash = if fragment.is_some() { "#" } else { "" };
                (
                    [url.origin(), url.path_and_query(), hash],
                    fragment.as_deref().unwrap_or(""),
                )
            }
            Self::Written(text) => (["", "", ""], *text),
        };
        prefix.into_iter().chain(document::visible_parts(escaped))
    }
}

impl fmt::Display for ShownAddress<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.pieces().try_for_each(|part| f.write_str(part))
    }
}

fn copy_url(admission: &impl td_alloc::Reservations, url: &Url) -> Option<Url> {
    url.copy_with(|len| {
        let mut buffer = String::new();
        td_alloc::reserve_string_in(admission, &mut buffer, len).ok()?;
        Some(buffer)
    })
}

fn status_message(
    admission: &impl td_alloc::Reservations,
    detail: fmt::Arguments<'_>,
    fallback: &'static str,
) -> Cow<'static, str> {
    td_alloc::format_in(admission, detail).map_or(Cow::Borrowed(fallback), Cow::Owned)
}

/// The most characters of a URL the status row names a save by.
const MAX_SAVED_URL: usize = 60;
/// The least it is given of a narrow row.
const MIN_SAVED_URL: usize = 16;

mod saving;
use saving::saved;

impl App {
    pub fn new(
        fetcher: fetch::Shared,
        surface: Surface,
        fonts: Option<FontData>,
    ) -> Result<Self, String> {
        Self::with_renderer(fetcher, surface, Renderer::start(fonts)?)
    }

    fn with_renderer(
        fetcher: fetch::Shared,
        surface: Surface,
        renderer: Renderer,
    ) -> Result<Self, String> {
        let entry = |limit| EntryModel::new(limit).map_err(|why| format!("{why:?}"));
        let metrics = Metrics::from_data_in(renderer.fonts(), surface.scale, renderer.budget());
        let slots = Slots::new(renderer.budget()).map_err(|_| {
            td_alloc::string_in(renderer.budget(), "no memory for the subresource slots")
                .unwrap_or_default()
        })?;
        let scratch = Scratch::new_empty();
        let choosers =
            BudgetShared::new(renderer.budget(), AtomicUsize::new(0)).map_err(|_| String::new())?;
        let viewers = BudgetShared::new(renderer.budget(), Viewers::default()).map_err(|_| {
            td_alloc::string_in(renderer.budget(), "no memory for the viewer count")
                .unwrap_or_default()
        })?;
        let cookies = Cookies::for_window(usize::MAX, usize::MAX).map_err(|_| {
            td_alloc::string_in(renderer.budget(), "no memory for the cookie jar")
                .unwrap_or_default()
        })?;
        let private_terms = Budget::with_reservation_limit(cookies::TERM, usize::MAX)
            .and_then(|term| {
                Ok((
                    term,
                    Budget::with_reservation_limit(cookies::HEADERS, usize::MAX)?,
                ))
            })
            .map_err(|_| {
                td_alloc::string_in(renderer.budget(), "no memory for the cookie jar")
                    .unwrap_or_default()
            })?;
        // In-process tests block nothing unless they give their lists.
        let lists = if cfg!(test) {
            Lists::None
        } else {
            Lists::Pinned
        };
        let blocking = Blocking::new(lists, renderer.budget()).map_err(|_| {
            td_alloc::string_in(renderer.budget(), "no memory for blocking").unwrap_or_default()
        })?;
        let tabs = Tabs::new(renderer.budget()).map_err(|_| {
            td_alloc::string_in(renderer.budget(), "no memory for the tabs").unwrap_or_default()
        })?;
        Ok(Self {
            fetcher,
            cookies,
            profile: Err(Unkept::Absent),
            private: false,
            provider: search::Provider::default(),
            saved_provider: search::Provider::default(),
            // Unit fixtures opt in. The executable sets its policy before navigation.
            script: !cfg!(test),
            slow: false,
            script_sites: script_sites::Choices::default(),
            storage: storage::Window::default(),
            tab: None,
            cookies_aside: None,
            private_terms,
            suggestions: None,
            suggested: None,
            suggestion_hint: None,
            window_blurred: false,
            address_held: false,
            passkey: None,
            pressed: None,
            menu: None,
            switcher: None,
            switcher_paste: false,
            resume_failed: false,
            checkpoint_at: 0,
            checkpoint_failed: false,
            page_cache: None,
            menu_key: false,
            draft_return: false,
            typed: None,
            folders: entry(bookmarks::MAX_FOLDER)?,
            filing: None,
            importing: None,
            blocking,
            window_budget: renderer.budget().try_clone().map_err(|_| String::new())?,
            renderer,
            workers: Arc::new(AtomicUsize::new(0)),
            viewers,
            viewer_watch: 0,
            driven: false,
            slots,
            style_wait: subresource::STYLE_WAIT,
            picture_wait: pictures::PICTURE_WAIT,
            font_wait: fonts::FONT_WAIT,
            picture_slots: pictures::PICTURE_SLOTS,
            pictures_term: crate::memory::PICTURES,
            fit_work: pictures::FIT_WORK,
            #[cfg(test)]
            paint_work: None,
            surface,
            focus: Focus::Address,
            address: entry(MAX_ADDRESS)?,
            query: entry(MAX_QUERY)?,
            encodings: entry(MAX_LABEL)?,
            current: Current::new(Document::blank(), None),
            back: Vec::new(),
            forward: Vec::new(),
            tabs,
            left: 0,
            keep_reserve: KEEP_RESERVE,
            reading: None,
            loading: None,
            message: None,
            saving: None,
            downloads: menu::downloads::Downloads::default(),
            home: None,
            pointer: None,
            hover: None,
            hover_image: None,
            title: "td-web".into(),
            desktop: desktop::Snapshot::default(),
            dark: false,
            redraw: true,
            quit: false,
            show_keys: false,
            metrics,
            serif: false,
            zooms: zoom::Sites::default(),
            zooms_aside: zoom::Sites::default(),
            gesture: Pointer::new(MULTI_CLICK_MS),
            clock: Clock::new(),
            scratch,
            control: None,
            links: None,
            picker: &pick::NONE,
            choosers,
            driven_press: false,
        })
    }

    pub fn open(&mut self, address: &str) {
        self.go(address);
    }

    /// Keeps `opened` as the run's profile, the jar taking the cookies it
    /// kept (DESIGN.md §6, "Cookies"); the status row says once why there
    /// is none, or that a damaged one was set aside.
    fn keep_profile(&mut self, opened: Result<profile::Opened, Unkept>) {
        let shared = opened.and_then(|opened| {
            if opened.set_aside {
                self.message = Some(Cow::Borrowed(profile::SET_ASIDE_NOTICE));
            }
            BudgetShared::new(&self.window_budget, opened.profile).map_err(|_| Unkept::Memory)
        });
        self.profile = match shared {
            Ok(profile) => match profile.try_clone() {
                Ok(mirrored) => {
                    self.provider = search::Provider::read(&profile);
                    self.cookies.restore(mirrored);
                    Ok(profile)
                }
                Err(_) => Err(Unkept::Memory),
            },
            Err(unkept) => Err(unkept),
        };
        self.load_zoom();
        if let Err(unkept) = self.profile {
            self.message = Some(Cow::Borrowed(unkept.notice()));
        }
    }

    // Geometry.

    fn scale(&self) -> i64 {
        self.surface.scale.value() as i64
    }

    fn status(&self) -> Status {
        Status::new(self.surface)
    }

    /// The tab strip under the address row, while more than one tab is
    /// open.
    fn strip(&self) -> Option<Strip> {
        if self.tabs.len() < 2 {
            return None;
        }
        let y = i64::from(self.address_rect().height);
        Strip::new(self.surface, y, self.tabs.active(), self.tabs.len())
    }

    fn page_rect(&self) -> Rect {
        let top = match self.strip() {
            Some(strip) => strip.rect().y + i64::from(strip.rect().height),
            None => i64::from(self.address_rect().height),
        };
        let bottom = self.status().rect().y.max(top);
        Rect {
            x: 0,
            y: top,
            width: self.surface.width as u32,
            height: (bottom - top) as u32,
        }
    }

    /// Keep the projection of the displayed layout until a replacement
    /// arrives, even when another zoom level is already requested.
    fn pane(&self) -> Pane {
        let (scale, zoom) = self.current.laid().map_or_else(
            || (self.scale(), self.zoom_level()),
            |laid| (i64::from(laid.want.scale.max(1)), laid.want.zoom),
        );
        Pane {
            rect: self.page_rect(),
            inset: (CELL_WIDTH as f64 * zoom.density(scale)).round() as i64,
            scale,
            zoom,
            line: (f64::from(self.metrics.line().height.max(1)) * zoom.density(1)).round() as i64,
        }
    }

    fn body(&self) -> TextFamily {
        if self.serif {
            TextFamily::Serif
        } else {
            TextFamily::Sans
        }
    }

    /// What a page is laid for now: the pane less a cell's inset each
    /// side, never narrower than `MIN_WRAP_EMS` ems, in CSS px.
    fn want(&self) -> Want {
        Want {
            styles: self.current.styles,
            pictures: self.current.pictures.as_ref().map_or(0, Pictures::settled),
            ..Self::page_size(
                self.page_rect(),
                self.surface.scale,
                self.body(),
                self.zoom_level(),
                self.dark,
            )
        }
    }

    fn page_size(
        rect: Rect,
        scale: Scale,
        body: TextFamily,
        zoom: td_layout::viewport::Zoom,
        dark: bool,
    ) -> Want {
        let percent = scale.value() as i64 * i64::from(zoom.percent());
        let inset = (CELL_WIDTH as i64 * percent + 50) / 100;
        let width = i64::from(rect.width) - 2 * inset;
        let least = MIN_WRAP_EMS * i64::from(td_ui::prose::SIZE);
        Want {
            width: (width * 100 / percent).max(least) as f64,
            height: (i64::from(rect.height) * 100 / percent).max(1) as f64,
            zoom,
            scale: u8::try_from(scale.value()).unwrap_or(1),
            body,
            dark,
            styles: true,
            pictures: 0,
        }
    }

    fn follow_theme(&mut self, theme: &td_ui::theme::Theme) {
        let dark = theme.prefers_dark();
        if self.dark != dark {
            self.dark = dark;
            self.relayout();
        }
    }

    // Navigation.

    fn go(&mut self, typed: &str) {
        self.go_by(typed, Chooser::Person);
    }

    /// `go`, the address chosen by `by`.
    fn go_by(&mut self, typed: &str, by: Chooser) {
        self.menu = None;
        match td_url::address(typed) {
            Ok(reference) => self.follow(reference, by),
            Err(why) => self.message = Some(why.into()),
        }
    }

    /// Goes where `reference` names, as `by` chose it.
    fn follow(&mut self, reference: Reference, by: Chooser) {
        self.follow_as(reference, by, Motion::New);
    }

    fn follow_as(&mut self, reference: Reference, by: Chooser, motion: Motion) {
        match reference {
            Reference::Fetch { url, fragment } => {
                let shown = self.current.visible_url();
                let same = shown == Some(&url);
                if same && fragment.is_some() && self.loading.is_none() {
                    // A navigation too, if within the page: what waited
                    // on the person goes.
                    self.let_pending_go();
                    if let Some(name) = fragment.as_deref() {
                        if self.script_fragment(name) {
                            self.focus = Focus::Page;
                            return;
                        }
                    }
                    self.stop_task();
                    self.current.fragment = fragment;
                    self.show_fragment();
                    self.show_address();
                    self.focus = Focus::Page;
                } else {
                    let context = self.context_for(&url, by);
                    let motion = match (motion, by) {
                        (Motion::New, Chooser::Person) => Motion::Chosen,
                        _ => motion,
                    };
                    self.load(url, fragment, motion, None, context);
                }
            }
            Reference::Other { scheme } => {
                self.message = Some(status_message(
                    self.renderer.budget(),
                    format_args!(
                        "td-web does not open {} addresses",
                        document::visible(&scheme)
                    ),
                    "td-web does not open this address scheme",
                ));
            }
        }
    }

    /// How a navigation to `url` that `by` chose stands to its site.
    fn context_for(&self, url: &Url, by: Chooser) -> Context {
        // A page of td-web's own is no site of the target's.
        let shown = self.current.doc.url.as_ref();
        let led_by_its_site =
            by == Chooser::Page && shown.is_some_and(|page| cookies::same_site(page, url));
        if by == Chooser::Person || led_by_its_site {
            Context::SameSite
        } else {
            Context::CrossSiteNavigation
        }
    }

    // Tabs (DESIGN.md, "Tabs").

    /// The tab shown left: its navigation out stopped, what waited on the
    /// person let go, and its page let go too, or (`keep`) given back
    /// whole where it is a laid page or a picture shown with no
    /// navigation out, a relayout of it cancelled; its history and the
    /// entry of the page it shows or was going to given back.
    fn leave_tab(&mut self, keep: bool) -> Left {
        self.leave_reader();
        // A page whose relayout let its layout go is paper until that
        // comes: its entry keeps the relayout's top.
        let shown = match &self.current.doc.body {
            Body::Page(page) => page.laid.is_some(),
            Body::Picture(_) => true,
            Body::Blank | Body::Resources => false,
        };
        let keep = keep && shown && self.loading.is_none() && self.current.held.is_none();
        self.let_pending_go();
        // A navigation out: the page it goes to is the tab's, a new
        // page's as it would have arrived, the page shown going back.
        let going = self.loading.take().and_then(|loading| {
            let Loading {
                url,
                fragment,
                top,
                answer,
                stopped,
                motion,
                restores,
                posted,
                encoding,
                request,
                source,
                ..
            } = loading;
            stopped.cancel();
            if let Some(answer) = answer {
                self.renderer.let_go(Dropped::Arrival(answer));
            }
            let entry = Entry {
                url,
                fragment,
                top,
                // A body that carried files' bytes is let go, as its answer
                // would have let it go: never sent again.
                posted: posted.map(Posted::kept),
                encoding,
                context: request.context,
                resume: Some(request),
                source,
            };
            (motion == Motion::New || restores).then_some((motion == Motion::New, entry))
        });
        let shown = match self.current.held.take() {
            Some(held) => Some(held),
            None => self.leaving(),
        };
        let here = match going {
            Some((true, entry)) => {
                if let Some(shown) = shown {
                    push_bounded(&mut self.back, shown);
                }
                self.forward.clear();
                Some(entry)
            }
            Some((false, entry)) => Some(entry),
            None => shown,
        };
        self.stop_task();
        script::cancel_request(&self.current.doc);
        let mut old = std::mem::replace(&mut self.current, Current::new(Document::blank(), None));
        let page = if keep {
            // The render thread lays no parked page; shown again, it is
            // laid again for what that relayout was asked for.
            if let Some(relayout) = old.relayout.take() {
                self.cancel_relayout(relayout);
            }
            // A choice of files out is let go, its chooser told, as when
            // the page goes: a parked page takes no answer.
            old.picking = None;
            Some(old)
        } else {
            self.let_go_current(old);
            None
        };
        self.gesture.cancel();
        self.hover = None;
        self.hover_image = None;
        // The address row's suggestions and the folder row are the page
        // shown's, and so are the encoding row and the page's keys: the
        // next tab sets the focus, but a navigation it cannot start
        // leaves it where it was.
        self.let_suggestions_go();
        self.filing = None;
        if matches!(self.focus, Focus::Folder | Focus::Encoding) {
            self.focus = Focus::Page;
        }
        Left {
            back: std::mem::take(&mut self.back),
            forward: std::mem::take(&mut self.forward),
            here,
            page,
        }
    }

    /// What the tab shown is named by: its page's title, else its
    /// address, as the window's title has them.
    fn tab_name(&self) -> &str {
        self.title.strip_suffix(self.suffix()).unwrap_or("New tab")
    }

    /// What ends the window's title after a page's name: ` - td-web`, and
    /// ` (private)` while the window is private, as show_title has it.
    fn suffix(&self) -> &'static str {
        if self.private {
            " - td-web (private)"
        } else {
            " - td-web"
        }
    }

    /// The window's title with no page shown.
    fn blank_title(&self) -> String {
        td_alloc::string_in(&self.window_budget, self.suffix().trim_start_matches(" - "))
            .unwrap_or_default()
    }

    /// The tab shown parked, as `leave_tab` leaves it, its page kept
    /// (`keep`) where it may be, its history charged to the window's
    /// budget, a reader view shown or being made left for its page
    /// first; none when that budget refuses it, the tab then shown as it
    /// was but for its reader view, left or stopped all the same.
    fn park(&mut self, keep: bool) -> Option<Parked> {
        // A tab keeps its page's entry, not its reader view's, and the
        // page itself where a reader view of it was only being made.
        self.leave_reader();
        if self
            .loading
            .as_ref()
            .is_some_and(|loading| loading.motion == Motion::Reader)
        {
            self.end_loading();
        }
        let budget = &self.window_budget;
        let label = td_alloc::BudgetString::copy(budget, tab_label(self.tab_name())).ok()?;
        // A new page's navigation out puts the page shown on Back.
        let going_new = self
            .loading
            .as_ref()
            .is_some_and(|loading| loading.motion == Motion::New);
        if going_new {
            td_alloc::reserve_vec(budget, &mut self.back, 1).ok()?;
        }
        let shown = match &self.current.held {
            Some(held) => held.held_bytes(),
            None => {
                self.current.visible_url().map_or(0, |url| {
                    url.origin().len() + url.path_and_query().len() + url.destination.host.len()
                }) + self.current.fragment.as_ref().map_or(0, String::len)
            }
        };
        let going = self.loading.as_ref().map_or(0, |loading| {
            loading.url.origin().len()
                + loading.url.path_and_query().len()
                + loading.url.destination.host.len()
                + loading.fragment.as_ref().map_or(0, String::len)
        });
        let bytes = list_bytes(&self.back, self.back.capacity())
            + list_bytes(&self.forward, self.forward.capacity())
            + shown
            + going;
        let held = self.window_budget.charge(bytes).ok()?;
        let Left {
            back,
            forward,
            here,
            page,
        } = self.leave_tab(keep);
        self.left += 1;
        let kept = page.map(|page| Kept {
            page,
            title: std::mem::take(&mut self.title),
            left: self.left,
        });
        Some(Parked {
            behind: behind::Behind::Idle,
            tab: self.tab.take(),
            back,
            forward,
            here,
            label,
            _held: held,
            kept,
        })
    }

    /// `parked` shown: its page as it was left, where it was kept, laid
    /// again if the window changed meanwhile; else its history the
    /// window's, its entry loaded as a reload loads it, a form's answer
    /// sent again only once the person says so; a tab with no page has
    /// the address row.
    fn unpark(&mut self, mut parked: Parked) {
        if let Some(site) = parked
            .kept
            .as_ref()
            .and_then(|k| k.page.doc.script.as_ref()?.site.as_ref())
        {
            if site.resumable() {
                site.touch();
            } else if let Some(lost) = parked.kept.take() {
                self.let_go_current(lost.page);
            }
        }
        if let Some(kept) = parked.kept.take() {
            let here = self.restore(parked);
            let old = std::mem::replace(&mut self.current, kept.page);
            self.let_go_current(old);
            // A form's answer keeps its body for its entry.
            self.current.posted = here.and_then(|here| here.posted);
            self.title = kept.title;
            self.focus = Focus::Page;
            self.track_field();
            self.interaction_changed();
            self.relayout();
            self.show_address();
            self.refresh_hover();
            return;
        }
        let behind = std::mem::take(&mut parked.behind);
        match self.restore(parked) {
            // A form's answer whose files were not kept is never fetched:
            // its paper holds the entry, as its reload says.
            Some(entry) if entry.posted.as_ref().is_some_and(|p| p.body.is_none()) => {
                self.current.held = Some(entry);
                self.show_address();
                self.focus = Focus::Page;
                self.message = Some(Cow::Borrowed(unavailable_post(
                    self.current.held.as_ref().and_then(|e| e.posted.as_ref()),
                )));
            }
            Some(entry) if entry.posted.is_some() => {
                self.current.held = Some(entry);
                self.ask_resend(Motion::Reload);
            }
            Some(entry) => {
                let context = entry.context;
                let job = match behind {
                    behind::Behind::Running(job) => Some(job),
                    _ => None,
                };
                self.start(entry, Motion::Reload, true, context, None, job);
            }
            None => self.focus = Focus::Address,
        }
    }

    /// `parked`'s history and title made the window's; its entry given
    /// back.
    fn restore(&mut self, parked: Parked) -> Option<Entry> {
        let Parked {
            tab,
            back,
            forward,
            here,
            label,
            ..
        } = parked;
        self.tab = tab;
        self.back = back;
        self.forward = forward;
        let suffix = self.suffix();
        self.title = match &here {
            Some(_) => td_alloc::format_in(
                &self.window_budget,
                format_args!("{}{suffix}", label.as_str()),
            )
            .unwrap_or_default(),
            None => self.blank_title(),
        };
        self.show_address();
        self.redraw = true;
        here
    }

    /// `parked`, refused its place in the table, given back as it was
    /// left: its entry held on the paper, which `Ctrl+R` fetches.
    fn put_back(&mut self, parked: Parked) {
        if parked.kept.is_some() {
            // Its page kept is shown again, fetched by nothing.
            return self.unpark(parked);
        }
        self.current.held = self.restore(parked);
        self.show_address();
    }

    /// Parked tabs' kept pages let go on the render thread, the least
    /// recently left first: while more than `MAX_KEPT` keep one, or the
    /// root's headroom, counting what is let go, is under `reserve`;
    /// whether any was let go.
    fn evict_kept(&mut self, reserve: usize) -> bool {
        let root = self.renderer.budget();
        let mut headroom = root.limit().saturating_sub(root.used());
        if headroom < reserve {
            if let Some(cache) = &self.page_cache {
                cache.clear();
            }
            headroom = root.limit().saturating_sub(root.used());
        }
        let mut evicted = false;
        if headroom < reserve
            && self
                .tabs
                .iter()
                .flatten()
                .any(|tab| matches!(tab.behind, behind::Behind::Running(_)))
        {
            for tab in self.tabs.parked_mut() {
                tab.behind = behind::Behind::Idle;
            }
            self.redraw = true;
            headroom = root.limit().saturating_sub(root.used());
            evicted = true;
        }
        loop {
            let (mut count, mut least) = (0, None);
            for parked in self.tabs.parked_mut() {
                if let Some(kept) = &parked.kept {
                    count += 1;
                    least = Some(least.map_or(kept.left, |at: u64| at.min(kept.left)));
                }
            }
            let Some(least) = least else {
                return evicted;
            };
            if count <= MAX_KEPT && headroom >= reserve {
                return evicted;
            }
            let taken = self
                .tabs
                .parked_mut()
                .find_map(|parked| parked.kept.take_if(|kept| kept.left == least));
            let Some(kept) = taken else {
                return evicted;
            };
            headroom = headroom.saturating_add(held_by(&kept.page));
            self.redraw |= kept
                .page
                .pictures
                .as_ref()
                .is_some_and(|pictures| pictures.icon().is_some());
            self.let_go_current(kept.page);
            evicted = true;
        }
    }

    /// The closed tabs' pages let go: a tab opened again is fetched.
    fn let_go_closed(&mut self) {
        loop {
            let kept = self.tabs.closed_mut().find_map(|tab| tab.kept.take());
            let Some(kept) = kept else {
                return;
            };
            self.let_go_current(kept.page);
        }
    }

    /// The page laid again when the strip came or went, the pane's height
    /// with it.
    fn tabs_counted(&mut self, before: usize) {
        if (before > 1) != (self.tabs.len() > 1) {
            self.relayout();
        }
    }

    /// A tab opened and shown with no page, last, or (`beside`) after the
    /// tab shown and those opened from it, the tab shown parked; false
    /// when it cannot be.
    fn new_tab(&mut self, beside: bool) -> bool {
        if !self.tabs.room() {
            self.message = Some(Cow::Borrowed(TABS_FULL));
            return false;
        }
        let Some(parked) = self.park(true) else {
            self.message = Some(Cow::Borrowed(NO_ROOM_FOR_TAB));
            return false;
        };
        match self.tabs.open_shown(beside, parked) {
            Ok(()) => {
                self.evict_kept(self.keep_reserve);
                self.title = self.blank_title();
                self.show_address();
                self.focus = Focus::Address;
                let _ = self.address.act(Action::SelectAll);
                true
            }
            // Not reached: room was looked for.
            Err(parked) => {
                self.put_back(parked);
                false
            }
        }
    }

    /// `reference` opened in a tab after the one shown: behind it, with
    /// the GET queued, or (`shown`) at once, as a link whose
    /// `target` is `_blank` opens; its first fetch goes as the page that
    /// led to it stands to its site, or as the person's choice (`by`) from
    /// a list of td-web's own.
    fn open_tab(&mut self, reference: Reference, shown: bool, by: Chooser) {
        let Reference::Fetch { url, fragment } = reference else {
            // Another scheme: named, as following it names it.
            return self.follow(reference, by);
        };
        let context = self.context_for(&url, by);
        if shown {
            if self.new_tab(true) {
                self.load(url, fragment, Motion::New, None, context);
            }
            return;
        }
        if !self.tabs.room() {
            self.message = Some(Cow::Borrowed(TABS_FULL));
            return;
        }
        let entry = Entry {
            url,
            fragment,
            top: None,
            posted: None,
            encoding: None,
            context,
            resume: Some(context.into()),
            source: false,
        };
        let Some(mut parked) = Parked::from_entry(&self.window_budget, entry) else {
            self.message = Some(Cow::Borrowed(NO_ROOM_FOR_TAB));
            return;
        };
        parked.behind = behind::Behind::Queued;
        let before = self.tabs.len();
        self.message = Some(Cow::Borrowed(match self.tabs.open_behind(parked) {
            Ok(()) => "opened in a tab behind; Ctrl+Tab shows it",
            Err(_) => TABS_FULL,
        }));
        self.tabs_counted(before);
    }

    /// Tab `to` shown, the one shown parked.
    fn show_tab(&mut self, to: usize) {
        if to == self.tabs.active() || to >= self.tabs.len() {
            return;
        }
        let Some(parked) = self.park(true) else {
            self.message = Some(Cow::Borrowed(NO_ROOM_FOR_TAB));
            return;
        };
        match self.tabs.show(to, parked) {
            Ok(tab) => self.unpark(tab),
            // Not reached: the tab and its room were looked for.
            Err(tab) => self.put_back(tab),
        }
        self.evict_kept(self.keep_reserve);
    }

    /// The tab shown closed, kept to open again where the budget keeps
    /// it, and the next shown; the window with its last tab.
    fn close_tab(&mut self) {
        self.tab = None;
        if self.tabs.len() <= 1 {
            self.storage.clear(&self.renderer);
            self.quit = true;
            return;
        }
        self.storage.sweep(&self.renderer);
        let kept = self.park(false);
        if kept.is_none() {
            drop(self.leave_tab(false));
        }
        let before = self.tabs.len();
        if let Some(next) = self.tabs.close(kept) {
            self.unpark(next);
        }
        self.tabs_counted(before);
    }

    /// Tab `at` closed: the one shown as `Ctrl+W` closes it, another
    /// behind it.
    fn close_tab_at(&mut self, at: usize) {
        if at == self.tabs.active() {
            return self.close_tab();
        }
        let before = self.tabs.len();
        if self.tabs.close_behind(at) {
            for closed in self.tabs.closed_mut() {
                closed.behind = behind::Behind::Idle;
                closed.tab = None;
            }
            self.storage.sweep(&self.renderer);
        }
        // A closed tab keeps no page.
        self.let_go_closed();
        self.tabs_counted(before);
    }

    /// The last tab closed opened again in its place and shown.
    fn reopen_tab(&mut self) {
        if !self.tabs.can_reopen() {
            self.message = Some(Cow::Borrowed(if self.tabs.room() {
                "no closed tab to open again"
            } else {
                TABS_FULL
            }));
            return;
        }
        let Some(parked) = self.park(true) else {
            self.message = Some(Cow::Borrowed(NO_ROOM_FOR_TAB));
            return;
        };
        match self.tabs.reopen(parked) {
            Ok(tab) => self.unpark(tab),
            // Not reached: a closed tab and room were looked for.
            Err(tab) => self.put_back(tab),
        }
        self.evict_kept(self.keep_reserve);
    }

    /// A tab key: `Ctrl+T`, `Ctrl+W`, `Ctrl+Tab`, `Ctrl+Shift+Tab`,
    /// `Ctrl+1` to `Ctrl+8`, `Ctrl+9` (the last) and `Ctrl+Shift+T`.
    /// False for any other chord.
    fn tab_key(&mut self, chord: &str) -> bool {
        let (count, active) = (self.tabs.len(), self.tabs.active());
        match chord {
            "C-t" => {
                self.new_tab(false);
            }
            "C-S-a" => self.search_tabs(),
            "C-M-h" => self.search_library(tab_tools::Collection::History),
            "C-M-b" => self.search_library(tab_tools::Collection::Bookmarks),
            "C-M-d" => self.duplicate_tab(),
            "C-M-p" => self.toggle_pin(),
            "C-w" => self.close_tab(),
            "C-Tab" => self.show_tab((active + 1) % count.max(1)),
            "C-S-Tab" => self.show_tab((active + count.max(1) - 1) % count.max(1)),
            "C-9" => self.show_tab(count.saturating_sub(1)),
            "C-S-t" => self.reopen_tab(),
            _ => {
                let Some(digit) = chord
                    .strip_prefix("C-")
                    .and_then(|n| n.parse::<usize>().ok())
                    .filter(|n| (1..=8).contains(n) && chord.len() == 3)
                else {
                    return false;
                };
                self.show_tab(digit - 1);
            }
        }
        true
    }

    /// The decoded source the page shown holds, with the status its page
    /// was answered with, or why there is none to show (DESIGN.md,
    /// "Source" under Window and keys).
    fn held_source(&self) -> Result<(&Url, &str, u16), &'static str> {
        let doc = &self.current.doc;
        if doc.source {
            return Err("this is a page's source already");
        }
        if self.reading.is_some() {
            return Err("a reader view shows no source; Ctrl+Alt+R shows the page");
        }
        if self.loading.is_some() {
            return Err("no source while the page loads; Escape stops it");
        }
        // Its tab, shown again or reloaded, would fetch it by GET.
        if doc.posted.is_some() {
            return Err("no source to show: a form's answer is not fetched again");
        }
        match (&doc.body, &doc.url) {
            (Body::Page(page), Some(url)) => match (&page.markup, page.tree.source()) {
                (Some(markup), _) => Ok((url, markup.as_str(), doc.status)),
                (None, Source::Text) => Err("no source to show: a text page shows its text whole"),
                (None, _) if doc.holds() => {
                    Err("no source to show: td-web shows the source of HTML and text alone")
                }
                (None, _) => Err("no source to show: this page is td-web's own"),
            },
            (Body::Picture(_), _) => Err("no source to show: td-web keeps no source of a picture"),
            (Body::Resources, _) => Err("no source to show: the page was refused for memory"),
            _ if self.current.held.is_some() => {
                Err("no source to show: the page was let go for room; Ctrl+R loads it again")
            }
            _ => Err("no source to show: no page from the web is shown"),
        }
    }

    /// The page shown's source in a new tab after it, shown (DESIGN.md,
    /// "Source" under Window and keys): its decoded markup as the page
    /// holds it, laid as a text page under the status its page was
    /// answered with, nothing fetched; where it holds none, the status
    /// row says why.
    fn view_source(&mut self) {
        let budget = &self.window_budget;
        let held = self.held_source().and_then(|(url, markup, status)| {
            let url = copy_url(budget, url);
            let body = td_alloc::copy_vec(budget, markup.as_bytes()).ok();
            url.zip(body.map(|body| (body, status)))
                .ok_or("no source to show: no memory for it")
        });
        let (url, body) = match held {
            Ok(held) => held,
            Err(why) => {
                self.message = Some(Cow::Borrowed(why));
                return;
            }
        };
        if self.workers.load(Ordering::SeqCst) >= MAX_WORKERS {
            self.message = Some(Cow::Borrowed(
                "earlier pages are still loading; try again shortly",
            ));
            return;
        }
        // Fetched again, it is decoded in the encoding the person chose
        // for the page, if they did.
        let encoding = self.current.encoding;
        let resume = self.current.doc.resume.as_ref().map(fetch::Resent::share);
        if !self.new_tab(true) {
            return;
        }
        let entry = Entry {
            url,
            fragment: None,
            top: None,
            posted: None,
            encoding,
            context: Context::SameSite,
            resume,
            source: true,
        };
        // Stopped or refused, the paper holds it, which a reload fetches.
        self.start(
            entry,
            Motion::New,
            true,
            Context::SameSite,
            Some(body),
            None,
        );
    }

    /// The page shown's reader view in its place, the page kept beside
    /// it; or, shown, the page again as it was left (DESIGN.md,
    /// "Reader view"). A reader view being made is stopped.
    fn toggle_reader(&mut self) {
        if self.reading.is_some() {
            return self.leave_reader();
        }
        if let Some(loading) = &self.loading {
            if loading.motion == Motion::Reader {
                self.stop();
            } else {
                self.message = Some(Cow::Borrowed(
                    "no reader view while the page loads; Escape stops it",
                ));
            }
            return;
        }
        // Its answer is the page's, which the reader view would hide.
        if self.current.picking.is_some() {
            self.message = Some(Cow::Borrowed(
                "no reader view while files are chosen; Escape lets the choice go",
            ));
            return;
        }
        let doc = &self.current.doc;
        let page = match (&doc.body, &doc.url) {
            _ if doc.source => Err("a page's source has no reader view"),
            (Body::Page(page), Some(_)) => match page.tree.source() {
                Source::Markup => Ok(page),
                Source::Text => Err("a text page has no reader view: it is its text"),
                Source::Own => Err("td-web's own page has no reader view"),
            },
            (Body::Picture(_), _) => Err("a picture has no reader view"),
            _ => Err("no page from the web to read"),
        };
        let budget = &self.window_budget;
        let written = page.and_then(|page| {
            let base = self.base().ok_or("no page from the web to read")?;
            let reader = crate::reader::markup(&page.tree, &base, budget, MAX_MARKUP)
                .map_err(|_| "no reader view: no memory for it")?;
            let url = self
                .current
                .visible_url()
                .and_then(|url| copy_url(budget, url));
            let body = td_alloc::copy_vec(budget, reader.as_bytes()).ok();
            url.zip(body).ok_or("no reader view: no memory for it")
        });
        let (url, body) = match written {
            Ok(written) => written,
            Err(why) => {
                self.message = Some(Cow::Borrowed(why));
                return;
            }
        };
        // Under the page's status, as the status row says of the page.
        let body = (body, self.current.doc.status);
        let entry = Entry {
            url,
            fragment: None,
            top: None,
            posted: None,
            encoding: None,
            context: Context::SameSite,
            resume: None,
            source: false,
        };
        self.start(
            entry,
            Motion::Reader,
            false,
            Context::SameSite,
            Some(body),
            None,
        );
    }

    /// The page kept beside its reader view shown again as it was left,
    /// at its place, laid again if the window changed meanwhile; the
    /// reader view let go on the render thread.
    fn leave_reader(&mut self) {
        let Some((page, title)) = self.reading.take() else {
            return;
        };
        let reader = std::mem::replace(&mut self.current, page);
        self.let_go_current(reader);
        self.title = title;
        self.gesture.cancel();
        self.hover = None;
        self.hover_image = None;
        self.relayout();
        self.show_address();
        self.refresh_hover();
        self.redraw = true;
    }

    /// Scrolls to the element the fragment names, else the top.
    fn show_fragment(&mut self) -> bool {
        self.apply_fragment(true)
    }

    fn apply_fragment(&mut self, reveal: bool) -> bool {
        let pane = self.pane();
        let current = &mut self.current;
        let fragment = &current.fragment;
        let Some(laid) = current.doc.page().and_then(|p| p.laid.as_ref()) else {
            if reveal && current.doc.page().is_some() {
                current.reveal_target = true;
                current.restore_target = None;
            }
            return false;
        };
        let target = fragment.as_deref().and_then(|name| {
            laid.tree().target(name).or_else(|| {
                if name.len() > td_url::MAX_URL || !name.contains('%') {
                    return None;
                }
                let bytes = save::fragment_bytes(&self.window_budget, name.as_bytes()).ok()??;
                laid.tree().target(std::str::from_utf8(&bytes).ok()?)
            })
        });
        let mut restyle = false;
        if reveal {
            current.restore_target = None;
        }
        if laid.styled().uses_target() {
            if let Some(page) = current.doc.page() {
                let tree = current.pending_style.as_ref().unwrap_or(&page.tree);
                let mut state = tree.interaction();
                if state.target != target {
                    state.target = target;
                    if let Ok(next) = tree.interacting(state, &page.budget) {
                        if let Some(running) = &current.relayout {
                            running.cancel.store(true, Ordering::SeqCst);
                        }
                        restyle = true;
                        current.pending_style = Some(next);
                    }
                }
            }
        }
        if reveal {
            current.reveal_target = laid.styled().uses_target()
                && laid.tree().interaction().target != target
                && current
                    .pending_style
                    .as_ref()
                    .is_some_and(|next| next.interaction().target == target);
        }
        if !reveal {
            if restyle {
                self.relayout();
            }
            return target.is_some();
        }
        let margin = target.map_or(0.0, |node| laid.styled().scroll_margin_top(node));
        let found = match target.and_then(|node| view::target_place(laid, node)) {
            Some(place) => {
                let at = text::line_of(laid, place);
                current.view.home();
                // A fixed box's line is shown however the page is
                // scrolled: the page is not scrolled to it.
                if let Some(line) = laid.lines().get(at).filter(|l| !text::pinned(laid, l)) {
                    current.view.y = ((line.y - margin) * pane.density()).floor() as i64;
                }
                current.view.clamp(laid, &pane);
                true
            }
            None => {
                current.view.home();
                false
            }
        };
        if restyle {
            self.relayout();
        }
        found
    }

    /// Navigates to `url`, its first hop as `context` stands it to the
    /// site that led to it.
    fn load(
        &mut self,
        url: Url,
        fragment: Option<String>,
        motion: Motion,
        top: Option<Anchor>,
        context: Context,
    ) {
        let entry = Entry {
            url,
            fragment,
            top,
            posted: None,
            encoding: None,
            context,
            resume: Some(context.into()),
            source: false,
        };
        self.load_restoring(entry, motion, false, context);
    }

    /// `load`; with `restores`, `entry` is the page let go for a picture's
    /// room, held again if this navigation does not start.
    fn load_restoring(&mut self, entry: Entry, motion: Motion, restores: bool, context: Context) {
        self.start(entry, motion, restores, context, None, None);
    }

    /// `load_restoring`, a source the page shown holds (`held`) made into
    /// the page with no fetch.
    fn start(
        &mut self,
        entry: Entry,
        motion: Motion,
        restores: bool,
        context: Context,
        held: Option<(Vec<u8>, u16)>,
        behind: Option<behind::Job>,
    ) {
        let forms = if motion == Motion::Form {
            self.form_rules()
        } else {
            let sent = entry.posted.as_ref().map(|p| &p.resent);
            [entry.resume.as_ref(), sent]
                .into_iter()
                .flatten()
                .find_map(|r| r.forms())
        };
        let chosen = matches!(
            motion,
            Motion::Chosen | Motion::Back | Motion::Forward | Motion::Reload
        );
        let motion = if matches!(motion, Motion::Form | Motion::Chosen) {
            Motion::New
        } else {
            motion
        };
        // The page it makes may want the room a parked tab's page holds.
        self.stop_task();
        self.evict_kept(self.keep_reserve);
        // A navigation leaves a reader view for its page, so its entry is
        // the page's.
        if motion != Motion::Reader {
            self.leave_reader();
        }
        // A navigation begun, whoever asked it, lets what waited on the
        // person go, its prompt with it.
        self.let_pending_go();
        let Entry {
            url,
            fragment,
            top,
            posted,
            encoding,
            context: _,
            resume,
            source,
        } = entry;
        let request = fetch::Resent {
            forms,
            context,
            public: (restores || motion == Motion::Refresh)
                && resume.as_ref().is_some_and(|r| r.public),
            tainted: false,
        };
        let refused = |app: &mut Self, url: Url, fragment: Option<String>, top, posted| {
            if restores {
                app.current.held = Some(Entry {
                    url,
                    fragment,
                    top,
                    posted,
                    encoding,
                    context,
                    resume,
                    source,
                });
            }
        };
        if self.workers.load(Ordering::SeqCst) >= MAX_WORKERS {
            self.message = Some("earlier pages are still loading; try again shortly".into());
            refused(self, url, fragment, top, posted);
            return;
        }
        if posted.is_some() || behind.is_some() {
            fetch::cache::Cache::retire(&mut self.page_cache);
        }
        let cache = if motion != Motion::Refresh
            && !self.private
            && posted.is_none()
            && behind.is_none()
            && held.is_none()
            && !source
        {
            if self.page_cache.is_none() {
                self.page_cache = fetch::cache::Cache::new(self.renderer.budget());
            }
            self.page_cache.as_ref().and_then(|cache| {
                fetch::cache::Access::new(cache, matches!(motion, Motion::Back | Motion::Forward))
            })
        } else {
            None
        };
        let budget = &self.window_budget;
        let prepare = || {
            let renderer = self.renderer.try_clone().ok()?;
            let tally = match &behind {
                Some(job) => job.tally()?,
                None => Tally::new(budget).ok()?,
            };
            let sheets = Sheets {
                refresh: motion == Motion::Refresh,
                cache,
                behind,
                script: None,
                fetcher: Arc::clone(&self.fetcher),
                cookies: self.cookies.try_clone().ok()?,
                blocking: self.blocking.try_clone().ok()?,
                tally: tally.try_clone().ok()?,
                request: request.share(),
                slots: self.slots.try_clone().ok()?,
                wait: self.style_wait,
                encoding,
                post: match &posted {
                    Some(posted) => Some(posted.try_share()?),
                    None => None,
                },
                source,
                held,
            };
            let target = copy_url(budget, &url)?;
            let named = fragment
                .as_deref()
                .map(|name| td_alloc::string_in(budget, name))
                .transpose()
                .ok()?;
            Some((renderer, sheets, target, named, tally))
        };
        let Some((renderer, mut sheets, target, named, tally)) = prepare() else {
            self.message = Some(Cow::Borrowed(
                "the page could not be started: memory exhausted",
            ));
            refused(self, url, fragment, top, posted);
            return;
        };
        let mut activity = None;
        if self.script && sheets.held.is_none() && !source && encoding.is_none() {
            sheets.script = self
                .storage
                .grant(
                    self.renderer.budget(),
                    &mut self.tab,
                    &sheets.cookies,
                    self.clock.epoch,
                )
                .and_then(|mut grant| {
                    grant.tally = Some(tally.try_clone().ok()?);
                    let watch = grant.activity.try_clone().ok()?;
                    let permit = self.script_sites.permit(grant)?;
                    activity = Some(watch);
                    Some(permit)
                });
        }
        let (send, answer) = mpsc::channel();
        let (asked, room) = mpsc::channel();
        let (released, given) = mpsc::channel();
        let (styling, styles) = mpsc::channel();
        let channels = Told {
            send,
            room: asked,
            released: given,
            styles: styling,
        };
        let stopped = Stopped(
            Arc::new(AtomicBool::new(false)),
            sheets.behind.as_mut().and_then(|job| job.stop.take()),
        );
        let told = Arc::clone(&stopped.0);
        // Choose zoom only once the final origin is known, before a
        // redirected page can measure its viewport during script startup.
        let zooms = self.zooms;
        let (rect, scale, body) = (self.page_rect(), self.surface.scale, self.body());
        let dark = self.dark;
        let layout_for =
            move |url: &Url| Self::page_size(rect, scale, body, zooms.get(Some(url)), dark);
        self.workers.fetch_add(1, Ordering::SeqCst);
        let worker = Worker(Arc::clone(&self.workers));
        let spawned = subresource::fetch_thread(budget, "td-web fetch").spawn(move || {
            let _worker = worker;
            let (mut sheets, renderer, told, channels) = (sheets, renderer, told, channels);
            let arrival = arrive(
                &mut sheets,
                &renderer,
                target,
                named,
                layout_for,
                &told,
                &channels,
            );
            // Release the navigation's jar and profile before publishing
            // completion or returning the worker slot.
            drop(sheets);
            // An answer the window no longer takes is let go on the
            // render thread.
            if let Err(mpsc::SendError(Some((doc, _)))) = channels.send.send(arrival) {
                renderer.let_go(Dropped::Document(doc));
            }
        });
        if let Err(why) = spawned {
            self.message = Some(status_message(
                budget,
                format_args!("the page could not be fetched: {why}"),
                "the page could not be fetched",
            ));
            refused(self, url, fragment, top, posted);
            return;
        }
        self.end_loading();
        script::cancel_request(&self.current.doc);
        self.loading = Some(Loading {
            activity,
            url,
            fragment,
            motion,
            top,
            answer: Some(answer),
            stopped,
            room,
            released,
            owed: None,
            restores,
            styles,
            styling: false,
            posted,
            encoding,
            request,
            source,
            tally,
            named: chosen,
        });
        // The navigation's page is made before the page shown is laid
        // again: a running relayout is cancelled, so the render thread
        // takes the reply next, and runs again once no navigation is out.
        // One that let the layout go runs on: the page is never left
        // unlaid while the navigation is out.
        let shown = self.current.laid().is_some();
        if let Some(relayout) = self.current.relayout.as_ref().filter(|_| shown) {
            relayout.cancel.store(true, Ordering::SeqCst);
            self.current.relay_after = true;
        }
        self.focus = Focus::Page;
        self.show_address();
    }

    fn settle(&mut self) {
        // The person may have started editing while a refresh was out.
        if self
            .loading
            .as_ref()
            .is_some_and(|l| l.motion == Motion::Refresh)
            && self.current.held.is_none()
            && self.refresh_busy()
        {
            self.end_loading();
            self.arm_refresh();
            return;
        }
        if self
            .loading
            .as_ref()
            .is_some_and(|loading| loading.room.try_recv().is_ok())
        {
            self.make_room();
        }
        if let Some(loading) = &mut self.loading {
            if loading.styles.try_recv().is_ok() {
                loading.styling = true;
            }
        }
        self.answer_room();
        let Some(loading) = &self.loading else {
            return;
        };
        let Some(answer) = &loading.answer else {
            return;
        };
        let (mut doc, fragment) = match answer.try_recv() {
            Ok(Some(arrival)) => arrival,
            Err(TryRecvError::Empty) => return,
            Ok(None) | Err(TryRecvError::Disconnected) => (
                self.renderer.error(
                    Some(loading.url.clone()),
                    "the fetch ended without an answer",
                    // A page of its own, before any picture of it.
                    Want {
                        pictures: 0,
                        ..self.want()
                    },
                ),
                loading.fragment.clone(),
            ),
        };
        let Some(loading) = self.loading.take() else {
            return;
        };
        // A reader view is made beside the page, which stays, and moves
        // no history.
        let reader = loading.motion == Motion::Reader;
        // The fetch-error page has the initial URL. Keep it through an
        // offline restart, without ever turning a failed POST into a GET.
        // A failed local POST can be retried as a GET. Keep the redirect
        // rule even though no body is retained on the error page.
        if !reader
            && doc.resume.is_none()
            && (loading.posted.is_none()
                || (doc.posted.is_none() && loading.request.forms.is_some()))
        {
            doc.resume = Some(loading.request);
        }
        let here = if reader {
            None
        } else {
            match self.current.held.take() {
                Some(held) => Some(held),
                None => self.leaving(),
            }
        };
        match loading.motion {
            Motion::New | Motion::Chosen | Motion::Form => {
                if let Some(here) = here {
                    push_bounded(&mut self.back, here);
                }
                self.forward.clear();
            }
            Motion::Back => {
                self.back.pop();
                if let Some(here) = here {
                    push_bounded(&mut self.forward, here);
                }
            }
            Motion::Forward => {
                self.forward.pop();
                if let Some(here) = here {
                    push_bounded(&mut self.back, here);
                }
            }
            Motion::Reload | Motion::Refresh | Motion::Reader => {}
        }
        let posted = loading.posted;
        self.install(doc, fragment, loading.top, reader);
        if !reader && !loading.source && self.current.doc.posted.is_none() {
            self.arm_refresh();
        }
        // Neither reading nor following live output is a new visit.
        if !reader && loading.motion != Motion::Refresh {
            self.remember_visit();
        }
        // The encoding the person chose stays with the page it decoded.
        self.current.encoding = loading.encoding;
        self.current.tally = Some(loading.tally);
        // The answer to a POST keeps its form's body for its entry, with
        // how the POST that answered went; one a redirect made a GET's
        // does not.
        if let Some(resent) = &self.current.doc.posted {
            // Release file and passkey bodies after this navigation.
            self.current.posted = posted.map(|posted| {
                Posted {
                    once: posted.once,
                    body: posted.body,
                    resent: resent.share(),
                }
                .kept()
            });
        }
    }

    /// A navigated picture asks for room: the page or picture shown is
    /// let go on the render thread, the pane showing paper, before the
    /// fetch is told to try the picture once more.
    fn make_room(&mut self) {
        // The parked tabs' pages go, all of them, with the page shown.
        let evicted = self.evict_kept(usize::MAX);
        let shown = matches!(self.current.doc.body, Body::Page(_) | Body::Picture(_));
        if shown {
            let here = self.leaving();
            self.let_pending_go();
            let old = std::mem::replace(&mut self.current, Current::new(Document::blank(), None));
            self.let_go_current(old);
            self.current.held = here;
            self.gesture.cancel();
            self.hover = None;
            self.hover_image = None;
            self.redraw = true;
        }
        if let Some(loading) = &mut self.loading {
            loading.owed = Some(shown || evicted);
        }
        // With no page shown the row names what loads.
        if shown && self.focus != Focus::Address {
            self.show_address();
        }
        self.answer_room();
    }

    /// Answers a picture's ask for room once what was let go for it has
    /// left the window for the render thread's lane, so the picture is
    /// made again behind its drop (DESIGN.md §10, "Memory").
    fn answer_room(&mut self) {
        self.renderer.release();
        let Some(loading) = &mut self.loading else {
            return;
        };
        let Some(shown) = loading.owed else {
            return;
        };
        let mut shown = shown;
        if shown && self.renderer.holding() {
            // A render thread lost and not started again takes nothing:
            // the picture is refused rather than waiting on it.
            if !self.renderer.lost() {
                return;
            }
            shown = false;
        }
        loading.owed = None;
        let _ = loading.released.send(shown);
    }

    /// The window's title: the document's `<title>`, else its URL, then
    /// ` - td-web`, and ` (private)` while the window is private.
    fn show_title(&mut self) {
        let private = if self.private { " (private)" } else { "" };
        let doc = &self.current.doc;
        self.title = match (&doc.title, self.current.visible_url()) {
            (_, Some(url)) if doc.source => td_alloc::format_in(
                &self.window_budget,
                format_args!(
                    "source of {}{} - td-web{private}",
                    url.origin(),
                    url.path_and_query()
                ),
            )
            .unwrap_or_default(),
            (Some(title), _) => format!("{title} - td-web{private}"),
            (None, Some(url)) => format!("{} - td-web{private}", url.text()),
            (None, None) if self.private => "td-web (private)".into(),
            (None, None) => "td-web".into(),
        };
    }

    /// `doc` shown in place of the page shown, which is let go, or, as a
    /// reader view's (`beside`), kept with its title to be shown again.
    fn install(
        &mut self,
        doc: Document,
        fragment: Option<String>,
        top: Option<Anchor>,
        beside: bool,
    ) {
        self.menu = None;
        // A press on the page before it is not on this one.
        self.gesture.cancel();
        self.hover = None;
        self.hover_image = None;
        self.let_pending_go();
        let start = doc
            .script
            .as_ref()
            .and_then(|s| s.history.as_ref())
            .map(|h| &h.position);
        let state_edit = start.is_some_and(|p| {
            p.current.revision != 0
                && !p.current.fragment_entry
                && p.fragment.as_deref()
                    != fragment
                        .as_deref()
                        .and_then(|name| {
                            td_js_web::escaped_fragment(name, self.renderer.budget())
                                .ok()
                                .flatten()
                        })
                        .as_deref()
        });
        if start.is_some_and(|p| p.current.pushes > 0) {
            self.forward.clear();
        }
        if let Some(site) = doc.script.as_ref().and_then(|s| s.site.as_ref()) {
            site.touch();
        }
        let old = std::mem::replace(&mut self.current, Current::new(doc, fragment));
        if beside {
            if let Some((page, _)) = self.reading.take() {
                self.let_go_current(page);
            }
            self.reading = Some((old, std::mem::take(&mut self.title)));
        } else {
            // The page let go is dropped on the render thread.
            self.let_go_current(old);
        }
        self.show_title();
        let pane = self.pane();
        // The anchor is used only where the same bytes gave the same tree.
        let revived = match (top, self.current.laid()) {
            (Some(anchor), Some(laid)) => {
                text::revive(laid, anchor.place).map(|place| Anchor { place, ..anchor })
            }
            _ => None,
        };
        match revived {
            Some(anchor) => {
                if let Some(laid) = self.current.laid() {
                    let laid = laid.try_clone();
                    if let Ok(laid) = laid {
                        self.current.view.restore(&laid, &pane, anchor);
                    }
                }
                self.apply_fragment(false);
                if self.current.pending_style.is_some() {
                    self.current.restore_target = Some((anchor, self.current.view.y));
                }
            }
            None if state_edit => {}
            None => {
                self.show_fragment();
            }
        }
        self.start_pictures();
        self.relayout();
        self.show_address();
        // A pointer left still over where the page arrived.
        self.refresh_hover();
    }

    /// The pictures of the page just shown, to be fetched as slots free:
    /// a markup page's, laid with its own sheets or the user agent's, each
    /// `srcset` candidate chosen here for the environment the page is
    /// laid for now, and again by `rechoose` for another (DESIGN.md §10,
    /// "Subresources").
    fn start_pictures(&mut self) {
        let Some(url) = self.current.doc.url.as_ref() else {
            return;
        };
        let Some(page) = self.current.doc.page() else {
            return;
        };
        if page.tree.source() != Source::Markup || page.rung == Rung::Text {
            return;
        }
        let want = self.want();
        let environment = want.environment();
        // Background pictures only where the page's styles name a URL.
        let access = if let Some(script) = &self.current.doc.script {
            let Some(access) = script
                .images
                .as_ref()
                .and_then(crate::subresource::assets::Limit::revision)
            else {
                return;
            };
            Some(access)
        } else {
            None
        };
        let backgrounds =
            access.is_none() && td_page::sheets::names_url(&page.tree, page.sheets.as_deref());
        // Refused for memory, the pictures keep their placeholders.
        if let Ok(pictures) = Pictures::new_with(
            &page.tree,
            url,
            &page.budget,
            self.pictures_term,
            self.fit_work,
            &environment,
            backgrounds,
            access,
        ) {
            self.current.pictures = pictures;
        }
        #[cfg(test)]
        if let (Some(work), Some(pictures)) = (self.paint_work, &self.current.pictures) {
            pictures.give_paint(work);
        }
        self.gather_backgrounds();
    }

    /// The background pictures the layout shown names, wanted (DESIGN.md
    /// §10, "Background pictures").
    fn gather_backgrounds(&mut self) {
        if self.current.doc.script.is_some() {
            return;
        }
        let base = self.base();
        let (Some(pictures), Some(page), Some(base)) = (
            self.current.pictures.as_mut(),
            self.current.doc.page(),
            base,
        ) else {
            return;
        };
        if let Some(laid) = page.laid.as_ref() {
            pictures.gather(laid, page.sheets.as_deref(), &base);
        }
    }

    /// The page's pictures chosen again for the layout shown, as it was
    /// laid for its width, height, scheme and scale (DESIGN.md §10, "Choosing
    /// again").
    fn rechoose(&mut self) {
        let Some(want) = self.current.laid().map(|laid| laid.want) else {
            return;
        };
        let environment = want.environment();
        let (Some(page), Some(pictures)) =
            (self.current.doc.page(), self.current.pictures.as_mut())
        else {
            return;
        };
        pictures.rechoose(&page.tree, &environment);
    }

    /// The page's pictures: those come taken, those wanted asked for while
    /// no navigation is out (a page's sheets come first), and those come
    /// laid at most once every `PICTURE_SETTLE`, never while a relayout
    /// runs, so a long relayout is not cancelled by each settle.
    fn pictures(&mut self) {
        if self.current.task.is_some() {
            return;
        }
        let now = self.clock.now();
        let Some(pictures) = self.current.pictures.as_mut() else {
            return;
        };
        if pictures.take() {
            self.redraw = true;
        }
        // While a navigation is out none is asked for and none laid: its
        // page is made first, and so its sheets fetched first.
        if self.loading.is_some() {
            return;
        }
        let base = if pictures.wanted() {
            self.fetched_base()
        } else {
            None
        };
        let Some(pictures) = self.current.pictures.as_mut() else {
            return;
        };
        if let (Some(base), Some(page)) = (&base, self.current.doc.page()) {
            let asker = pictures::Asker {
                fetcher: &self.fetcher,
                cookies: &self.cookies,
                renderer: &self.renderer,
                slots: &self.slots,
                tree: &page.tree,
                laid: page.laid.as_deref(),
                base,
                wait: self.picture_wait,
                most: self.picture_slots,
                blocking: &self.blocking,
                tally: self.current.tally.as_ref(),
            };
            pictures.ask(&asker);
        }
        let renderer = &self.renderer;
        if pictures.repainted(now, |old| renderer.let_go(old)) {
            self.redraw = true;
        }
        if self.current.relayout.is_some() || self.current.again {
            return;
        }
        // The layout shown settled, none running: its SVG pictures painted
        // again at their boxes, one at a time, ahead of the settle that
        // lays those come.
        let page = self.current.doc.page();
        if let (Some(page), Some(laid)) = (page, page.and_then(|page| page.laid.as_ref())) {
            let with = pictures::Repainter {
                renderer: &self.renderer,
                tree: &page.tree,
                laid,
            };
            pictures.repaint(&with, now);
        }
        if pictures.due(now) {
            let laid = self.current.doc.page().and_then(|page| page.laid.as_ref());
            pictures.settle(laid.map(|laid| &**laid), |old| renderer.let_go(old));
            self.relayout();
            self.redraw = true;
        }
    }

    /// The page's own fonts (DESIGN.md, "Web fonts"): those its first
    /// layout with its own styles wants, looked for once it is shown;
    /// those come taken; those wanted asked for as slots free while no
    /// navigation is out; and those come laid by one relayout once
    /// `FONT_SETTLE` has passed, never while a relayout runs.
    fn fonts(&mut self) {
        if self.current.task.is_some() {
            return;
        }
        let now = self.clock.now();
        if !self.current.fonts_asked {
            self.start_fonts();
        }
        let Some(fonts) = self.current.fonts.as_mut() else {
            return;
        };
        if fonts.take(now) {
            self.redraw = true;
        }
        if self.loading.is_some() {
            return;
        }
        let asker = fonts::Asker {
            fetcher: &self.fetcher,
            cookies: &self.cookies,
            renderer: &self.renderer,
            slots: &self.slots,
            most: self.picture_slots,
            wait: self.font_wait,
            blocking: &self.blocking,
            tally: self.current.tally.as_ref(),
        };
        fonts.ask(&asker);
        if self.current.relayout.is_some() || self.current.again {
            return;
        }
        if fonts.due(now) {
            fonts.settle();
            self.relayout();
            self.redraw = true;
        }
    }

    /// The fonts the page's layout with its own styles wants, looked for
    /// once a layout is shown: a page laid without them, a text page or
    /// one wanting none has none.
    fn start_fonts(&mut self) {
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let Some(laid) = page.laid.as_ref() else {
            return;
        };
        if self.current.doc.script.is_some() && !laid.styled().own && page.rung == Rung::Own {
            // F9 can restore author styles after a sheet edit.
            return;
        }
        self.current.fonts_asked = true;
        let base = self.fetched_base();
        let (Some(url), Some(base)) = (self.current.doc.url.as_ref(), base) else {
            return;
        };
        if !laid.styled().own || page.tree.source() != Source::Markup {
            return;
        }
        // Refused for memory, the page keeps td's faces.
        let access = if let Some(script) = &self.current.doc.script {
            let Some(access) = script
                .fonts
                .as_ref()
                .and_then(crate::subresource::assets::Limit::revision)
            else {
                return;
            };
            Some(access)
        } else {
            None
        };
        if let Ok(Some(fonts)) = Fonts::new(
            laid.styled(),
            page.sheets.as_deref(),
            url,
            &base,
            &page.budget,
            td_page::memory::FONTS,
            access,
        ) {
            self.current.fonts = Some(fonts);
        }
    }

    /// The page's fonts let go on the render thread, their fetches told
    /// first.
    fn let_go_fonts(&mut self) {
        if let Some(fonts) = self.current.fonts.take() {
            fonts.leave();
            self.renderer.let_go(Dropped::Fonts(fonts));
        }
    }

    /// The page's pictures let go on the render thread, their fetches
    /// told first.
    fn let_go_pictures(&mut self) {
        if let Some(pictures) = self.current.pictures.take() {
            pictures.leave();
            self.renderer.let_go(Dropped::Pictures(pictures));
        }
    }

    /// The page shown's history entry, with no form's body, in the
    /// encoding the person chose for it.
    fn entry(&self) -> Option<Entry> {
        Some(Entry {
            url: self.current.visible_url()?.clone(),
            fragment: self.current.fragment.clone(),
            top: self
                .anchor()
                .or_else(|| self.current.relayout.as_ref().and_then(|r| r.top)),
            posted: None,
            encoding: self.current.encoding,
            // Fetched again, a page shown is the person's choice.
            context: Context::SameSite,
            resume: self.current.doc.resume.as_ref().map(fetch::Resent::share),
            source: self.current.doc.source,
        })
    }

    /// The page shown's history entry as the page is left: a POST's
    /// answer's with its form's body, moved from the page into the entry.
    fn leaving(&mut self) -> Option<Entry> {
        let mut entry = self.entry()?;
        entry.posted = self.current.posted.take();
        Some(entry)
    }

    /// The top's place in the layout shown.
    fn anchor(&self) -> Option<Anchor> {
        let laid = self.current.laid()?;
        self.current.view.anchor(laid, &self.pane())
    }

    /// The entry a step `motion` goes to: the last back or forward.
    fn stepped(&self, motion: Motion) -> Option<&Entry> {
        match motion {
            Motion::Back => self.back.last(),
            Motion::Forward => self.forward.last(),
            Motion::New
            | Motion::Chosen
            | Motion::Form
            | Motion::Reload
            | Motion::Refresh
            | Motion::Reader => None,
        }
    }

    /// A history step to the answer of a form whose files were not kept:
    /// the step is made, nothing fetched, and td-web's own page stands in
    /// the answer's place saying its files are to be chosen again, its
    /// entry still the answer's, so history past it stays reachable both
    /// ways.
    fn step_to_unsent(&mut self, motion: Motion) {
        // A step is the page's, not its reader view's.
        self.leave_reader();
        let entry = match motion {
            Motion::Back => self.back.pop(),
            Motion::Forward => self.forward.pop(),
            Motion::New
            | Motion::Chosen
            | Motion::Form
            | Motion::Reload
            | Motion::Refresh
            | Motion::Reader => None,
        };
        let Some(entry) = entry else {
            return;
        };
        self.let_pending_go();
        self.end_loading();
        let here = match self.current.held.take() {
            Some(held) => Some(held),
            None => self.leaving(),
        };
        if let Some(here) = here {
            match motion {
                Motion::Back => push_bounded(&mut self.forward, here),
                _ => push_bounded(&mut self.back, here),
            }
        }
        let Entry {
            url,
            fragment,
            posted,
            encoding,
            ..
        } = entry;
        let notice = unavailable_post(posted.as_ref());
        let doc = self.renderer.error(Some(url), notice, self.want());
        self.install(doc, fragment, None, false);
        // The entry stays the answer's: its body's absence and its
        // encoding, for the step that leaves it; its place is the notice
        // page's, the answer's own not shown.
        self.current.posted = posted;
        self.current.encoding = encoding;
        self.message = Some(Cow::Borrowed(notice));
    }

    /// A history step: to a POST's answer, its form sent again only once
    /// the person says so.
    fn step(&mut self, motion: Motion) {
        if self.script_step(motion) {
            return;
        }
        let posted = self.stepped(motion).and_then(|entry| entry.posted.as_ref());
        if posted.is_some_and(|posted| posted.body.is_none()) {
            return self.step_to_unsent(motion);
        }
        if posted.is_some() {
            return self.ask_resend(motion);
        }
        // A history step is the person's choice, as a typed address is.
        let budget = self.renderer.budget();
        match self.stepped(motion).map(|entry| entry.try_copy(budget)) {
            Some(Some(entry)) => self.load_restoring(entry, motion, false, Context::SameSite),
            Some(None) => self.message = Some(Cow::Borrowed("not gone: no memory")),
            None => {}
        }
    }

    // Only a timer, never a URL. Discover it once in the parsed head.
    fn refresh_delay(doc: &Document) -> Option<u64> {
        if doc.source
            || doc.own_list
            || doc.script.is_some()
            || doc.posted.is_some()
            || doc.resume.is_none()
            || !doc.url.as_ref()?.https
        {
            return None;
        }
        use td_html::document::Namespace;
        let tree = &doc.page()?.tree;
        if tree.source() != Source::Markup {
            return None;
        }
        let d = tree.document();
        let child = |parent, name: &str| {
            d.children(parent)
                .find(|(_, node)| {
                    node.element()
                        .is_some_and(|e| e.namespace == Namespace::Html && e.name == name)
                })
                .map(|(id, _)| id)
        };
        let head = child(child(d.root(), "html")?, "head")?;
        let tag = d
            .children(head)
            .filter_map(|(_, node)| node.element())
            .find(|e| {
                e.namespace == Namespace::Html
                    && e.name == "meta"
                    && e.attribute("http-equiv")
                        .is_some_and(|v| v.eq_ignore_ascii_case("refresh"))
            })?;
        let seconds = tag.attribute("content")?.trim_ascii();
        if !seconds.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let delay = seconds.parse::<u64>().ok()?;
        (delay > 0).then_some(delay)?.checked_mul(1000)
    }

    fn arm_refresh(&mut self) {
        self.current.refresh = Self::refresh_delay(&self.current.doc)
            .and_then(|delay| self.clock.now().checked_add(delay));
    }

    fn refresh_busy(&self) -> bool {
        self.current.held.is_some()
            || self.reading.is_some()
            || self.current.field.is_some()
            || self.current.forms.count() != 0
            || self.current.pending.is_some()
            || self.current.picking.is_some()
            || self.importing.is_some()
            || self.focus != Focus::Page
            || self.menu.is_some()
            || self.switcher.is_some()
            || self.gesture.held()
            || self.pressed.is_some()
            || self.current.view.selection.is_some()
            || self.current.relayout.is_some()
            || self.current.again
    }

    fn refresh_wait(&self) -> Option<u64> {
        let due = self.current.refresh?;
        if self.loading.is_some() || self.refresh_busy() {
            return None;
        }
        Some(due.saturating_sub(self.clock.now()))
    }

    fn refresh_due(&mut self) {
        if self.passkey.is_some() {
            return;
        }
        if self.refresh_wait() != Some(0) {
            return;
        }
        self.redraw = true;
        self.current.refresh = None;
        let context = self.current.doc.resume.as_ref().map(|r| r.context);
        if let (Some(entry), Some(context)) = (self.entry(), context) {
            self.load_restoring(entry, Motion::Refresh, false, context);
            if self.loading.is_none() {
                self.arm_refresh();
            }
        }
    }

    /// The page shown fetched again; on the paper a page left for a
    /// picture's room, that page, its entry held until the reload ends.
    /// A POST's answer's form is sent again only once the person says so.
    fn reload(&mut self) {
        // The page's, not its reader view's.
        self.leave_reader();
        let same = Context::SameSite;
        let posted = match &self.current.held {
            Some(held) => held.posted.as_ref(),
            None => self.current.posted.as_ref(),
        };
        if posted.is_some_and(|posted| posted.body.is_none()) {
            self.message = Some(Cow::Borrowed(unavailable_post(posted)));
            return;
        }
        if posted.is_some() {
            return self.ask_resend(Motion::Reload);
        }
        if let Some(held) = self.current.held.take() {
            // A navigation cut short goes again as it stood to its site.
            let context = held.context;
            self.load_restoring(held, Motion::Reload, true, context);
        } else if let Some(entry) = self.entry() {
            // In the encoding the person chose for it, if they did.
            self.load_restoring(entry, Motion::Reload, false, same);
        }
    }

    /// Opens the encoding row (DESIGN.md §5, "Encodings"), holding the
    /// encoding the person chose for the page, if any, selected.
    fn open_encoding(&mut self) {
        // The page's, not its reader view's.
        self.leave_reader();
        let chosen = match &self.current.held {
            Some(held) => held.encoding,
            None => self.current.encoding,
        };
        let _ = self
            .encodings
            .set_text(chosen.map_or("", td_charset::Encoding::name));
        let _ = self.encodings.act(Action::SelectAll);
        // A message would stand in the row's place.
        self.message = None;
        self.focus = Focus::Encoding;
    }

    /// The page fetched again and decoded in the encoding the row names,
    /// by any of the Encoding Standard's labels; an empty row leaves it
    /// to the page again. A label no encoding has keeps the row, and says
    /// so.
    fn choose_encoding(&mut self) {
        let typed = self.encodings.text().trim();
        let chosen = match typed {
            "" => None,
            label => match td_charset::Encoding::for_label(label.as_bytes()) {
                Some(encoding) => Some(encoding),
                None => {
                    self.message = Some(Cow::Borrowed(
                        "no encoding has that name (utf-8, windows-1252, shift_jis, big5…)",
                    ));
                    return;
                }
            },
        };
        self.focus = Focus::Page;
        // The choice stands for the page from now, the page decoded in it
        // as it is fetched: at once, or at the next fetch if a resend is
        // declined or this one stopped (DESIGN.md §5, "Encodings").
        match self.current.held.as_mut() {
            Some(held) => held.encoding = chosen,
            None if self.current.doc.url.is_some() => self.current.encoding = chosen,
            None => {
                self.message = Some(Cow::Borrowed("no page to decode again"));
                return;
            }
        }
        self.reload();
    }

    /// Waits on the person before a step or reload sends a form again:
    /// the page takes the keys, as a step or reload would give them it,
    /// so the prompt it shows is the one `Enter` answers; the address row
    /// is put back to the page shown (or held), which stays if the person
    /// says no.
    fn ask_resend(&mut self, motion: Motion) {
        self.stop_task();
        self.show_address();
        self.focus = Focus::Page;
        self.current.pending = Some((Pending::Resend(motion), RESEND_PROMPT));
        self.message = Some(Cow::Borrowed(RESEND_PROMPT));
    }

    /// Lets what waited on the person go, and its prompt with it where
    /// the status row still says it: the page it waited on is left.
    fn let_pending_go(&mut self) {
        self.passkey = None;
        self.discard_draft();
        self.redraw |= self.current.excerpt.take().is_some();
        if let Some((_, prompt)) = self.current.pending.take() {
            if matches!(&self.message, Some(Cow::Borrowed(m)) if *m == prompt) {
                self.message = None;
            }
        }
    }

    /// The step or reload a resend prompt held, its form sent again: the
    /// entry's body shared, not copied; refused for memory, nothing sent.
    fn resend(&mut self, motion: Motion) {
        let (entry, restores) = match motion {
            Motion::Reload => match self.current.held.take() {
                Some(held) => (Some(held), true),
                None => {
                    let posted = self.current.posted.as_ref().map(Posted::try_share);
                    let entry = match posted {
                        Some(Some(posted)) => self.entry().map(|e| Entry {
                            posted: Some(posted),
                            ..e
                        }),
                        _ => None,
                    };
                    (entry, false)
                }
            },
            _ => {
                let budget = self.renderer.budget();
                let entry = self.stepped(motion).and_then(|e| e.try_copy(budget));
                (entry, false)
            }
        };
        match entry {
            // In the context it was first sent in: a reload or step is
            // the person's, but makes no cross-site POST same-site.
            Some(entry) => {
                let context = entry
                    .posted
                    .as_ref()
                    .map_or(Context::SameSite, |p| p.resent.context);
                self.load_restoring(entry, motion, restores, context)
            }
            None => self.message = Some(Cow::Borrowed("the form is not sent again: no memory")),
        }
    }

    /// The navigation out stopped, and its answer, with whatever it holds
    /// or is yet sent it, let go on the render thread.
    /// A reload of the page let go for a picture's room gives its entry
    /// back to be held.
    fn end_loading(&mut self) -> bool {
        let Some(loading) = self.loading.take() else {
            return false;
        };
        let Loading {
            url,
            fragment,
            top,
            answer,
            stopped,
            restores,
            posted,
            encoding,
            request,
            source,
            ..
        } = loading;
        stopped.cancel();
        if let Some(answer) = answer {
            self.renderer.let_go(Dropped::Arrival(answer));
        }
        if restores {
            self.current.held = Some(Entry {
                url,
                fragment,
                top,
                posted,
                encoding,
                context: request.context,
                resume: Some(request),
                source,
            });
        }
        true
    }

    /// The page shown and a relayout of it let go on the render thread,
    /// an answer the relayout already made among them.
    fn let_go_current(&self, old: Current) {
        // The worker dropping the document may be busy with another page.
        script::cancel_request(&old.doc);
        drop(old.pending_style);
        let Current {
            doc,
            task,
            relayout,
            pictures,
            fonts,
            ..
        } = old;
        if let Some(task) = task {
            task.cancel(&self.renderer);
        }
        if let Some(fonts) = fonts {
            fonts.leave();
            self.renderer.let_go(Dropped::Fonts(fonts));
        }
        if let Some(pictures) = pictures {
            pictures.leave();
            self.renderer.let_go(Dropped::Pictures(pictures));
        }
        if let Some(relayout) = relayout {
            self.cancel_relayout(relayout);
        }
        self.renderer.let_go(Dropped::Document(doc));
    }

    /// `relayout` cancelled, what it already made let go on the render
    /// thread.
    fn cancel_relayout(&self, relayout: Relayout) {
        // Cancelled and taken under the slot's lock, which the render
        // thread writes under: what it makes after is dropped there.
        let answered = {
            let mut slot = relayout
                .answer
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            relayout.cancel.store(true, Ordering::SeqCst);
            slot.take()
        };
        if let Some(Ok(page)) = answered {
            self.renderer.let_go(Dropped::Page(page));
        }
    }

    fn stop(&mut self) -> bool {
        if self.loading.is_none() && self.current.refresh.take().is_some() {
            self.message = Some(Cow::Borrowed("automatic refresh stopped"));
            return true;
        }
        if self.stop_task() {
            self.message = Some(Cow::Borrowed("script stopped"));
            return true;
        }
        let restoring = self.loading.as_ref().is_some_and(|l| l.restores);
        if self.end_loading() {
            // Stopped on the paper a page left for a picture's room: that
            // page is shown again, unless that is what was stopped.
            if self.current.held.is_some() && !restoring {
                self.reload();
                return true;
            }
            self.message = Some("stopped".into());
            if self.focus != Focus::Address {
                self.show_address();
            }
            return true;
        }
        if self.current.doc.script.as_ref().is_some_and(|script| {
            script.timer_wait().is_some()
                || script.watch.active
                || script.request.is_some()
                || script.sockets.active()
                || script.downloads.active()
        }) {
            self.stop_script();
            self.message = Some(Cow::Borrowed("script stopped"));
            return true;
        }
        // Then the page's pictures still to come; those come stay.
        // Its fonts still to come stop with them; those come stay.
        let fonts = self.current.fonts.as_mut().is_some_and(Fonts::stop);
        if self.current.pictures.as_mut().is_some_and(Pictures::stop) {
            self.message = Some("pictures stopped".into());
            return true;
        }
        if fonts {
            self.message = Some("fonts stopped".into());
            return true;
        }
        self.cancel_save()
    }

    fn cancel_save(&mut self) -> bool {
        // A save that has answered says what became of it, a failure
        // included, rather than being called stopped.
        self.settle_save();
        let Some(saving) = &self.saving else {
            return false;
        };
        let stopped = saving.state.cancel();
        if stopped {
            // Its worker keeps its slot until the unnamed file is dropped.
            if saving.visible {
                let notice = "save stopped: no file saved";
                self.downloads.record(notice);
                self.message = Some(Cow::Borrowed(notice));
            }
            self.saving = None;
        }
        stopped
    }

    /// What closing the window waits for: a save writing its file is
    /// waited for, its write and syncs unbounded in time; one still
    /// fetching is dropped and writes nothing.
    fn finish_saving(&mut self) {
        let Some(saving) = self.saving.take() else {
            return;
        };
        let dropped = saving
            .state
            .phase
            .compare_exchange(FETCHING, STOPPED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if !dropped {
            let _ = saving.thread.join();
        }
    }

    /// Opens the PDF kept of a reply td-web does not show in the
    /// td-pdf-view beside td-web (td-pdf/DESIGN.md §8.5).
    fn open_pdf(&mut self) {
        self.open_pdf_with(td_ui::viewer::find());
    }

    /// Opens the kept PDF in `viewer`, run with `-`: a thread of its own
    /// writes the body to its standard input, holding a handle of the
    /// body until it has written it or the viewer has gone, closes it, and
    /// reaps the viewer, so the window never waits; a viewer that refuses
    /// the document is said in the status row. At most `MAX_VIEWERS` run
    /// at once. The body stays kept, for Ctrl+S and for opening it again.
    fn open_pdf_with(&mut self, viewer: Option<std::path::PathBuf>) {
        use std::io::Write;
        if self.driven {
            self.message = Some(Cow::Borrowed(
                "not opened: Ctrl+O is the person's key, not the control seam's",
            ));
            return;
        }
        let doc = &self.current.doc;
        if !doc.pdf {
            self.message = Some(Cow::Borrowed(
                "Ctrl+O opens a PDF td-web does not show, where td-pdf-view is beside td-web",
            ));
            return;
        }
        let Some(viewer) = viewer else {
            self.message = Some(Cow::Borrowed(
                "not opened: td-pdf-view is not beside td-web",
            ));
            return;
        };
        if self.viewers.running.load(Ordering::SeqCst) >= MAX_VIEWERS {
            self.message = Some(Cow::Borrowed(
                "not opened: td-pdf-view is open four times already",
            ));
            return;
        }
        let Some(body) = doc.held() else {
            self.message = Some(Cow::Borrowed("not opened: no memory"));
            return;
        };
        // The writer's handle of the count, taken before anything starts.
        let Ok(told) = self.viewers.try_clone() else {
            self.message = Some(Cow::Borrowed("not opened: no memory"));
            return;
        };
        let mut child = match td_ui::viewer::open_stdin(&viewer) {
            Ok(child) => child,
            Err(_) => {
                self.message = Some(Cow::Borrowed("not opened: td-pdf-view did not start"));
                return;
            }
        };
        let input = child.stdin.take();
        self.viewers.running.fetch_add(1, Ordering::SeqCst);
        // A thread that cannot be made drops the pipe, so the viewer reads
        // nothing and refuses; it is reaped when td-web ends.
        let written = std::thread::Builder::new().spawn(move || {
            if let Some(mut input) = input {
                // A viewer that has gone ends the write; its status says why.
                let _ = input.write_all(body.as_slice());
            }
            drop(body);
            let ended = match child.wait() {
                Ok(status) if status.success() => 0,
                Ok(status) if status.code() == Some(i32::from(td_ui::viewer::REFUSED)) => {
                    VIEWER_REFUSED
                }
                _ => VIEWER_FAILED,
            };
            if ended != 0 {
                told.ended.store(ended, Ordering::SeqCst);
            }
            told.running.fetch_sub(1, Ordering::SeqCst);
        });
        if written.is_ok() {
            self.viewer_watch = self.clock.now().saturating_add(VIEWER_WATCH_MS);
        }
        self.message = Some(Cow::Borrowed(match written {
            Ok(_) => "opened in td-pdf-view",
            Err(_) => {
                self.viewers.running.fetch_sub(1, Ordering::SeqCst);
                "not opened: no thread to hand td-pdf-view the document"
            }
        }));
    }

    /// Saves the document shown into Downloads (DESIGN.md §5, "Saving")
    /// on a worker's thread, once Downloads is found writable: the body
    /// kept of a reply td-web does not show, else the document fetched
    /// again, as a reload fetches it.
    fn save(&mut self, admission: td_alloc::Alloc) {
        // The page's, as it would be saved: a form's answer's rules and
        // its status are the page's, not its reader view's.
        self.leave_reader();
        if self.saving.is_some() {
            self.message = Some(Cow::Borrowed("a save is under way"));
            return;
        }
        let doc = &self.current.doc;
        let Some(url) = &doc.url else {
            self.message = Some(Cow::Borrowed("nothing to save: this page is td-web's own"));
            return;
        };
        if doc.status == 0 {
            self.message = Some(Cow::Borrowed("not saved: the page could not be fetched"));
            return;
        }
        if !save::complete(doc.status) {
            self.message = Some(status_message(
                &admission,
                format_args!("not saved: the server answered {}", doc.status),
                "not saved: the server did not return a successful status",
            ));
            return;
        }
        // A POST's answer is saved only as it arrived: fetched again, its
        // form would be sent again (DESIGN.md §11, "Forms").
        if doc.posted.is_some() && !doc.holds() {
            self.message = Some(Cow::Borrowed(
                "not saved: this page is a form's answer, not fetched again to save",
            ));
            return;
        }
        let Some(url) = copy_url(&admission, url) else {
            self.message = Some(Cow::Borrowed("not saved: no memory"));
            return;
        };
        // A kept body is shared, not given up: it stays kept for the next
        // save and for td-pdf-view.
        let doc = &self.current.doc;
        let held = match doc.held() {
            Some(body) => match doc.disposition.as_deref() {
                Some(named) => match td_alloc::string_in(&admission, named) {
                    Ok(named) => Some((body, Some(named))),
                    Err(_) => {
                        self.message = Some(Cow::Borrowed("not saved: no memory"));
                        return;
                    }
                },
                None => Some((body, None)),
            },
            // A kept body is saved as it came, never fetched again: a POST's
            // answer would send its form again.
            None if doc.holds() => {
                self.message = Some(Cow::Borrowed("not saved: no memory"));
                return;
            }
            None => None,
        };
        let first = fetch::Resent {
            forms: doc.resume.as_ref().and_then(|r| r.forms()),
            context: Context::SameSite,
            public: doc.resume.as_ref().is_some_and(|request| request.public),
            tainted: false,
        };
        self.start_save(admission, url, held, first, false);
    }

    fn save_link(&mut self, url: Url, by: Chooser) {
        if self.saving.is_some() {
            self.message = Some(Cow::Borrowed("a save is under way"));
            return;
        }
        let first = fetch::Resent {
            forms: None,
            context: self.context_for(&url, by),
            public: by == Chooser::Page
                && self
                    .current
                    .doc
                    .url
                    .as_ref()
                    .is_none_or(|source| !source.same_host(&url)),
            tainted: false,
        };
        self.start_save(td_alloc::Alloc::UNLIMITED, url, None, first, true);
    }

    fn start_save(
        &mut self,
        admission: td_alloc::Alloc,
        url: Url,
        held: Option<(document::Held, Option<String>)>,
        first: fetch::Resent,
        check_link: bool,
    ) {
        if self.workers.load(Ordering::SeqCst) >= MAX_WORKERS {
            self.message = Some(Cow::Borrowed(
                "earlier pages are still loading; try again shortly",
            ));
            return;
        }
        let directory = match save::downloads(&admission, self.home.as_deref()) {
            Ok(directory) => directory,
            Err(why) => {
                self.message = Some(why.message(&admission));
                return;
            }
        };
        let Ok(worker_name) = td_alloc::string_in(&admission, "td-web save") else {
            self.message = Some(Cow::Borrowed("not saved: no memory"));
            return;
        };
        let Ok(cookies) = self.cookies.try_clone() else {
            self.message = Some(Cow::Borrowed("not saved: no memory"));
            return;
        };
        let filters = if check_link {
            let (Ok(blocking), Ok(tally), Ok(host)) = (
                self.blocking.try_clone(),
                Tally::new(&self.window_budget),
                td_alloc::string_in(&admission, &url.destination.host),
            ) else {
                self.message = Some(Cow::Borrowed("not saved: no memory"));
                return;
            };
            Some((blocking, tally, host))
        } else {
            None
        };
        // A kept body has nothing to fetch: it is writing from the start.
        let begun = if held.is_some() { WRITING } else { FETCHING };
        let source = menu::downloads::Source::new(&url, self.detail_columns());
        let state = Arc::new(SaveState {
            total: AtomicUsize::new(0),
            written: AtomicUsize::new(usize::MAX),
            phase: AtomicU8::new(begun),
            admission,
            columns: self.detail_columns(),
        });
        let told = Arc::clone(&state);
        let (send, answer) = mpsc::channel();
        let fetcher = Arc::clone(&self.fetcher);
        self.workers.fetch_add(1, Ordering::SeqCst);
        let worker = Worker(Arc::clone(&self.workers));
        let spawned = std::thread::Builder::new()
            .name(worker_name)
            .spawn(move || {
                let _worker = worker;
                let (fetcher, cookies, directory, told, send) =
                    (fetcher, cookies, directory, told, send);
                let screen = match &filters {
                    Some((blocking, tally, host)) => Screen::navigation(blocking, tally, host),
                    None => Screen::NONE,
                };
                let payload = match held {
                    Some((body, name)) => saving::Payload::Held(body, name),
                    None => saving::Payload::Get(first, screen),
                };
                let result = saved(fetcher.as_ref(), &cookies, &directory, url, payload, &told);
                drop(cookies);
                let _ = send.send(result);
            });
        match spawned {
            Ok(thread) => {
                self.saving = Some(Saving {
                    progress: (begun, usize::MAX),
                    visible: true,
                    source,
                    answer,
                    state,
                    thread,
                })
            }
            Err(why) => {
                self.message = Some(status_message(
                    &state.admission,
                    format_args!("not saved: {why}"),
                    "not saved: the save worker could not start",
                ))
            }
        }
    }

    /// Takes a finished save's answer into the status row.
    fn settle_save(&mut self) {
        let Some(saving) = &self.saving else {
            return;
        };
        let answered = match saving.answer.try_recv() {
            Ok(answered) => answered,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Some(Cow::Borrowed("not saved: the save ended without an answer"))
            }
        };
        if saving.visible {
            if let Some(notice) = answered.as_deref() {
                self.downloads.record(notice);
            }
            self.message = answered;
        }
        self.saving = None;
    }

    // The page.

    /// Asks the render thread to lay the shown page out again when what
    /// it is laid for has changed: one at a time, a newer one cancelling
    /// the one running and waiting for it.
    fn relayout(&mut self) {
        let top = self.anchor();
        self.relayout_from(top);
    }

    /// The focused link's element in the layout shown.
    fn focused(&self) -> Option<NodeId> {
        let at = self.current.view.focus?;
        let laid = self.current.laid()?;
        self.current.view.ring(laid).get(at).map(|&(node, _)| node)
    }

    /// `relayout` keeping `top` at the top: the top's place shown, or the
    /// one a relayout that let the layout go took with it.
    fn relayout_from(&mut self, top: Option<Anchor>) {
        if self.current.task.is_some() {
            self.current.again = true;
            return;
        }
        self.evict_kept(self.keep_reserve);
        if self.current.relay_after {
            // Set only by a navigation that cancelled a relayout kept
            // beside the layout shown, which stays shown meanwhile.
            if self.loading.is_some() {
                self.current.again = true;
                return;
            }
            self.current.relay_after = false;
        }
        if self.metrics.scale() != self.surface.scale {
            self.metrics = Metrics::from_data_in(
                self.renderer.fonts(),
                self.surface.scale,
                self.renderer.budget(),
            );
        }
        let want = self.want();
        let focused = self.focused();
        let Some(page) = self.current.doc.page() else {
            self.current.again = false;
            return;
        };
        if let Some(running) = &self.current.relayout {
            // The one running is for this unless it was cancelled; else it
            // is cancelled and another asked once it ends.
            let current = running.want == want && !running.cancel.load(Ordering::SeqCst);
            if !current {
                running.cancel.store(true, Ordering::SeqCst);
            }
            self.current.again = !current;
            return;
        }
        let laid = page.laid.as_ref();
        let refitting = self.current.refitting;
        // The page's fonts come since the layout shown was measured.
        let page_fonts = self
            .current
            .fonts
            .as_ref()
            .and_then(Fonts::fonts)
            .and_then(|fonts| fonts.try_clone().ok());
        let new_fonts = laid.is_some_and(|laid| match (laid.fonts(), page_fonts.as_ref()) {
            (Some(had), Some(have)) => !BudgetShared::ptr_eq(had, have),
            (had, have) => had.is_some() != have.is_some(),
        });
        if !refitting
            && self.current.pending_style.is_none()
            && !new_fonts
            && laid.is_some_and(|laid| pipeline::redo(laid.want, want) == pipeline::Redo::Nothing)
        {
            // Back to what is shown: nothing was refused it.
            self.current.again = false;
            self.current.kept = false;
            return;
        }
        self.current.again = false;
        // Made only for a relayout asked: a resize while one runs, or back
        // to the layout shown, evaluates no `sizes`.
        #[cfg(test)]
        tests::SETS.with(|sets| sets.set(sets.get() + 1));
        let environment = want.environment();
        let pictures = self
            .current
            .pictures
            .as_ref()
            .filter(|pictures| pictures.for_layout())
            .map(|pictures| pictures.set(&page.tree, &environment, &page.budget))
            .transpose();
        let root = self.renderer.budget();
        let headroom = root.limit().saturating_sub(root.used());
        // None shown: a relayout that let it go first was cancelled.
        let keep = self.current.pending_style.is_some()
            || laid.is_some_and(|laid| pipeline::fits_beside(laid, want, headroom));
        let parts = self.renderer.relayout_parts(&self.window_budget);
        let Some(page) = self.current.doc.page_mut() else {
            return;
        };
        let (Ok(tree), Ok(budget), Ok((fonts, cancel, answer)), Ok(pictures)) = (
            self.current
                .pending_style
                .as_ref()
                .unwrap_or(&page.tree)
                .try_clone(),
            page.budget.try_clone(),
            parts,
            pictures,
        ) else {
            // Asked again at the next poll.
            self.message = Some(Cow::Borrowed(
                "the page could not be laid out again: memory",
            ));
            self.current.again = true;
            return;
        };
        let markup = page.markup.as_ref().and_then(|m| m.try_clone().ok());
        let sheets = page.sheets.as_ref().and_then(|s| s.try_clone().ok());
        // Kept beside: a reference goes with the request. Else the window
        // gives its own up and paints paper until the new one comes.
        let states = page.laid.as_ref().map(|l| {
            (
                l.styled().uses_hover(),
                l.styled().uses_focus(),
                l.styled().uses_target(),
            )
        });
        let old = if keep {
            page.laid.as_ref().and_then(|laid| laid.try_clone().ok())
        } else {
            page.laid.take()
        };
        let again = Again {
            tree,
            markup,
            sheets,
            rung: page.rung,
            notes: page.notes,
            budget,
            old,
            keep,
            want,
            pictures,
        };
        let (Ok(theirs), Ok(answered)) = (cancel.try_clone(), answer.try_clone()) else {
            if let Some(page) = self.current.doc.page_mut() {
                if page.laid.is_none() {
                    page.laid = again.old;
                }
            }
            self.current.again = true;
            return;
        };
        let item = Lane::Again {
            again,
            page_fonts,
            fonts,
            cancel: theirs,
            answer: answered,
        };
        match self.renderer.post(item) {
            Ok(()) => {
                self.current.refitting = false;
                self.current.relayout = Some(Relayout {
                    answer,
                    cancel,
                    top,
                    focused,
                    want,
                    let_go: !keep,
                    states,
                });
            }
            Err(item) => {
                // A full lane: given back, the old layout kept, asked
                // again at the next poll.
                if let Lane::Again { again, .. } = item {
                    if let Some(page) = self.current.doc.page_mut() {
                        if page.laid.is_none() {
                            page.laid = again.old;
                        }
                    }
                }
                self.current.again = true;
            }
        }
    }

    /// Takes a finished relayout: the new layout installed and the old one
    /// sent back to be dropped on the render thread; a refusal keeps the
    /// old one, or with it let go, the page's next rung. The top's place,
    /// the focused link, the selection and find's current match are kept
    /// (DESIGN.md §8).
    fn settle_relayout(&mut self) {
        let Some(running) = &self.current.relayout else {
            if self.current.again {
                self.relayout();
            }
            return;
        };
        let taken = running
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(made) = taken else {
            return;
        };
        let Some(running) = self.current.relayout.take() else {
            return;
        };
        self.redraw = true;
        let now = self.clock.now();
        if let Some(pictures) = self.current.pictures.as_mut() {
            pictures.laid(now);
        }
        match made {
            Ok(page) => {
                if let Some(script) = self.current.doc.script.as_mut() {
                    script.layout_changed();
                }
                self.discard_draft();
                let focused = self.focused().or(running.focused);
                // Where the reader is now, the old layout still shown;
                // where they were when it was asked, it let go.
                let mut top = self.anchor().or(running.top);
                if let Some((anchor, y)) = self.current.restore_target {
                    if y == self.current.view.y {
                        top = Some(anchor);
                    } else {
                        self.current.restore_target = None;
                    }
                }
                let Some(shown) = self.current.doc.page_mut() else {
                    self.renderer.let_go(Dropped::Page(page));
                    return;
                };
                // A step down makes another tree: its places are not the
                // old one's.
                let same = std::ptr::eq(shown.tree.document(), page.tree.document());
                if let Some(wanted) = &self.current.pending_style {
                    if !same || BudgetShared::ptr_eq(wanted, &page.tree) {
                        self.current.pending_style = None;
                    } else {
                        self.current.again = true;
                    }
                }
                let old = std::mem::replace(shown, page);
                let states = |page: &td_page::pipeline::Page| {
                    page.laid.as_ref().map(|l| {
                        (
                            l.styled().uses_hover(),
                            l.styled().uses_focus(),
                            l.styled().uses_target(),
                        )
                    })
                };
                let now = states(shown);
                let changed = running.states != now;
                let target_on = now.is_some_and(|s| s.2) && !running.states.is_some_and(|s| s.2);
                self.current.excerpt = None;
                // Copies refused while the old layout held its own are
                // made again, once a want, the layout shown kept beside:
                // the old goes to the lane before the relayout does, so
                // its copies' room is had.
                let short = shown.laid.as_ref().map_or(0, |laid| laid.short());
                let copies = old.laid.as_ref().map_or(0, |laid| laid.copies());
                let want = shown.laid.as_ref().map(|laid| laid.want);
                self.renderer.let_go(Dropped::Page(old));
                if short > 0 && copies > 0 && want.is_some() && self.current.refit != want {
                    self.current.refit = want;
                    self.current.refitting = true;
                    self.current.again = true;
                }
                self.current.kept = false;
                self.current.measure = None;
                let pane = self.pane();
                if let Some(laid) = self.current.laid().and_then(|laid| laid.try_clone().ok()) {
                    let view = &mut self.current.view;
                    if same {
                        view.focus = focused.and_then(|node| view.index_of(&laid, node));
                        match top {
                            Some(top) => view.restore(&laid, &pane, top),
                            None => view.clamp(&laid, &pane),
                        }
                    } else {
                        view.focus = None;
                        view.hits = None;
                        view.at = 0;
                        view.selection = None;
                        view.clamp(&laid, &pane);
                    }
                }
                // Stepped down to another tree, rung 3's: no picture of
                // the old one is in it, nor a change to its controls.
                if !same {
                    self.stop_script();
                    self.let_go_pictures();
                    self.let_go_fonts();
                    self.current.forms.clear();
                    self.current.picking = None;
                    self.current.field = None;
                }
                if let (Some(pictures), Some(laid)) = (
                    self.current.pictures.as_mut(),
                    self.current.doc.page().and_then(|page| page.laid.as_ref()),
                ) {
                    pictures.looked(laid);
                }
                if self.current.pending_style.is_none() {
                    self.current.restore_target = None;
                } else if let Some((_, y)) = &mut self.current.restore_target {
                    *y = self.current.view.y;
                }
                if self.current.reveal_target && self.current.pending_style.is_none() {
                    self.current.reveal_target = false;
                    if same {
                        self.show_fragment();
                    }
                }
                self.gather_backgrounds();
                if self.current.doc.script.is_some() && !self.current.fonts_asked {
                    self.fonts();
                }
                if same && self.current.view.hits.is_some() && !self.current.find_refused {
                    self.remark();
                }
                self.refresh_hover();
                if same && self.current.pending_style.is_none() {
                    self.track_field();
                    self.update_interaction(changed);
                }
                if same && target_on {
                    self.apply_fragment(false);
                    if !self.current.reveal_target && self.current.pending_style.is_some() {
                        if let Some(anchor) = top {
                            self.current.restore_target = Some((anchor, self.current.view.y));
                        }
                    }
                }
            }
            Err(Refusal::Cancelled) => {
                if running.let_go || self.current.relay_after {
                    // Nothing to show until the one after it comes.
                    self.current.again = true;
                }
            }
            Err(Refusal::Limit(_)) if !running.let_go => {
                if running.cancel.load(Ordering::SeqCst) && self.current.pending_style.is_some() {
                    self.current.again = true;
                } else {
                    self.current.pending_style = None;
                    self.current.reveal_target = false;
                    self.current.restore_target = None;
                    self.current.kept = true;
                }
            }
            Err(Refusal::Limit(_)) => {
                self.stop_script();
                self.current.pending_style = None;
                self.current.reveal_target = false;
                self.current.restore_target = None;
                let old = std::mem::replace(&mut self.current.doc.body, Body::Resources);
                if let Body::Page(page) = old {
                    self.renderer.let_go(Dropped::Page(page));
                }
                // It holds the page's fonts and what it learned of them.
                self.current.measure = None;
                self.let_go_pictures();
                self.let_go_fonts();
                self.current.forms.clear();
                self.current.picking = None;
                self.current.field = None;
            }
        }
        if self.current.again || running.let_go && self.current.laid().is_none() {
            let top = self.anchor().or(running.top);
            self.relayout_from(top);
        }
        // No relayout out, the newest asked come or nothing left to redo:
        // the pictures chosen again for the layout shown, if its width,
        // height, scale or colour scheme has changed.
        if self.current.relayout.is_none() && !self.current.again {
            self.rechoose();
        }
    }

    /// Find's matches made again on a new layout, which can lay text the
    /// old one did not: the current match's index kept as far as there
    /// are as many, nothing moved to or selected. A refusal keeps the old
    /// ones, places that outlive a relayout.
    fn remark(&mut self) {
        // Retain the old places on refusal, but never present their count
        // as the result of searching this layout.
        self.current.find_refused = true;
        let Some(laid) = self.current.laid().and_then(|laid| laid.try_clone().ok()) else {
            return;
        };
        let Some(memory) = self
            .current
            .doc
            .page()
            .and_then(|page| page.budget.try_clone().ok())
        else {
            return;
        };
        if let Ok(hits) = td_page::search::find(&laid, self.query.text(), &memory) {
            self.current.find_refused = false;
            let view = &mut self.current.view;
            view.at = view.at.min(hits.len().saturating_sub(1));
            view.hits = Some(hits);
        }
    }

    fn refind(&mut self) {
        if self.query.text().is_empty() {
            self.current.find_refused = false;
            self.current.view.hits = None;
            self.current.view.at = 0;
            self.current.view.selection = None;
            return;
        }
        let pane = self.pane();
        let Some(laid) = self.current.laid().and_then(|laid| laid.try_clone().ok()) else {
            if self.current.view.hits.is_some() {
                self.current.find_refused = true;
            }
            return;
        };
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let Ok(memory) = page.budget.try_clone() else {
            self.current.find_refused = true;
            return;
        };
        match td_page::search::find(&laid, self.query.text(), &memory) {
            Ok(hits) => {
                self.current.find_refused = false;
                let none = hits.is_empty();
                self.current.view.hits = Some(hits);
                if none {
                    // A query that matches nothing leaves no selection.
                    self.current.view.at = 0;
                    self.current.view.selection = None;
                    return;
                }
                let first = self.current.view.first_hit_shown(&laid, &pane);
                self.current.view.at = first;
                if let Some((_, measure)) =
                    measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
                {
                    let view = &mut self.current.view;
                    if let Some(hit) = view.hits().get(view.at).copied() {
                        view.select(Some(Selection {
                            anchor: hit.start,
                            focus: hit.end,
                        }));
                        view.reveal(&laid, measure, &pane, hit.start);
                    }
                }
            }
            Err(_) => self.current.find_refused = true,
        }
        self.refresh_hover();
    }

    /// Follows laid link `link`: in a tab behind the one shown when
    /// `behind`, in a new tab shown when its `target` is `_blank`, else in
    /// the tab shown.
    fn follow_link(&mut self, link: usize, behind: bool) {
        // A link on a list td-web wrote is the person's choice of an
        // address the profile kept, as one typed is.
        let by = if self.current.doc.own_list {
            Chooser::Person
        } else {
            Chooser::Page
        };
        match self.link_target(link) {
            Some(Ok(reference)) if behind => self.open_tab(reference, false, by),
            Some(Ok(reference)) if self.targets_blank(link) => self.open_tab(reference, true, by),
            Some(Ok(reference)) => self.follow(reference, by),
            Some(Err(why)) => {
                self.message = Some(status_message(
                    self.renderer.budget(),
                    format_args!("the link is not followed: {why}"),
                    "the link is not followed",
                ))
            }
            None => {}
        }
    }

    /// The base that links and forms are joined to: the page's `base`
    /// element's, else its address now.
    fn base(&self) -> Option<Url> {
        Some(self.base_at(self.current.visible_url()?))
    }

    /// The base of what the page loads: that of its `base` element too,
    /// else the address it came from.
    fn fetched_base(&self) -> Option<Url> {
        Some(self.base_at(self.current.doc.url.as_ref()?))
    }

    fn base_at(&self, url: &Url) -> Url {
        match self.current.doc.page() {
            Some(page) => page.tree.base(url).into_owned(),
            None => url.clone(),
        }
    }

    /// Whether laid link `link` names a new browsing context: its
    /// `target` is `_blank`, ASCII case-insensitively.
    fn targets_blank(&self, link: usize) -> bool {
        let Some(laid) = self.current.laid() else {
            return false;
        };
        let Some(&(node, _)) = self.current.view.ring(laid).get(link) else {
            return false;
        };
        laid.tree()
            .document()
            .node(node)
            .and_then(|node| node.element())
            .and_then(|element| element.attribute("target"))
            .is_some_and(|target| target.eq_ignore_ascii_case("_blank"))
    }

    /// Where laid link `link` goes.
    fn link_target(&self, link: usize) -> Option<Result<Reference, String>> {
        let laid = self.current.laid()?;
        let &(node, _) = self.current.view.ring(laid).get(link)?;
        let href = laid.tree().href(node)?;
        if self.current.doc.own_list {
            // A list td-web wrote has no URL; its links are absolute.
            return Some(td_url::address(href));
        }
        let base = self.base()?;
        Some(td_url::resolve(&base, href).map(|to| self.link_from_page(to)))
    }

    /// `to` as the page's policies have a link to it followed.
    fn link_from_page(&self, to: Reference) -> Reference {
        match (to, self.rules()) {
            (Reference::Fetch { url, fragment }, Some(rules)) => Reference::Fetch {
                url: rules.followed(url),
                fragment,
            },
            (to, _) => to,
        }
    }

    /// An image's address as written: the candidate its pictures chose,
    /// else its `src`.
    fn image_address(&self, image: NodeId) -> Option<&str> {
        let laid = self.current.laid()?;
        let pictures = self.current.pictures.as_ref();
        let chosen = pictures.and_then(|pictures| pictures.chosen_for(image));
        chosen
            .and_then(|chosen| laid.tree().candidate(chosen))
            .or_else(|| html_img(laid.tree().document(), image)?.attribute("src"))
    }

    /// Opens an image's address, its chosen candidate or its `src`, as a
    /// click on an image with no link does: in a tab behind the one
    /// shown when `behind`.
    fn follow_src(&mut self, image: td_html::document::NodeId, behind: bool) {
        let target = (|| {
            let src = self.image_address(image)?;
            let base = self.base()?;
            Some(td_url::resolve(&base, src).map(|to| self.link_from_page(to)))
        })();
        match target {
            Some(Ok(reference)) if behind => self.open_tab(reference, false, Chooser::Page),
            Some(Ok(reference)) => self.follow(reference, Chooser::Page),
            Some(Err(why)) => {
                self.message = Some(status_message(
                    self.renderer.budget(),
                    format_args!("the picture is not opened: {why}"),
                    "the picture is not opened",
                ))
            }
            None => {}
        }
    }

    /// A link as the status row shows it.
    fn link_shown(&self, link: usize) -> Option<ShownAddress<'_>> {
        match self.link_target(link)? {
            Ok(Reference::Fetch { url, fragment }) => Some(ShownAddress::Fetched(url, fragment)),
            // Another scheme, or an href that does not resolve: as
            // written.
            Ok(Reference::Other { .. }) | Err(_) => {
                let laid = self.current.laid()?;
                let &(node, _) = self.current.view.ring(laid).get(link)?;
                let href = laid.tree().href(node)?;
                Some(ShownAddress::Written(href.trim()))
            }
        }
    }

    fn scroll(&mut self, rows: isize) {
        let pane = self.pane();
        let Some(laid) = self.current.laid().and_then(|laid| laid.try_clone().ok()) else {
            return;
        };
        let dy = (rows as i64).saturating_mul(pane.line);
        self.current.view.scroll(&laid, &pane, dy, 0);
        self.refresh_hover();
    }

    fn scroll_across(&mut self, columns: i64) {
        let pane = self.pane();
        let Some(laid) = self.current.laid().and_then(|laid| laid.try_clone().ok()) else {
            return;
        };
        let dx = columns.saturating_mul(pane.inset);
        self.current.view.scroll(&laid, &pane, 0, dx);
    }

    fn interaction_changed(&mut self) {
        self.update_interaction(true);
    }

    fn update_interaction(&mut self, hit_test: bool) {
        let Some(laid) = self.current.laid() else {
            return;
        };
        let hover = laid.styled().uses_hover();
        let focus = laid.styled().uses_focus();
        if !hover
            && !focus
            && self.current.pending_style.is_none()
            && laid.tree().interaction().focus.is_none()
            && laid.tree().interaction().hover.is_none()
        {
            return;
        }
        let pane = self.pane();
        let point = self.pointer.filter(|&(x, y)| {
            hit_test
                && hover
                && pane.rect.contains(x, y)
                && self.menu.is_none()
                && self.switcher.is_none()
                && self.pointed().is_none()
        });
        let hovered = point.and_then(|(x, y)| {
            let (laid, measure) =
                measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)?;
            let id = self.current.view.node_at(&laid, measure, &pane, x, y)?;
            let node = laid.tree().document().node(id)?;
            if node.element().is_some() {
                Some(id)
            } else {
                node.parent()
            }
        });
        let focus = if focus && self.focus == Focus::Page {
            self.focused()
        } else {
            None
        };
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let tree = self.current.pending_style.as_ref().unwrap_or(&page.tree);
        let state = td_page::tree::Interaction {
            hover: if !hover {
                None
            } else if hit_test {
                hovered
            } else {
                tree.interaction().hover
            },
            focus,
            visible: focus.is_some()
                && (self.current.keyboard_focus || self.current.field.is_some()),
            ..tree.interaction()
        };
        if tree.interaction() != state {
            if let Ok(next) = tree.interacting(state, &page.budget) {
                if let Some(running) = &self.current.relayout {
                    running.cancel.store(true, Ordering::SeqCst);
                }
                self.current.pending_style = Some(next);
                self.relayout();
            }
        }
    }

    fn refresh_hover(&mut self) {
        // A control shows nothing hovered: only a link is held, so the
        // focused link keeps its mark and a control's motion redraws
        // nothing.
        if self.menu.is_some() || self.switcher.is_some() || self.pointed().is_some() {
            self.hover = None;
            self.hover_image = None;
            return;
        }
        let at = self.pointer.and_then(|(x, y)| {
            self.link_at(x, y)
                .filter(|at| self.current.doc.script.is_none() || self.link_on_path(*at, x, y))
        });
        self.hover = at.filter(|&at| {
            self.current.laid().is_some_and(|laid| {
                self.current
                    .view
                    .ring(laid)
                    .get(at)
                    .is_some_and(|&(node, _)| laid.tree().link(node) == Some(node))
            })
        });
        self.hover_image = match (at, self.pointer) {
            (None, Some((x, y))) if self.current.doc.script.is_none() => self.image_at(x, y),
            _ => None,
        };
    }

    /// The image in no link under a window point, which a click opens.
    fn image_at(&mut self, x: i64, y: i64) -> Option<NodeId> {
        let pane = self.pane();
        if !pane.rect.contains(x, y) {
            return None;
        }
        let (laid, measure) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)?;
        let laid = laid.try_clone().ok()?;
        let (_, item) = self.current.view.spot(&laid, measure, &pane, x, y)?;
        unlinked_image(&laid, item, &self.current.view, &pane, (x, y))
    }

    /// Where an image in no link opens: its chosen candidate or its
    /// `src`, joined against the page's base, or as written when it does
    /// not resolve.
    fn src_shown(&self, image: NodeId) -> Option<ShownAddress<'_>> {
        let src = self.image_address(image)?;
        match td_url::resolve(&self.base()?, src).map(|to| self.link_from_page(to)) {
            Ok(Reference::Fetch { url, .. }) => Some(ShownAddress::Fetched(url, None)),
            _ => Some(ShownAddress::Written(src.trim())),
        }
    }

    /// The focused ring entry, when it is a form control.
    fn focused_control(&self) -> Option<NodeId> {
        let node = self.focused()?;
        let page = self.current.doc.page()?;
        (td_page::controls::ringed(page.tree.document(), node) || page.tree.is_summary(node))
            .then_some(node)
    }

    /// Acts on form control `node` as `act` asks (DESIGN.md §10, "Form
    /// controls"): whether it took the act, the window redrawn if so.
    fn act_on_control(&mut self, node: NodeId, act: ControlAct) -> bool {
        use td_page::controls::{self, Control};
        let current = &mut self.current;
        let Some(page) = current.doc.page() else {
            return false;
        };
        let document = page.tree.document();
        let Some(control) = page.tree.control(node) else {
            return false;
        };
        if controls::disabled(&page.tree, node) {
            return false;
        }
        if control == Control::File {
            if matches!(act, ControlAct::Step(_)) {
                return false;
            }
            self.choose_files(node);
            self.redraw = true;
            return true;
        }
        let forms = &mut current.forms;
        let changed = match (control.with(&page.tree, node, forms), act) {
            (
                Control::Check {
                    radio: false,
                    checked,
                },
                ControlAct::Toggle | ControlAct::Click,
            ) => forms.check(&page.budget, node, !checked),
            // A radio is checked, its group's others cleared, in one
            // change; checked, it stays so.
            (Control::Check { radio: true, .. }, ControlAct::Toggle | ControlAct::Click) => {
                forms.pick(&page.budget, &page.tree, node)
            }
            (Control::Select { chosen }, ControlAct::Step(forward)) => {
                match controls::step_option(document, node, chosen, forward) {
                    Some(next) if Some(next) != chosen => forms.choose(&page.budget, node, next),
                    _ => return true,
                }
            }
            // A click steps on, round from the last to the first.
            (Control::Select { chosen }, ControlAct::Click) => {
                let next = controls::step_option(document, node, chosen, true)
                    .or_else(|| controls::step_option(document, node, None, true));
                match next {
                    Some(next) if Some(next) != chosen => forms.choose(&page.budget, node, next),
                    _ => return true,
                }
            }
            _ => return false,
        };
        if changed.is_err() {
            self.message = Some(Cow::Borrowed("the control is not changed: no room"));
        } else if let Some(controls::Public::Checkbox(_)) = page.tree.public(node) {
            use td_page::controls::State;
            if let Some(checked) = forms.checked(&page.tree, node) {
                self.changed_checkbox(node, checked);
            }
        }
        self.redraw = true;
        true
    }

    /// Asks the file chooser for file input `node`'s files, on a thread
    /// of its own: one file, or several when it is `multiple`, its
    /// `accept` not asked (the trusted dialog shows no page's words), the
    /// files read into the page's budget within what the page's other
    /// inputs leave of `MAX_FILES`. One
    /// choice at a time; its answer is taken by `settle_pick`.
    fn choose_files(&mut self, node: NodeId) {
        if self.current.picking.is_some() {
            self.message = Some(Cow::Borrowed("a file is being chosen already"));
            return;
        }
        // A choice let go may leave its thread waiting on a stalled bus:
        // no other starts until it ends, so the threads stay bounded.
        if self.choosers.load(Ordering::SeqCst) > 0 {
            self.message = Some(Cow::Borrowed(STILL_ENDING));
            return;
        }
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let Some(element) = page.tree.document().node(node).and_then(|n| n.element()) else {
            return;
        };
        let multiple = element.attribute("multiple").is_some();
        let room = crate::files::MAX_FILES.saturating_sub(self.current.forms.files_beside(node));
        let shared = |gone: BudgetShared<AtomicBool>| {
            let told = gone.try_clone()?;
            Ok::<_, td_alloc::BudgetError>((gone, told))
        };
        let flags = BudgetShared::new(&page.budget, AtomicBool::new(false)).and_then(shared);
        let host = self
            .current
            .doc
            .url
            .as_ref()
            .map_or("", |url| url.destination.host.as_str());
        let (Ok(budget), Ok(site), Ok((gone, told))) = (
            page.budget.try_clone(),
            td_alloc::BudgetString::copy(&page.budget, host),
            flags,
        ) else {
            self.message = Some(Cow::Borrowed(crate::files::Refusal::Memory.says()));
            return;
        };
        let ask = pick::Ask {
            multiple,
            room,
            site,
        };
        let Ok(live) = self.choosers.try_clone() else {
            self.message = Some(Cow::Borrowed(crate::files::Refusal::Memory.says()));
            return;
        };
        let (send, answer) = mpsc::channel();
        let picker = self.picker;
        self.choosers.fetch_add(1, Ordering::SeqCst);
        // Counted until the thread ends, or its closure drops unspawned.
        let live = LiveChooser(live);
        let spawned = std::thread::Builder::new().spawn(move || {
            let _live = live;
            // A page let go drops what was chosen here, zeroed.
            let _ = send.send(picker.pick(&ask, &budget, &told));
        });
        match spawned {
            Ok(_) => {
                self.stop_task();
                self.current.picking = Some(Picking { node, answer, gone });
                self.message = Some(Cow::Borrowed(CHOOSING));
            }
            Err(_) => {
                self.message = Some(Cow::Borrowed(
                    "no file chosen: the chooser's thread could not start",
                ))
            }
        }
    }

    /// Takes the file chooser's answer, once it came: the files chosen
    /// held for their input, in place of what it held; a choice
    /// cancelled, refused or past the forms' room changes nothing.
    fn settle_pick(&mut self) {
        let Some(picking) = &self.current.picking else {
            return;
        };
        let picked = match picking.answer.try_recv() {
            Ok(picked) => picked,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Picked::Refused("no file chosen: the chooser ended without an answer")
            }
        };
        let node = picking.node;
        self.current.picking = None;
        self.redraw = true;
        if matches!(&self.message, Some(Cow::Borrowed(said)) if *said == CHOOSING) {
            self.message = None;
        }
        match picked {
            Picked::Chosen(files) if !files.is_empty() => {
                let Some(page) = self.current.doc.page() else {
                    return;
                };
                if self
                    .current
                    .forms
                    .choose_files(&page.budget, node, files)
                    .is_err()
                {
                    self.message = Some(Cow::Borrowed(crate::files::Refusal::Memory.says()));
                }
            }
            Picked::Chosen(_) | Picked::Cancelled => {}
            Picked::Refused(why) => self.message = Some(Cow::Borrowed(why)),
        }
    }

    /// Keeps the editor on the focused text field: made as a field takes
    /// the focus, its text the person's or its markup's, its caret at its
    /// end; let go, a password masked again, when the focus leaves it.
    fn track_field(&mut self) {
        use td_page::controls::{self, Control};
        // Only while the page has the window's keys: the address or find
        // row taking them leaves the field, a password masked again.
        let focused = self.focused_control().filter(|_| self.focus == Focus::Page);
        if focused.is_some() && self.current.field.as_ref().map(|f| f.node) == focused {
            return;
        }
        if let Some(old) = self.current.field.take() {
            self.current.forms.edit(None);
            if old.changed() {
                self.commit_public(old.node);
            }
            self.redraw = true;
        }
        let Some(node) = focused else {
            return;
        };
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let document = page.tree.document();
        let (value, masked, area, wrap) = match page.tree.control(node) {
            Some(Control::Field { value, masked, .. }) => (value, masked, false, false),
            Some(Control::Area { text, wrap, .. }) => (text, false, true, wrap),
            _ => return,
        };
        let Some(element) = document.node(node).and_then(|n| n.element()) else {
            return;
        };
        // Whether its `type`, in any case, is one of `kinds`: a text
        // area has none, whatever its markup says.
        let kind = |kinds: &[&str]| {
            !area
                && element
                    .attribute("type")
                    .is_some_and(|t| kinds.iter().any(|k| t.eq_ignore_ascii_case(k)))
        };
        let made = if area {
            EntryModel::lines(controls::MAX_AREA)
        } else {
            EntryModel::new(controls::MAX_FIELD)
        };
        let Ok(mut entry) = made else {
            self.message = Some(Cow::Borrowed("the field is not edited: no memory"));
            return;
        };
        let typed = self.current.forms.typed(node);
        refill(&mut entry, typed.unwrap_or(value), area);
        entry.set_masked(masked);
        self.current.field = Some(Field {
            node,
            draft: None,
            before_edit: None,
            entry,
            area,
            wrap,
            password: masked,
            shown: false,
            // As HTML applies them (§4.10.5): `readonly` but to a range
            // or a colour, `maxlength` to the text-like types alone.
            readonly: element.attribute("readonly").is_some() && !kind(&["range", "color"]),
            most: element
                .attribute("maxlength")
                .filter(|_| {
                    !kind(&[
                        "number",
                        "date",
                        "month",
                        "week",
                        "time",
                        "datetime-local",
                        "range",
                        "color",
                    ])
                })
                .and_then(controls::non_negative),
        });
        self.sync_field(false);
    }

    /// Writes the editor's text, when an edit `changed` it, and its caret
    /// and selection into the page's forms; a text refused for room puts
    /// the editor back to what the forms hold.
    fn sync_field(&mut self, changed: bool) {
        use td_page::controls::{self, Control, Editing};
        let current = &mut self.current;
        let (Some(field), Some(page)) = (current.field.as_mut(), current.doc.page()) else {
            return;
        };
        let node = field.node;
        let most = if field.area {
            controls::MAX_AREA
        } else {
            controls::MAX_FIELD
        };
        if changed
            && current
                .forms
                .write(&page.budget, node, field.entry.text(), most)
                .is_err()
        {
            // What the forms hold: the person's text, else the markup's.
            let markup = match page.tree.control(node) {
                Some(Control::Field { value, .. }) => value,
                Some(Control::Area { text, .. }) => text,
                _ => "",
            };
            let typed = current.forms.typed(node);
            refill(&mut field.entry, typed.unwrap_or(markup), field.area);
            self.message = Some(Cow::Borrowed("the field is not changed: no room"));
        }
        current.forms.edit(Some((
            node,
            Editing {
                caret: field.entry.caret(),
                anchor: field.entry.anchor(),
                shown: field.shown,
            },
        )));
        self.redraw = true;
    }

    /// A key for the focused text field or area: whether it took it. It
    /// takes what edits or moves in it, the clipboard's chords,
    /// `Ctrl+Shift+H` on a password, `Return`, and the page's own moves
    /// (`Shift+Up`, `Shift+Down`, `Ctrl+Home`, `Ctrl+End`) as the
    /// field's; `Tab`, `Escape`, `Up` and `Down` and the window's keys
    /// pass to the page. A text area takes `Return` as a line break and
    /// `Up` and `Down` too, moving by the rows it shows when wrapped
    /// (`Home` and `End` as well), else by its lines.
    fn field_key(&mut self, chord: &str, clipboard: &mut dyn Clipboard) -> bool {
        use td_page::controls::AreaStep;
        let wrapped = self
            .current
            .field
            .as_ref()
            .is_some_and(|f| f.area && f.wrap);
        let step = match chord {
            "Up" | "S-Up" => Some(AreaStep::Up),
            "Down" | "S-Down" => Some(AreaStep::Down),
            "Home" | "S-Home" => Some(AreaStep::Home),
            "End" | "S-End" => Some(AreaStep::End),
            _ => None,
        };
        // A wrapped text area's moves by the rows it shows; its line's,
        // as unwrapped, if its box cannot be measured.
        if let Some(step) = step.filter(|_| wrapped) {
            if self.step_in_area(step, chord.starts_with("S-")) {
                return true;
            }
        }
        let Some(field) = self.current.field.as_mut() else {
            return false;
        };
        match chord {
            // Shown is paint's alone: the editor stays masked, so its
            // text never copies or cuts.
            "C-S-h" if field.password => {
                field.shown = !field.shown;
                self.sync_field(false);
                return true;
            }
            // `Enter` submits the field's form, as HTML's implicit
            // submission does; in a text area it is a line break.
            "Return" if !field.area => {
                let node = field.node;
                self.submit_implicitly(node);
                return true;
            }
            "C-c" | "C-x" if field.password => {
                if field.entry.selection().is_some() {
                    self.message = Some(Cow::Borrowed("not copied: a password does not copy"));
                }
                return true;
            }
            "C-c" => {
                if let Ok(Some(text)) = field.entry.selected_text() {
                    let text = OwnedText::copy(&self.window_budget, text);
                    self.offer_copy(text, clipboard);
                }
                return true;
            }
            _ => {}
        }
        // A text area's own: a line break, and moves by its lines.
        let moved = |motion, extend| Some(Action::Move { motion, extend });
        let lines = match chord {
            _ if !field.area => None,
            "Return" => Some(Action::Insert('\n')),
            "Up" => moved(td_ui::entry_model::Motion::Up, false),
            "Down" => moved(td_ui::entry_model::Motion::Down, false),
            "S-Up" => moved(td_ui::entry_model::Motion::Up, true),
            "S-Down" => moved(td_ui::entry_model::Motion::Down, true),
            "C-Home" => moved(td_ui::entry_model::Motion::TextStart, false),
            "C-End" => moved(td_ui::entry_model::Motion::TextEnd, false),
            "C-S-Home" => moved(td_ui::entry_model::Motion::TextStart, true),
            "C-S-End" => moved(td_ui::entry_model::Motion::TextEnd, true),
            _ => None,
        };
        // The page's moves, as a single line's.
        let chord = match chord {
            "C-Home" => "Home",
            "C-End" => "End",
            "S-Up" | "C-S-Home" => "S-Home",
            "S-Down" | "C-S-End" => "S-End",
            other => other,
        };
        let action = match chord {
            _ if lines.is_some() => lines,
            "space" => Some(Action::Insert(' ')),
            _ => Action::from_chord(chord),
        };
        let editing = matches!(chord, "C-x" | "C-v")
            || action.is_some_and(|a| !matches!(a, Action::Move { .. } | Action::SelectAll));
        if action.is_none() && !editing {
            return false;
        }
        // A read-only field moves and selects; a scalar that would take a
        // field past its `maxlength` is refused, a selection counted as
        // what it replaces.
        let full = |field: &Field, c: char| {
            field
                .most
                .is_some_and(|most| kept_units(&field.entry) + c.len_utf16() > most)
        };
        let refused = editing && field.readonly
            || matches!(action, Some(Action::Insert(c)) if full(field, c));
        let mut changed = false;
        if let (false, Some(action)) = (refused, lines) {
            changed = field.entry.act(action) == Ok(Outcome::Changed);
        } else if !refused {
            changed = Self::edit(
                &mut field.entry,
                chord,
                clipboard,
                &self.window_budget,
                &mut self.message,
            ) == Edited::Changed;
        }
        self.sync_field(changed);
        if changed {
            let data = match action {
                Some(Action::Insert(c)) => Some(c),
                _ => None,
            };
            self.changed_text(data);
        }
        true
    }

    /// A pasted text into the focused text field, its first line, or
    /// text area, all its lines; a read-only one taking none and a
    /// `maxlength` cutting it.
    fn field_paste(&mut self, text: &str) {
        let Some(field) = self.current.field.as_mut() else {
            return;
        };
        if field.readonly {
            return;
        }
        let area = field.area;
        let line = if area {
            text
        } else {
            text.lines().next().unwrap_or_default()
        };
        let room = field.most.map_or(usize::MAX, |most| {
            most.saturating_sub(kept_units(&field.entry))
        });
        // A paste replaces the selection, whatever it brings; then
        // typed in as far as the room and the entry's limit take it.
        let cleared = field.entry.selection().is_some()
            && field.entry.act(Action::Delete) == Ok(Outcome::Changed);
        let (typed, whole) = type_into(&mut field.entry, line, room, area);
        // Whole only if the field's rule (its bytes and its scan) cut
        // none of the line's text either.
        use td_page::controls::{area_scalars, field_keeps, field_scalars};
        let kept = |c: char| field_keeps(c) || area && c == '\n';
        let held = if area {
            area_scalars(line).count()
        } else {
            field_scalars(line).count()
        };
        let cut = held < line.chars().filter(|&c| kept(c)).count();
        if !whole || cut {
            self.message = Some(Cow::Borrowed("not pasted whole: the field is full"));
        }
        self.sync_field(cleared || typed > 0);
        if cleared || typed > 0 {
            self.changed_text(None);
        }
    }

    /// Puts the focused text field's caret where a click at window point
    /// `(x, y)` meets its text, scrolled as paint scrolled it for the
    /// caret at `painted`.
    fn place_in_field(&mut self, x: i64, y: i64, painted: usize) {
        let pane = self.pane();
        let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        else {
            return;
        };
        let Ok(laid) = laid.try_clone() else {
            return;
        };
        let Some(point) = self.current.view.control_at(&laid, measure, &pane, x, y) else {
            return;
        };
        let (Some(field), Some(style)) = (
            self.current.field.as_mut(),
            laid.styled().style(point.style),
        ) else {
            return;
        };
        if point.node != field.node {
            return;
        }
        let masked = field.password && !field.shown;
        let column = if field.area {
            td_page::controls::area_hit(
                measure,
                style,
                (field.entry.text(), painted, field.wrap),
                (point.width, point.height),
                (point.x, point.y),
            )
        } else {
            td_page::controls::field_hit(
                measure,
                style,
                field.entry.text(),
                masked,
                painted,
                (point.width, point.x),
            )
        };
        field.entry.put(column, false);
        self.sync_field(false);
    }

    /// Moves the focused text area's caret by the rows it shows, its
    /// lines wrapped at its box as paint wraps them (`area_step`);
    /// `extend` selecting from where it was: whether it could, its box and
    /// style found as laid.
    fn step_in_area(&mut self, step: td_page::controls::AreaStep, extend: bool) -> bool {
        let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        else {
            return false;
        };
        let Some(field) = self.current.field.as_mut() else {
            return false;
        };
        let Some((style, width, _)) = laid.control_extent(field.node) else {
            return false;
        };
        let Some(style) = laid.styled().style(style) else {
            return false;
        };
        let room = td_page::controls::text_room(width);
        let caret = field.entry.caret();
        let text = field.entry.text();
        let to = td_page::controls::area_step(measure, style, (text, caret), room, step);
        field.entry.put(to, extend);
        self.sync_field(false);
        true
    }

    /// Submits form `form` by `submitter`, or by `Enter` with none
    /// (DESIGN.md §10, "Form controls"): a GET goes as a link the page
    /// followed; a password it carries to a host not this machine's over
    /// `http` waits for the person's `Enter`.
    fn submit_form(&mut self, form: NodeId, submitter: Option<NodeId>) {
        if self.refuse_invalid(form, submitter) {
            return;
        }
        let (Some(page), Some(base), Some(url)) = (
            self.current.doc.page(),
            self.base(),
            self.current.doc.url.as_ref(),
        ) else {
            return;
        };
        // In the window's budget: a POST's body outlives its page in the
        // history.
        let made = crate::submit::submission(
            &page.tree,
            form,
            submitter,
            &self.current.forms.displayed(&page.tree),
            (url, &base),
            (self.renderer.budget(), self.current.forms.files_total()),
        );
        use crate::submit::Submission;
        let made = made.map(|submission| match submission {
            Submission::Get(to, entries) => {
                self.form_target(to).map(|to| Submission::Get(to, entries))
            }
            Submission::Post(to, body, entries) => self
                .form_target(to)
                .map(|to| Submission::Post(to, body, entries)),
            Submission::Nowhere => Some(Submission::Nowhere),
        });
        let Some(made) = made.transpose() else {
            self.message = Some(Cow::Borrowed(FORM_BLOCKED));
            return;
        };
        let downgrade = url.https && self.current.doc.script.is_some();
        let exposed = |entries: &td_page::controls::Entries, to: &Url| {
            !to.https && (downgrade || (entries.password && !to.is_local()))
        };
        let pending = match made {
            Ok(Submission::Get(reference, entries)) => {
                let bare = match &reference {
                    Reference::Fetch { url, .. } => exposed(&entries, url),
                    Reference::Other { .. } => false,
                };
                Pending::Get(reference).wait_if(bare)
            }
            Ok(Submission::Post(reference, body, entries)) => {
                let Reference::Fetch { url: to, fragment } = reference else {
                    return;
                };
                let bare = exposed(&entries, &to);
                // As a link the page followed: same-site only to its own
                // site, and cross-site POSTs sending `None` cookies alone.
                let context = if cookies::same_site(url, &to) {
                    Context::SameSite
                } else {
                    Context::CrossSiteNavigation
                };
                Pending::Post(to, fragment, body, context).wait_if(bare)
            }
            Ok(Submission::Nowhere) => return,
            Err(refusal) => {
                self.message = Some(Cow::Borrowed(refusal.says()));
                return;
            }
        };
        match pending {
            Ok(waits) => {
                let prompt = if downgrade {
                    "this form sends data unencrypted (http): Enter sends it, any other key does not"
                } else {
                    PASSWORD_PROMPT
                };
                self.stop_task();
                self.current.pending = Some((waits, prompt));
                self.message = Some(Cow::Borrowed(prompt));
            }
            Err(now) => self.do_pending(now),
        }
    }

    /// Whether form `form`, submitted by `submitter`, is not sent for a
    /// control that does not satisfy its constraints (DESIGN.md "Form
    /// controls"; td-page's `validity`): unless the form's
    /// `novalidate` or the submitter's `formnovalidate` skips them, the
    /// first such control is focused and shown and the status row says
    /// why, as a browser's tooltip does.
    fn refuse_invalid(&mut self, form: NodeId, submitter: Option<NodeId>) -> bool {
        use td_page::validity;
        let Some(page) = self.current.doc.page() else {
            return false;
        };
        if validity::skips_validation(&page.tree, form, submitter) {
            return false;
        }
        let displayed = self.current.forms.displayed(&page.tree);
        let found = validity::first_invalid(&page.tree, form, &displayed, &page.budget);
        let (node, message) = match found {
            Ok(None) => return false,
            Ok(Some((node, why))) => (
                node,
                status_message(
                    self.renderer.budget(),
                    format_args!("the form is not sent: {why}"),
                    "the form is not sent: a field does not hold what it asks",
                ),
            ),
            Err(_) => (form, Cow::Borrowed("the form is not sent: no memory")),
        };
        self.message = Some(message);
        self.focus_control(node);
        true
    }

    /// Focuses and shows ring entry `node`, if it is one, its field's
    /// editor made.
    fn focus_control(&mut self, node: NodeId) {
        let pane = self.pane();
        let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        else {
            return;
        };
        let Ok(laid) = laid.try_clone() else {
            return;
        };
        let view = &mut self.current.view;
        let Some(at) = view.index_of(&laid, node) else {
            return;
        };
        view.selection = None;
        view.focus_entry(&laid, measure, &pane, at);
        self.track_field();
        self.redraw = true;
    }

    fn local_forms(&self) -> bool {
        self.current
            .doc
            .script
            .as_ref()
            .is_some_and(|s| s.local_forms)
    }

    /// What the page's policies say of its base, forms and links.
    fn rules(&self) -> Option<&td_js_web::script::Resources> {
        self.current.doc.script.as_ref()?.rules.as_deref()
    }

    fn form_rules(&self) -> Option<fetch::Forms> {
        fetch::Forms::of(self.renderer.budget(), self.rules()?)
    }

    /// Where the page's policies send a form that names `to`; none where
    /// they do not let it go.
    fn form_target(&self, to: Reference) -> Option<Reference> {
        use td_js_web::script::Resource;
        let Some(rules) = self.rules() else {
            return Some(to);
        };
        match to {
            Reference::Fetch { url, fragment } => {
                let url = rules.upgraded(url);
                let admitted = rules.admits(Resource::Form, &url, false);
                admitted.then_some(Reference::Fetch { url, fragment })
            }
            other => (!rules.judges(Resource::Form)).then_some(other),
        }
    }

    /// Does what waited on the person.
    fn do_pending(&mut self, pending: Pending) {
        match pending {
            Pending::Get(reference) => self.follow_as(reference, Chooser::Page, Motion::Form),
            Pending::Post(url, fragment, body, context) => {
                // Its first hop asked as a link the page followed is.
                let resent = fetch::Resent {
                    forms: self.form_rules(),
                    context,
                    public: false,
                    tainted: false,
                };
                let entry = Entry {
                    url,
                    fragment,
                    top: None,
                    posted: Some(Posted {
                        once: false,
                        body: Some(body),
                        resent,
                    }),
                    encoding: None,
                    context,
                    resume: None,
                    source: false,
                };
                self.load_restoring(entry, Motion::New, false, context);
            }
            Pending::Resend(motion) => self.resend(motion),
        }
    }

    /// Whether what waits on the person has its prompt seen: the status
    /// row says it and the page has the keys. A navigation begun lets it
    /// go (`load_restoring`).
    fn prompted(&self) -> bool {
        self.current.pending.as_ref().is_some_and(|(_, prompt)| {
            self.focus == Focus::Page
                && matches!(&self.message, Some(Cow::Borrowed(m)) if m == prompt)
        })
    }

    /// What waits on the person let go unsent by an act of theirs other
    /// than a key (DESIGN.md, "Form controls"); whether its prompt was
    /// shown, which the status row then says it is not sent in place of.
    fn let_unsent(&mut self) -> bool {
        let unsent = self.prompted();
        self.current.pending = None;
        if unsent {
            self.message = Some(Cow::Borrowed("the form is not sent"));
            self.redraw = true;
        }
        unsent
    }

    /// Presses `node` if it is a button, an enabled one in a form doing
    /// what its type says (`controls::press`): a submit button submitting
    /// that form by itself, a plain one nothing. Whether it is a button.
    fn press_button(&mut self, node: NodeId) -> bool {
        use td_page::controls::{self, Press};
        let Some(page) = self.current.doc.page() else {
            return false;
        };
        let document = page.tree.document();
        if page.tree.is_summary(node) {
            if self.current.doc.script.is_some() {
                if let Some(owner) = document.node(node).and_then(|n| n.parent()) {
                    self.disclose(owner);
                }
                return true;
            }
            let tree = self.current.pending_style.as_ref().unwrap_or(&page.tree);
            match tree.toggled(node, &page.budget) {
                Ok(next) => {
                    if let Some(running) = &self.current.relayout {
                        running.cancel.store(true, Ordering::SeqCst);
                    }
                    self.current.pending_style = Some(next);
                    self.current.view.selection = None;
                    self.relayout();
                }
                Err(_) => {
                    self.message = Some(Cow::Borrowed("the disclosure could not change: memory"))
                }
            }
            return true;
        }
        let Some(press) = controls::press(document, node) else {
            return false;
        };
        if controls::disabled(&page.tree, node) {
            return true;
        }
        let Some(form) = controls::form_owner(&page.tree, node) else {
            return true;
        };
        match press {
            Press::Submit => self.submit_form(form, Some(node)),
            Press::Reset => self.reset_form(form),
            Press::Nothing => {}
        }
        true
    }

    /// Resets form `form`: each control it owns as its markup gives it
    /// again. The reset button pressed has the focus, so no field's
    /// editor holds a text the reset let go; one focused later is made
    /// from the markup.
    fn reset_form(&mut self, form: NodeId) {
        if self.current.doc.script.is_some() {
            self.reset_public(form);
            return;
        }
        self.finish_reset(form);
    }

    fn finish_reset(&mut self, form: NodeId) {
        let Some(page) = self.current.doc.page() else {
            return;
        };
        if self.current.field.as_ref().is_some_and(|field| {
            td_page::controls::form_owner(&page.tree, field.node) == Some(form)
        }) {
            self.current.field = None;
        }
        self.current.forms.reset(&page.tree, form);
        self.redraw = true;
    }

    /// Submits the form control `node` is in as `Enter` does: by its
    /// default button, else by itself where HTML allows (implicit
    /// submission); outside a form, nothing.
    fn submit_implicitly(&mut self, node: NodeId) {
        use td_page::controls;
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let Some(form) = controls::form_owner(&page.tree, node) else {
            return;
        };
        if let Some(submitter) = controls::implicit(&page.tree, form) {
            self.submit_form(form, submitter);
        }
    }

    fn page_key(&mut self, chord: &str) {
        if self.current.find_refused && matches!(chord, "n" | "N" | "S-n") {
            self.refind();
            return;
        }
        // A focused control takes its own keys before the page's: a
        // button `Space` and `Enter`.
        if let Some(node) = self.focused_control() {
            if matches!(chord, "space" | "Return") && self.press_button(node) {
                return;
            }
            let act = match chord {
                "space" => Some(ControlAct::Toggle),
                "Return" => Some(ControlAct::Enter),
                "Up" => Some(ControlAct::Step(false)),
                "Down" => Some(ControlAct::Step(true)),
                _ => None,
            };
            if act.is_some_and(|act| self.act_on_control(node, act)) {
                return;
            }
        }
        if let Some(motion) = td_page::selection::motion(chord) {
            return self.extend_by(motion);
        }
        let pane = self.pane();
        let page = ((pane.height() - pane.line).max(pane.line) / pane.line.max(1)) as isize;
        match chord {
            "Up" => return self.scroll(-1),
            "Down" => return self.scroll(1),
            "Left" => return self.scroll_across(-ACROSS),
            "Right" => return self.scroll_across(ACROSS),
            "PageUp" | "S-space" => return self.scroll(-page),
            "PageDown" | "space" => return self.scroll(page),
            "/" => return self.open_find(),
            "?" => {
                self.show_keys = true;
                return;
            }
            "Return" | "C-Return" => {
                if let Some(link) = self.current.view.focus {
                    self.follow_link(link, chord == "C-Return");
                }
                return;
            }
            "Escape" => {
                // A choice out first: let go, its dialog closed, so a
                // chooser that never answers holds nothing.
                if self.current.picking.take().is_some() {
                    self.message = Some(Cow::Borrowed("the choice of files is let go"));
                    return;
                }
                if !self.stop() {
                    self.current.view.focus = None;
                    self.current.view.hits = None;
                    self.current.find_refused = false;
                    self.current.view.selection = None;
                }
                return;
            }
            _ => {}
        }
        let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        else {
            return;
        };
        let Ok(laid) = laid.try_clone() else {
            return;
        };
        let view = &mut self.current.view;
        match chord {
            "Home" | "C-Home" => view.home(),
            "End" | "C-End" => view.end(&laid, &pane),
            // A focused link lets the selection go.
            "Tab" | "S-Tab" => {
                view.selection = None;
                self.current.keyboard_focus = true;
                view.step_link(&laid, measure, &pane, chord == "Tab");
            }
            "n" | "N" | "S-n" => step_hit(view, &laid, measure, &pane, chord == "n"),
            "C-a" => view.select_all(&laid),
            _ => return,
        }
        self.refresh_hover();
    }

    fn toggle_body(&mut self) {
        self.serif = !self.serif;
        self.relayout();
        let family = if self.serif { "Serif" } else { "Sans" };
        self.message = Some(Cow::Owned(if self.metrics.proportional() {
            format!("body text in Noto {family}")
        } else {
            format!("body text in Noto {family}, which is not loaded: the page draws on the cell")
        }));
    }

    /// `F9`: the page without its own styles, or with them again.
    fn toggle_styles(&mut self) {
        let Some(page) = self.current.doc.page() else {
            self.message = Some(Cow::Borrowed("F9 shows a page without its styles"));
            return;
        };
        if page.tree.source() != Source::Markup || page.rung != Rung::Own {
            self.message = Some(Cow::Borrowed("this page shows no styles of its own"));
            return;
        }
        self.current.styles = !self.current.styles;
        self.message = Some(Cow::Borrowed(if self.current.styles {
            "the page's own styles"
        } else {
            "the page without its own styles"
        }));
        self.relayout();
    }

    fn extend_by(&mut self, motion: text::Move) {
        let pane = self.pane();
        let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        else {
            return;
        };
        let Ok(laid) = laid.try_clone() else {
            return;
        };
        let view = &mut self.current.view;
        if let Some(focus) = view.extend_selection(&laid, measure, &pane, motion) {
            view.reveal(&laid, measure, &pane, focus);
        }
        self.refresh_hover();
    }

    fn selected_text(&self) -> Option<Result<OwnedText, TextError>> {
        let (start, end) = self.current.view.selection?.range()?;
        let laid = self.current.laid()?;
        let memory = self
            .current
            .doc
            .page()
            .map_or(self.renderer.budget(), |page| &page.budget);
        let (bytes, past) = text::measure_copy(laid, start, end, MAX_COPY);
        if past {
            return Some(Err(TextError::TooLong));
        }
        if bytes == 0 {
            return None;
        }
        Some(match text::copied(laid, start, end, MAX_COPY, memory) {
            Ok(Some(text)) => OwnedText::copy(memory, &text),
            Ok(None) => Err(TextError::TooLong),
            Err(error) => Err(TextError::Resource(error)),
        })
    }

    fn copy(&mut self, clipboard: &mut dyn Clipboard) {
        let memory = &self.window_budget;
        let entry = match self.focus {
            Focus::Address => self.address.selected_text().ok().flatten(),
            Focus::Find => self.query.selected_text().ok().flatten(),
            Focus::Encoding => self.encodings.selected_text().ok().flatten(),
            Focus::Folder => self.folders.selected_text().ok().flatten(),
            Focus::Page => None,
        };
        let selected = entry
            .map(|text| OwnedText::copy(memory, text))
            .or_else(|| self.selected_text());
        if let Some(text) = selected {
            self.offer_copy(text, clipboard);
            return;
        }
        let text = if let Some(link) = self
            .current
            .view
            .focus
            .and_then(|link| self.link_shown(link))
        {
            OwnedText::from_pieces(memory, link.pieces(), MAX_COPY)
        } else if let Some(url) = self.current.visible_url() {
            OwnedText::from_pieces(
                memory,
                [url.origin(), url.path_and_query()].into_iter(),
                MAX_COPY,
            )
        } else {
            return;
        };
        self.offer_copy(text, clipboard);
    }

    fn offer_copy(&mut self, text: Result<OwnedText, TextError>, clipboard: &mut dyn Clipboard) {
        self.message = Some(Cow::Borrowed(match text {
            Ok(text) => match clipboard.copy_owned(text) {
                Ok(()) => "copied",
                Err(_) => "not copied: the clipboard refused the selection",
            },
            Err(TextError::TooLong) => "not copied: the selection is past 1 MiB",
            Err(TextError::Resource(_)) => "not copied: memory limit",
        }));
    }

    fn edit(
        entry: &mut EntryModel,
        chord: &str,
        clipboard: &mut dyn Clipboard,
        memory: &td_alloc::Budget,
        notice: &mut Option<Cow<'static, str>>,
    ) -> Edited {
        let action = match chord {
            "space" => Some(Action::Insert(' ')),
            "C-v" => {
                let _ = clipboard.paste();
                return Edited::Taken;
            }
            "C-x" => {
                let mut cut = false;
                if let Ok(Some(text)) = entry.selected_text() {
                    *notice = Some(Cow::Borrowed(match OwnedText::copy(memory, text) {
                        Ok(text) => match clipboard.copy_owned(text) {
                            Ok(()) => {
                                cut = entry.act(Action::Delete) == Ok(Outcome::Changed);
                                "copied"
                            }
                            Err(_) => "not copied: the clipboard refused the selection",
                        },
                        Err(TextError::TooLong) => "not copied: the selection is past 1 MiB",
                        Err(TextError::Resource(_)) => "not copied: memory limit",
                    }));
                }
                return if cut { Edited::Changed } else { Edited::Taken };
            }
            _ => Action::from_chord(chord),
        };
        match action.map(|action| entry.act(action)) {
            Some(Ok(Outcome::Changed)) => Edited::Changed,
            Some(_) => Edited::Taken,
            None => Edited::Ignored,
        }
    }

    /// Turns blocking off for the page's site for the session, or on
    /// again, and loads the page again (DESIGN.md, "Blocking").
    fn toggle_blocking(&mut self) {
        let shown = match &self.current.held {
            Some(held) => Some(&held.url),
            None => self.current.doc.url.as_ref(),
        };
        let Some(url) = shown else {
            self.message = Some(Cow::Borrowed(
                "no page: blocking is turned off for a page's site",
            ));
            return;
        };
        let host = url.destination.host.as_str();
        let toggled = self.blocking.toggle(host, &self.window_budget);
        let message = match toggled {
            Ok(true) => status_message(
                &self.window_budget,
                format_args!(
                    "blocking off for {} for this session; Ctrl+Shift+B again turns it on",
                    shown::address(host, self.status_room("blocking off for "))
                ),
                "blocking off for the page's site for this session",
            ),
            Ok(false) => status_message(
                &self.window_budget,
                format_args!(
                    "blocking on again for {}",
                    shown::address(host, self.status_room("blocking on again for "))
                ),
                "blocking on again for the page's site",
            ),
            Err(blocking::Refused::Full) => status_message(
                &self.window_budget,
                format_args!(
                    "blocking is off for {} sites already: turn it on again for one of them first",
                    blocking::MAX_OFF
                ),
                "blocking is off for too many sites already",
            ),
            Err(blocking::Refused::Memory) => {
                Cow::Borrowed("blocking was not turned off: memory exhausted")
            }
        };
        if toggled.is_ok() {
            self.clear_behind();
            self.reload();
        }
        // Said over the loading of the page again.
        self.message = Some(message);
    }

    /// Records the page shown in the history (DESIGN.md §6, "History"):
    /// one a site answered with success, unless the window is private; a
    /// page's source is no visit of the page (DESIGN.md, "Source").
    fn remember_visit(&mut self) {
        let doc = &self.current.doc;
        let (Some(url), Ok(profile)) = (&doc.url, &self.profile) else {
            return;
        };
        if self.private || doc.source || !(200..300).contains(&doc.status) {
            return;
        }
        history::record(profile, url, doc.title.as_deref(), cookies::now());
    }

    /// Suggests from the history what the address row holds (DESIGN.md
    /// §8, "Suggestions"), and says so on the status row: the first, and
    /// how many more `Down` reaches.
    fn suggest(&mut self, admission: td_alloc::Alloc) {
        self.let_suggestions_go();
        // A delayed paste can arrive after the window lost focus.
        if self.private || self.window_blurred {
            return;
        }
        let Ok(profile) = &self.profile else {
            return;
        };
        let Ok(found) = suggest::suggest(profile, self.address.text(), &self.window_budget) else {
            return;
        };
        let Some(first) = found.first() else {
            return;
        };
        if self.message.is_none() {
            let more = if found.len() > 1 { " and more" } else { "" };
            let room = self.status().columns();
            let room = room.saturating_sub("Down: ".len() + more.len());
            self.suggestion_hint = Some(status_message(
                &admission,
                format_args!("Down: {}{more}", shown::address(first.url.as_str(), room)),
                "Down: suggestions from the history",
            ));
        }
        self.typed = td_alloc::BudgetString::copy(&self.window_budget, self.address.text()).ok();
        self.gesture.cancel();
        self.suggestions = Some(found);
        self.refresh_hover();
    }

    /// Puts the next suggestion, or the one before, in the address row,
    /// `Up` from the first giving back what was typed: whether there
    /// were suggestions to step through.
    fn step_suggestion(&mut self, forward: bool) -> bool {
        let Some(found) = &self.suggestions else {
            return false;
        };
        let last = found.len().saturating_sub(1);
        let at = match (self.suggested, forward) {
            (None, true) => Some(0),
            (Some(at), true) => Some(at.saturating_add(1).min(last)),
            (Some(0), false) | (None, false) => None,
            (Some(at), false) => Some(at.saturating_sub(1)),
        };
        let columns = self.status().columns();
        let (text, said) = match at.and_then(|at| found.get(at)) {
            Some(chosen) => (
                chosen.url.as_str(),
                if chosen.title.is_empty() {
                    let room = columns.saturating_sub("5 of 5: ".len());
                    shown::address(chosen.url.as_str(), room)
                } else {
                    shown::address(chosen.title.as_str(), usize::MAX)
                },
            ),
            None => match &self.typed {
                Some(typed) => (typed.as_str(), shown::address("what was typed", usize::MAX)),
                None => return true,
            },
        };
        let shown = self.address.set_text(text).is_ok();
        let message = match at {
            Some(at) if shown => status_message(
                &self.window_budget,
                format_args!("{} of {}: {said}", at.saturating_add(1), found.len()),
                "a suggestion from the history",
            ),
            _ if shown => Cow::Borrowed("what was typed"),
            _ => Cow::Borrowed("the suggestion does not fit the address row"),
        };
        self.suggestion_hint = Some(message);
        self.suggested = at;
        true
    }

    /// Lets the suggestions go, the address row left as it is.
    fn let_suggestions_go(&mut self) {
        let visible = self.suggestions.take().is_some();
        self.suggestion_hint = None;
        if visible {
            self.refresh_hover();
        }
        self.suggested = None;
        self.typed = None;
    }

    /// Shows the history page (`Ctrl+H`, DESIGN.md §6, "Pages of
    /// td-web's own"), the page shown before it a step back.
    fn show_history(&mut self) {
        let Ok(profile) = &self.profile else {
            self.message = Some(Cow::Borrowed("no history is kept"));
            return;
        };
        let Ok(markup) = pages::history(profile, &self.window_budget) else {
            self.message = Some(Cow::Borrowed("no memory for the history page"));
            return;
        };
        let doc = self
            .renderer
            .own_markup("History", markup.as_str(), self.want());
        drop(markup);
        self.show_own(doc);
    }

    /// The profile bookmarks are kept in, or the status row says why
    /// there is none: a window started private, or with no profile.
    fn bookmark_profile(&mut self) -> Option<BudgetShared<Profile>> {
        match &self.profile {
            Ok(profile) => match profile.try_clone() {
                Ok(profile) => Some(profile),
                Err(_) => {
                    self.message = Some(Cow::Borrowed("no memory for the bookmarks"));
                    None
                }
            },
            Err(Unkept::Private) => {
                self.message = Some(Cow::Borrowed("a window started private keeps no bookmarks"));
                None
            }
            Err(_) => {
                self.message = Some(Cow::Borrowed("no bookmarks are kept: there is no profile"));
                None
            }
        }
    }

    /// The page shown's URL as a bookmark keeps it, into `out`.
    fn page_address<'o>(&self, out: &'o mut [u8; td_url::MAX_URL]) -> Option<&'o str> {
        let url = self.current.visible_url()?;
        td_alloc::format_into(
            out,
            format_args!("{}{}", url.origin(), url.path_and_query()),
        )
        .ok()
    }

    /// Keeps the page shown as a bookmark, in no folder, or lets its
    /// bookmark go (`Ctrl+D`, DESIGN.md §6, "Bookmarks").
    fn toggle_bookmark(&mut self) {
        if self.suggested.is_some() {
            if let Some(text) = &self.typed {
                let _ = self.address.set_text(text.as_str());
            } else {
                self.show_address();
            }
        }
        self.let_suggestions_go();
        // The folder row files the bookmark this may let go: it closes.
        if self.focus == Focus::Folder {
            self.filing = None;
            self.focus = Focus::Page;
        }
        let Some(profile) = self.bookmark_profile() else {
            return;
        };
        let mut address = [0u8; td_url::MAX_URL];
        let Some(url) = self.page_address(&mut address) else {
            self.message = Some(Cow::Borrowed("no page to keep"));
            return;
        };
        let title = self.current.doc.title.as_deref().unwrap_or_default();
        self.message = Some(Cow::Borrowed(match bookmarks::find(&profile, url) {
            Some(id) => match bookmarks::remove(&profile, id) {
                Forgetting::Done => "the bookmark is let go",
                Forgetting::Owed => {
                    "the bookmark is let go, but it stays in the profile's file until a rewrite \
                     the disk refused; tried again"
                }
                Forgetting::Refused => "the bookmark could not be let go: the profile refused",
            },
            None => match bookmarks::add(&profile, &self.window_budget, title, url) {
                Ok(()) => "bookmarked; Ctrl+Shift+D files it in a folder",
                Err(bookmarks::Refusal::Full) => "not bookmarked: the bookmarks are full",
                Err(bookmarks::Refusal::Address) => "not bookmarked: not an http or https page",
                Err(bookmarks::Refusal::Profile) => "not bookmarked: the profile refused",
            },
        }));
    }

    /// The folder row for the page shown's bookmark, made first if there
    /// is none (`Ctrl+Shift+D`): its folder's name, selected.
    fn open_folder(&mut self) {
        let Some(profile) = self.bookmark_profile() else {
            return;
        };
        let mut address = [0u8; td_url::MAX_URL];
        let Some(url) = self.page_address(&mut address) else {
            self.message = Some(Cow::Borrowed("no page to file"));
            return;
        };
        let title = self.current.doc.title.as_deref().unwrap_or_default();
        let id = match bookmarks::find(&profile, url) {
            Some(id) => Some(id),
            None => bookmarks::add(&profile, &self.window_budget, title, url)
                .ok()
                .and_then(|()| bookmarks::find(&profile, url)),
        };
        let Some(id) = id else {
            self.message = Some(Cow::Borrowed("not bookmarked: the bookmarks are full"));
            return;
        };
        self.choose_folder(&profile, id);
    }

    fn choose_folder(&mut self, profile: &Profile, id: u64) {
        let folder = bookmarks::folder_of(profile, id, &self.window_budget);
        let _ = self
            .folders
            .set_text(folder.as_ref().map_or("", |folder| folder.as_str()));
        let _ = self.folders.act(Action::SelectAll);
        // A message would stand in the row's place.
        self.message = None;
        self.filing = Some(id);
        self.focus = Focus::Folder;
    }

    /// Files the bookmark in the folder the row names, none if empty.
    fn file_bookmark(&mut self) {
        self.focus = Focus::Page;
        let Some(id) = self.filing.take() else {
            return;
        };
        let Some(profile) = self.bookmark_profile() else {
            return;
        };
        let folder = self.folders.text();
        // As the row keeps it: a folder dropped is no folder named.
        let kept = bookmarks::kept_folder(folder.trim());
        self.message = Some(match bookmarks::file(&profile, id, folder) {
            Ok(()) if kept.is_empty() => Cow::Borrowed("the bookmark is in no folder"),
            Ok(()) => status_message(
                &self.window_budget,
                format_args!("the bookmark is in {kept}"),
                "the bookmark is filed",
            ),
            Err(bookmarks::Refusal::Full) => {
                Cow::Borrowed("the bookmark is not filed: the bookmarks are full")
            }
            Err(_) => Cow::Borrowed("the bookmark is not filed: the profile refused"),
        });
    }

    /// Shows the bookmarks page (`Ctrl+Shift+O`).
    fn show_bookmarks(&mut self) {
        let Some(profile) = self.bookmark_profile() else {
            return;
        };
        let Ok(markup) = pages::bookmarks(&profile, &self.window_budget) else {
            self.message = Some(Cow::Borrowed("no memory for the bookmarks page"));
            return;
        };
        let doc = self
            .renderer
            .own_markup("Bookmarks", markup.as_str(), self.want());
        drop(markup);
        self.show_own(doc);
    }

    /// Writes the bookmarks as a Netscape bookmarks file into Downloads
    /// (`Ctrl+Shift+X`), as a save is written (DESIGN.md §5, "Saving").
    fn export_bookmarks(&mut self) {
        let Some(profile) = self.bookmark_profile() else {
            return;
        };
        let budget = &self.window_budget;
        let file = match pages::netscape(&profile, budget) {
            Ok(Some(file)) => file,
            Ok(None) | Err(_) => {
                self.message = Some(Cow::Borrowed("not exported: no memory for the file"));
                return;
            }
        };
        let stored = save::downloads(budget, self.home.as_deref()).and_then(|directory| {
            save::store(budget, &directory, "bookmarks.html", file.as_bytes())
        });
        self.message = Some(match stored {
            Ok(stored) => status_message(
                budget,
                format_args!("exported the bookmarks into Downloads as {}", stored.name),
                "exported the bookmarks into Downloads",
            ),
            Err(why) => status_message(
                budget,
                format_args!("not exported: {why}"),
                "the bookmarks were not exported",
            ),
        });
    }

    /// Asks td-portal's file chooser for a bookmarks file to import
    /// (`Ctrl+Shift+I`), as a form's file input does, on a thread of its
    /// own; `settle_import` takes the answer.
    fn import_bookmarks(&mut self) {
        if self.bookmark_profile().is_none() {
            return;
        }
        if self.importing.is_some() {
            self.message = Some(Cow::Borrowed("a bookmarks file is being chosen already"));
            return;
        }
        if self.choosers.load(Ordering::SeqCst) > 0 {
            self.message = Some(Cow::Borrowed(STILL_ENDING));
            return;
        }
        let budget = &self.window_budget;
        let made = (|| {
            let gone = BudgetShared::new(budget, AtomicBool::new(false))?;
            let told = gone.try_clone()?;
            let ask = pick::Ask {
                multiple: false,
                room: bookmarks::MAX_IMPORT,
                site: td_alloc::BudgetString::copy(budget, "td-web's bookmarks")?,
            };
            Ok::<_, td_alloc::BudgetError>((
                gone,
                told,
                ask,
                budget.try_clone()?,
                self.choosers.try_clone()?,
            ))
        })();
        let Ok((gone, told, ask, budget, live)) = made else {
            self.message = Some(Cow::Borrowed(crate::files::Refusal::Memory.says()));
            return;
        };
        let (send, answer) = mpsc::channel();
        let picker = self.picker;
        self.choosers.fetch_add(1, Ordering::SeqCst);
        let live = LiveChooser(live);
        let spawned = std::thread::Builder::new().spawn(move || {
            let _live = live;
            let _ = send.send(picker.pick(&ask, &budget, &told));
        });
        match spawned {
            Ok(_) => {
                self.stop_task();
                self.importing = Some(Importing { answer, gone });
                self.message = Some(Cow::Borrowed(CHOOSING));
            }
            Err(_) => {
                self.message = Some(Cow::Borrowed(
                    "no file chosen: the chooser's thread could not start",
                ))
            }
        }
    }

    /// Takes a bookmarks file chosen to import, once it came, and adds
    /// its bookmarks: says how many, and how many it passed over.
    fn settle_import(&mut self) {
        let Some(importing) = &self.importing else {
            return;
        };
        let picked = match importing.answer.try_recv() {
            Ok(picked) => picked,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Picked::Refused("no file chosen: the chooser ended without an answer")
            }
        };
        self.importing = None;
        self.redraw = true;
        let files = match picked {
            Picked::Chosen(files) => files,
            Picked::Cancelled => {
                self.message = None;
                return;
            }
            Picked::Refused(why) => {
                self.message = Some(Cow::Borrowed(why));
                return;
            }
        };
        let Some(profile) = self.bookmark_profile() else {
            return;
        };
        let Some(text) = files
            .get(0)
            .and_then(|file| core::str::from_utf8(file.bytes()).ok())
        else {
            self.message = Some(Cow::Borrowed("not imported: the file is not UTF-8 text"));
            return;
        };
        let budget = &self.window_budget;
        let mut read = Ok(0);
        let added = bookmarks::add_all(&profile, budget, |put| {
            read = bookmarks::read_netscape(text, budget, |folder, title, url| {
                put(folder, title, url)
            });
        });
        self.message = Some(match (added, read) {
            (Ok(added), Ok(long)) => status_message(
                budget,
                format_args!(
                    "imported {} bookmark{}, {} passed over{}",
                    added.added,
                    if added.added == 1 { "" } else { "s" },
                    added.passed.saturating_add(long),
                    if added.full {
                        "; the bookmarks are full"
                    } else {
                        ""
                    }
                ),
                "imported the bookmarks",
            ),
            _ => Cow::Borrowed("not imported: the profile or memory refused"),
        });
    }

    /// Shows `doc`, a page of td-web's own, as a navigation would: what
    /// loads is stopped, and the page shown is a step back.
    fn show_own(&mut self, doc: Document) {
        self.end_loading();
        // A reader view gives its page back first, as a navigation's
        // start does, so the step back is the page's entry.
        self.leave_reader();
        // As a page arriving: the entry held on the paper a page let go
        // for a picture's room is the step back, else the page shown's;
        // `install` lets a prompt the page waited on go.
        let here = match self.current.held.take() {
            Some(held) => Some(held),
            None => self.leaving(),
        };
        if let Some(here) = here {
            push_bounded(&mut self.back, here);
        }
        self.forward.clear();
        self.install(doc, None, None, false);
        self.focus = Focus::Page;
    }

    /// Forgets the whole history (`Ctrl+Shift+Backspace`), and says how
    /// many pages went.
    fn forget_history(&mut self, admission: td_alloc::Alloc) {
        self.let_suggestions_go();
        let Ok(profile) = &self.profile else {
            self.message = Some(Cow::Borrowed("no history is kept"));
            return;
        };
        fetch::cache::Cache::retire(&mut self.page_cache);
        let result = history::forget(profile);
        if result.1 != Forgetting::Refused {
            self.checkpoint_failed = false;
        }
        self.message = match result {
            (_, Forgetting::Refused) => Some(Cow::Borrowed(
                "the history could not be forgotten: the profile refused",
            )),
            (_, Forgetting::Owed) => Some(Cow::Borrowed(
                "the history is forgotten, but its pages stay in the profile's file until a \
                 rewrite the disk refused; tried again",
            )),
            (0, Forgetting::Done) => Some(Cow::Borrowed("no history to forget")),
            (1, Forgetting::Done) => Some(Cow::Borrowed("forgot 1 page of the history")),
            (many, Forgetting::Done) => Some(status_message(
                &admission,
                format_args!("forgot {many} pages of the history"),
                "forgot the history",
            )),
        };
        // A list of td-web's own a parked tab kept may show what was
        // forgotten: each goes, its tab blank when shown again.
        loop {
            let list = self
                .tabs
                .parked_mut()
                .find_map(|parked| parked.kept.take_if(|kept| kept.page.doc.own_list));
            let Some(list) = list else {
                return;
            };
            self.let_go_current(list.page);
        }
    }

    /// Makes the window private, or not (`Ctrl+Shift+P`, DESIGN.md §6,
    /// "Private windows"): its cookies a jar of its own, empty, and its
    /// history steps let go either way, so the two are never mixed. A
    /// window started private stays so.
    fn toggle_private(&mut self) {
        if self.private {
            let Some(own) = self.cookies_aside.take() else {
                self.message = Some(Cow::Borrowed("this window was started private"));
                return;
            };
            // The private jar's cookies end here.
            self.cookies = own;
            self.provider = self.saved_provider;
            self.private = false;
            self.message = Some(Cow::Borrowed(
                "private browsing ended: its cookies are forgotten",
            ));
        } else {
            let (term, headers) = &self.private_terms;
            let Ok(fresh) = Cookies::shared(term, headers) else {
                // Its term full, perhaps with the last private jar a
                // fetch still holds.
                self.message = Some(Cow::Borrowed(
                    "not private: no room for a private jar while the last one's fetches end; \
                     try again",
                ));
                return;
            };
            self.cookies_aside = Some(std::mem::replace(&mut self.cookies, fresh));
            self.saved_provider = self.provider;
            self.private = true;
            self.message = Some(Cow::Borrowed(
                "private: a jar of its own, and no history or cookie kept",
            ));
        }
        fetch::cache::Cache::retire(&mut self.page_cache);
        self.downloads = menu::downloads::Downloads::default();
        if let Some(job) = &mut self.saving {
            job.visible = false;
        }
        if self.private {
            self.zooms_aside = std::mem::take(&mut self.zooms);
        } else {
            self.zooms = std::mem::take(&mut self.zooms_aside);
        }
        // Nothing of the mode left crosses into the other: the navigation
        // out is stopped and its answer dropped, the page shown let go with
        // its pictures still to come, its held entry and form body, and the
        // steps back and forward; every other tab, and every tab closed,
        // with its history, entry and form bodies (DESIGN.md, "Tabs").
        self.end_loading();
        self.storage.revoke_sites(&self.renderer);
        self.let_pending_go();
        let old = std::mem::replace(&mut self.current, Current::new(Document::blank(), None));
        self.let_go_current(old);
        // A page kept beside its reader view goes with it.
        if let Some((page, _)) = self.reading.take() {
            self.let_go_current(page);
        }
        self.gesture.cancel();
        self.hover = None;
        self.hover_image = None;
        self.back.clear();
        self.forward.clear();
        // Their kept pages, the closed tabs' among them, go on the render
        // thread first.
        self.evict_kept(usize::MAX);
        let before = self.tabs.len();
        self.tabs.close_others(drop);
        self.tab = None;
        self.storage.change_mode(self.private, &self.renderer);
        self.script_sites.change_mode(self.private);
        let _ = self.query.clear();
        self.tabs_counted(before);
        self.let_suggestions_go();
        self.show_title();
        self.show_address();
        self.focus = Focus::Address;
        self.redraw = true;
    }

    /// Forget cookies and Web Storage in both modes (DESIGN.md §6).
    fn forget_cookies(&mut self, admission: td_alloc::Alloc) {
        self.clear_behind();
        self.storage.forgetting(true);
        let mut forgot = self.cookies.forget();
        // In a private window, the window's own jar and its profile too.
        if let Some(own) = &self.cookies_aside {
            let also = own.forget();
            forgot.cookies = forgot.cookies.saturating_add(also.cookies);
            forgot.profile = forgot.profile.and(also.profile);
        }
        self.storage.clear(&self.renderer);
        self.storage.forgetting(false);
        self.message = match forgot.cookies {
            _ if forgot.profile == Forgetting::Refused => Some(Cow::Borrowed(FORGOT_IN_MEMORY)),
            _ if forgot.profile == Forgetting::Owed => Some(Cow::Borrowed(FORGOT_NOT_REWRITTEN)),
            0 if self.script => Some(Cow::Borrowed("forgot Web Storage")),
            1 if self.script => Some(Cow::Borrowed("forgot 1 cookie and Web Storage")),
            many if self.script => Some(status_message(
                &admission,
                format_args!("forgot {many} cookies and Web Storage"),
                "forgot every cookie and Web Storage",
            )),
            0 => Some(Cow::Borrowed("no cookies to forget")),
            1 => Some(Cow::Borrowed("forgot 1 cookie")),
            many => Some(status_message(
                &admission,
                format_args!("forgot {many} cookies"),
                "forgot every cookie",
            )),
        };
    }

    fn key(&mut self, chord: &str, clipboard: &mut dyn Clipboard) {
        // A focused text field takes its keys before the window's.
        if self.focus == Focus::Page && self.field_key(chord, clipboard) {
            self.page_used();
            return;
        }
        if self.tab_key(chord) {
            return;
        }
        match chord {
            "C-l" | "F6" => {
                self.focus = Focus::Address;
                let _ = self.address.act(Action::SelectAll);
                return;
            }
            "C-i" => return self.open_site(None),
            "C-," => return self.open_settings(),
            "C-j" => return self.open_downloads(),
            "C-k" => return self.start_search(),
            "F10" => return self.open_menu(),
            "C-+" | "C-=" => return self.zoom(zoom::Step::In),
            "C--" => return self.zoom(zoom::Step::Out),
            "C-0" => return self.zoom(zoom::Step::Reset),
            "C-r" | "F5" => return self.reload(),
            "M-Left" => return self.step(Motion::Back),
            "M-Right" => return self.step(Motion::Forward),
            "C-q" => {
                self.quit = true;
                return;
            }
            "C-f" => return self.open_find(),
            "C-g" | "F3" => return self.step_find(true),
            "C-S-g" | "S-F3" => return self.step_find(false),
            "C-u" => return self.view_source(),
            "C-M-r" => return self.toggle_reader(),
            "C-S-e" => return self.open_encoding(),
            "C-c" => return self.copy(clipboard),
            "C-s" => return self.save(td_alloc::Alloc::UNLIMITED),
            "C-o" => return self.open_pdf(),
            "C-S-Delete" => return self.forget_cookies(td_alloc::Alloc::UNLIMITED),
            "C-S-Backspace" => return self.forget_history(td_alloc::Alloc::UNLIMITED),
            "C-h" => return self.show_history(),
            "C-d" => return self.toggle_bookmark(),
            "C-S-d" => return self.open_folder(),
            "C-S-o" => return self.show_bookmarks(),
            "C-S-i" => return self.import_bookmarks(),
            "C-S-x" => return self.export_bookmarks(),
            "C-S-p" => return self.toggle_private(),
            "C-S-b" => return self.toggle_blocking(),
            "C-S-j" => return self.toggle_site_scripts(),
            "F8" => return self.toggle_body(),
            "F9" => return self.toggle_styles(),
            _ => {}
        }
        match self.focus {
            Focus::Folder => match chord {
                "Return" => self.file_bookmark(),
                "Escape" => {
                    self.filing = None;
                    self.focus = Focus::Page;
                }
                _ => {
                    Self::edit(
                        &mut self.folders,
                        chord,
                        clipboard,
                        &self.window_budget,
                        &mut self.message,
                    );
                }
            },
            Focus::Encoding => match chord {
                "Return" => self.choose_encoding(),
                "Escape" => self.focus = Focus::Page,
                _ => {
                    Self::edit(
                        &mut self.encodings,
                        chord,
                        clipboard,
                        &self.window_budget,
                        &mut self.message,
                    );
                }
            },
            Focus::Address => match chord {
                "Return" => self.submit_address(),
                "Escape" => {
                    self.let_suggestions_go();
                    self.show_address();
                    self.focus = Focus::Page;
                }
                "Down" if self.step_suggestion(true) => {}
                "Up" if self.step_suggestion(false) => {}
                "Tab" | "Down" => {
                    self.let_suggestions_go();
                    self.focus = Focus::Page;
                }
                _ => {
                    let edited = Self::edit(
                        &mut self.address,
                        chord,
                        clipboard,
                        &self.window_budget,
                        &mut self.message,
                    );
                    if matches!(edited, Edited::Changed) {
                        self.suggest(td_alloc::Alloc::UNLIMITED);
                    }
                }
            },
            Focus::Find => {
                match chord {
                    "Return" | "S-Return" => return self.step_find(chord == "Return"),
                    "Escape" => self.focus = Focus::Page,
                    _ => {
                        if Self::edit(
                            &mut self.query,
                            chord,
                            clipboard,
                            &self.window_budget,
                            &mut self.message,
                        ) == Edited::Changed
                        {
                            self.query_changed();
                        }
                    }
                }
                self.refresh_hover();
            }
            Focus::Page => {
                // Stopping a load is not using the page.
                if chord != "Escape" {
                    self.page_used();
                }
                self.page_key(chord);
            }
        }
    }

    /// A pasted text's first line into the focused row; on the page, into
    /// the focused text field or area, else the address row, which takes
    /// the focus.
    fn paste(&mut self, text: &str) {
        if self.focus == Focus::Page && self.current.field.is_some() {
            self.page_used();
            return self.field_paste(text);
        }
        let line = text.lines().next().unwrap_or_default();
        match self.focus {
            Focus::Find => {
                if self.query.paste(line) == Ok(Outcome::Changed) {
                    self.query_changed();
                }
            }
            Focus::Address => self.paste_address(line),
            Focus::Encoding => {
                let _ = self.encodings.paste(line);
            }
            Focus::Folder => {
                let _ = self.folders.paste(line);
            }
            Focus::Page => {
                self.focus = Focus::Address;
                let _ = self.address.act(Action::SelectAll);
                self.paste_address(line);
            }
        }
    }

    fn pointer(&mut self, phase: PointerPhase, x: i64, y: i64, extend: bool, behind: bool) {
        if self.address_motion(phase, x, y) || self.find_motion(phase, x, y) {
            return;
        }
        match phase {
            PointerPhase::Press => self.press(x, y, extend, behind),
            PointerPhase::Move => self.drag(x, y),
            PointerPhase::Release => self.release(x, y),
        }
    }

    /// A press: in the address row, its caret; on the tab strip, a tab
    /// shown or closed; on the page, a click, a drag or a double or
    /// triple click begins, Shift extending the selection from its
    /// anchor, Control (`behind`) opening a link clicked in a tab behind.
    fn press(&mut self, x: i64, y: i64, extend: bool, behind: bool) {
        let mut gesture = std::mem::replace(&mut self.gesture, Pointer::new(MULTI_CLICK_MS));
        if self.navigation_press(x, y) {
            return;
        }
        if self.address_rect().contains(x, y) {
            self.address_press(x, y, extend);
            return;
        }
        self.let_suggestions_go();
        if let Some(strip) = self.strip().filter(|strip| strip.rect().contains(x, y)) {
            match strip.hit(x, y) {
                Some(TabHit::Select(at)) => self.pressed = Some(navigation::Hit::Tab(at)),
                Some(TabHit::Close(at)) => self.close_tab_at(at),
                None => {}
            }
            return;
        }
        if !self.page_rect().contains(x, y) {
            return;
        }
        self.focus = Focus::Page;
        self.page_used();
        let link = self.link_at(x, y);
        let pane = self.pane();
        let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        else {
            return;
        };
        let summary = link
            .and_then(|at| self.current.view.ring(&laid).get(at))
            .is_some_and(|&(id, _)| laid.tree().is_summary(id));
        let label = if link.is_none() || summary {
            self.current
                .view
                .node_at(&laid, measure, &pane, x, y)
                .and_then(|hit| crate::forms::labelled(laid.tree(), hit))
                .filter(|&id| self.current.view.index_of(&laid, id).is_some())
        } else {
            None
        };
        gesture.press(
            &mut self.current.view,
            &laid,
            measure,
            &pane,
            Press {
                at: (x, y),
                extend,
                now: self.clock.now(),
            },
            |view, item| {
                link.filter(|_| !summary || label.is_none())
                    .map(|at| Target::Link(at, behind))
                    .or_else(|| {
                        unlinked_image(&laid, item, view, &pane, (x, y))
                            .map(|node| Target::Image(node, behind))
                    })
                    .or_else(|| label.map(Target::Label))
            },
        );
        self.gesture = gesture;
    }

    fn drag(&mut self, x: i64, y: i64) {
        self.gesture.motion((x, y), self.scale());
        self.reselect();
    }

    fn release(&mut self, x: i64, y: i64) {
        if let Some(hit) = self.pressed.take() {
            self.navigation_release(hit, x, y);
            return;
        }
        self.drag(x, y);
        let Some(click) = self.gesture.release((x, y), self.clock.now()) else {
            return;
        };
        if self.current.doc.script.is_some() {
            self.script_click(click, x, y);
        } else {
            self.activate(click, x, y);
        }
    }

    fn activate(&mut self, click: Click<Target>, x: i64, y: i64) {
        match click {
            Click::Activate(Target::Label(node)) => {
                self.current.keyboard_focus = false;
                self.focus_control(node);
                if self.focused() == Some(node) && !self.press_button(node) {
                    self.act_on_control(node, ControlAct::Toggle);
                }
            }
            Click::Activate(Target::Link(link, behind)) => {
                self.current.keyboard_focus = false;
                // A control clicked is focused and acted on, not followed.
                let control = self.current.laid().and_then(|laid| {
                    let &(node, _) = self.current.view.ring(laid).get(link)?;
                    let document = laid.tree().document();
                    (td_page::controls::ringed(document, node) || laid.tree().is_summary(node))
                        .then_some(node)
                });
                match control {
                    Some(node) => {
                        self.current.view.focus = Some(link);
                        // A submit button clicked submits its form.
                        if !self.press_button(node) {
                            self.act_on_control(node, ControlAct::Click);
                        }
                        // A text field clicked takes its caret where
                        // clicked, read through the scroll it was painted
                        // with: its caret's if it was being edited, else
                        // none.
                        let painted = self
                            .current
                            .field
                            .as_ref()
                            .filter(|field| field.node == node)
                            .map_or(0, |field| field.entry.caret());
                        // A submission refused focused another control,
                        // perhaps scrolling: the click's point is not in it.
                        let moved = self.focused() != Some(node);
                        self.track_field();
                        if !moved {
                            self.place_in_field(x, y, painted);
                        }
                    }
                    // A link clicked takes the focus as it is followed,
                    // so a field focused before leaves it.
                    None => {
                        self.current.view.focus = Some(link);
                        self.follow_link(link, behind);
                    }
                }
            }
            // A click on nothing focusable takes the focus off what had
            // it, as browsers blur: a field leaves, a shown password is
            // masked again.
            Click::Activate(Target::Image(image, behind)) => {
                self.current.view.focus = None;
                self.follow_src(image, behind);
            }
            Click::Plain => self.current.view.focus = None,
        }
    }

    fn drag_scroll(&mut self, now: u64) {
        let Some(lines) = self.gesture.scroll_due(&self.pane(), now) else {
            return;
        };
        let before = (self.current.view.y, self.current.view.selection);
        self.scroll(isize::try_from(lines).unwrap_or(0));
        self.reselect();
        if (self.current.view.y, self.current.view.selection) != before {
            self.redraw = true;
        }
    }

    fn reselect(&mut self) {
        if !self.gesture.held() {
            return;
        }
        let pane = self.pane();
        if let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        {
            self.gesture
                .reselect(&mut self.current.view, &laid, measure, &pane);
        }
    }

    fn link_at(&mut self, x: i64, y: i64) -> Option<usize> {
        let pane = self.pane();
        let (laid, measure) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)?;
        let laid = laid.try_clone().ok()?;
        self.current.view.link_at(&laid, measure, &pane, x, y)
    }

    /// The status row's line as it is painted, its addresses cut to fit.
    fn status_text(&self) -> Cow<'_, str> {
        self.try_status_text(&self.window_budget, self.status().columns())
            .unwrap_or_else(|partial| partial)
    }

    /// The cells a message has left for an address after `before`, with
    /// one for the mark that cuts what follows the address.
    fn status_room(&self, before: &str) -> usize {
        let used = before.chars().count() + 1;
        self.status().columns().saturating_sub(used)
    }

    /// The window can show a partial status after refusal. A control reply
    /// needs the complete line or a limit error, and takes it uncut.
    fn try_status_text(
        &self,
        budget: &td_alloc::Budget,
        columns: usize,
    ) -> Result<Cow<'_, str>, Cow<'_, str>> {
        if self.slow && self.warn_script() {
            return Ok(Cow::Borrowed("Slow page script. Escape stops it."));
        }
        if self.message.is_none() {
            if let Some(text) = self.draft_status() {
                return Ok(Cow::Borrowed(text));
            }
            if let Some(hint) = self.search_hint() {
                return Ok(Cow::Borrowed(hint));
            }
        }
        if let Some(message) = self.message.as_ref().or(self.suggestion_hint.as_ref()) {
            return Ok(Cow::Borrowed(message));
        }
        if let Some(loading) = &self.loading {
            let styles = if loading.styling { "styles of " } else { "" };
            let (mut whole, mut cut) = ([0u8; MAX_ADDRESS], [0u8; MAX_ADDRESS]);
            let url = address::address_text(&loading.url, None, &mut whole, &mut cut);
            let room = columns.saturating_sub("loading ".len() + styles.len());
            let shown = shown::address(url, room);
            return td_alloc::format_in(budget, format_args!("loading {styles}{shown}"))
                .map(Cow::Owned)
                .map_err(|_| Cow::Borrowed("loading"));
        }
        if let Some(job) = &self.saving {
            if job.visible
                && job.state.phase.load(Ordering::SeqCst) == FETCHING
                && job.state.written.load(Ordering::Acquire) != usize::MAX
            {
                let mut buffer = [0; 144];
                return td_alloc::string_in(budget, job.state.detail(&mut buffer))
                    .map(Cow::Owned)
                    .map_err(|_| Cow::Borrowed("saving in Downloads"));
            }
            return Ok(Cow::Borrowed("saving in Downloads"));
        }
        let shown = |link: Option<usize>| link.and_then(|link| self.link_shown(link));
        // The hovered link's, else the focused one's: a control has none.
        if let Some(link) = shown(self.hover)
            .or_else(|| shown(self.current.view.focus))
            .or_else(|| self.hover_image.and_then(|image| self.src_shown(image)))
        {
            let (mut whole, mut cut) = ([0u8; MAX_ADDRESS], [0u8; MAX_ADDRESS]);
            return match &link {
                ShownAddress::Fetched(url, fragment) if columns != usize::MAX => {
                    let text =
                        address::address_text(url, fragment.as_deref(), &mut whole, &mut cut);
                    let shown = shown::address(text, columns);
                    td_alloc::format_in(budget, format_args!("{shown}"))
                }
                // Asked for whole, or an address that resolves to no page.
                _ => td_alloc::format_in(budget, format_args!("{link}")),
            }
            .map(Cow::Owned)
            .map_err(|_| Cow::Borrowed(""));
        }
        if self.checkpoint_failed && !self.private && self.suggestions.is_none() {
            return Ok(Cow::Borrowed("could not update saved tabs, will retry"));
        }
        let doc = &self.current.doc;
        let mut out = String::new();
        let mut complete = true;
        let used = std::cell::Cell::new(0);
        let mut add_part = |part: fmt::Arguments<'_>| {
            let gap = if out.is_empty() { "" } else { " · " };
            if td_alloc::write_fmt_in(budget, &mut out, format_args!("{gap}{part}")).is_err() {
                complete = false;
            }
            used.set(out.chars().count());
        };
        if doc.status != 0 && !(200..300).contains(&doc.status) {
            add_part(format_args!("status {}", doc.status));
        }
        if self.current.relayout.is_some() {
            add_part(format_args!("laying out"));
        }
        if let Some(laid) = self.current.laid() {
            // Said only of a page not shown whole.
            let (bottom, lines) = self.current.view.bottom(laid, &self.pane());
            if bottom < lines || self.current.view.y > 0 {
                add_part(format_args!("{bottom} of {lines} lines"));
            }
        }
        if let Some(note) = &doc.note {
            add_part(format_args!("{note}"));
        }
        if self.blocking.unavailable() {
            add_part(format_args!(
                "blocking unavailable: no room for the filter lists' index"
            ));
        }
        let blocked = self.current.tally.as_ref().map_or(0, Tally::count);
        if blocked > 0 {
            let requests = if blocked == 1 { "request" } else { "requests" };
            add_part(format_args!(
                "{blocked} {requests} blocked; Ctrl+Shift+B lets the site's through"
            ));
        }
        if let Some(said) = self
            .current
            .tally
            .as_ref()
            .and_then(|tally| tally.scripts().status())
        {
            add_part(format_args!("{said}"));
        }
        if let Some(url) = doc.url.as_ref() {
            let host = url.destination.host.as_str();
            let room = |before: &str| {
                let used = used.get() + before.chars().count() + 1;
                columns.saturating_sub(used)
            };
            if self.blocking.is_off(host) {
                let host = shown::address(host, room(" · blocking off for "));
                add_part(format_args!("blocking off for {host} (Ctrl+Shift+B)"));
            }
            if self.script_sites.is_off(url) {
                let scheme = if url.https { "https" } else { "http" };
                let host = shown::address(host, room(" · script off for https://"));
                add_part(format_args!(
                    "script off for {scheme}://{host} (Ctrl+Shift+J)"
                ));
            }
        }
        if let Some(page) = doc.page() {
            let notes = page.notes;
            if notes.omitted > 0 {
                let were = if notes.omitted == 1 { "was" } else { "were" };
                add_part(format_args!(
                    "{} of the page's style sheets {were} not applied",
                    notes.omitted
                ));
            }
            if notes.late > 0 {
                let sheets = if notes.late == 1 { "sheet" } else { "sheets" };
                add_part(format_args!(
                    "{} style {sheets} did not come in time; Ctrl+R asks again",
                    notes.late
                ));
            }
            let laid = self.current.laid();
            let drawn = |node| drawn_in(laid, node);
            if let Some(count) = self.current.pictures.as_ref().map(|p| p.count(drawn)) {
                if count.out {
                    add_part(format_args!(
                        "loading pictures, {} of {} shown",
                        count.shown, count.of
                    ));
                } else if count.not > 0 {
                    let are = if count.not == 1 { "is" } else { "are" };
                    let again = if count.stopped {
                        "; Ctrl+R asks again"
                    } else {
                        ""
                    };
                    if count.of == 1 {
                        add_part(format_args!("the page's picture is not shown{again}"));
                    } else {
                        add_part(format_args!(
                            "{} of the page's {} pictures {are} not shown{again}",
                            count.not, count.of
                        ));
                    }
                }
            }
            if let Some(limit) = notes.styles {
                add_part(format_args!("the page's styles were refused ({limit})"));
            }
            if let Some(limit) = notes.text {
                add_part(format_args!(
                    "the page was too large to lay out ({limit}); shown as text"
                ));
            }
            if let Some(shown) = notes.shown {
                let part = if shown.part { ", the last in part" } else { "" };
                add_part(format_args!(
                    "{} of its {} lines are shown{part}",
                    shown.lines, shown.of
                ));
            }
            // Of the layout shown, which a refused relayout keeps.
            let styles = page
                .laid
                .as_ref()
                .map_or(self.current.styles, |laid| laid.want.styles);
            if !styles {
                add_part(format_args!("without the page's styles (F9)"));
            }
            if let Some(laid) = &page.laid {
                let cut = laid.layout.cuts.lines;
                if cut > 0 {
                    add_part(format_args!(
                        "{cut} unwrapped lines are cut at {} characters",
                        td_layout::MAX_LINE_SCALARS
                    ));
                }
            }
        }
        if self.reading.is_some() {
            add_part(format_args!("reader view; Ctrl+Alt+R shows the page"));
        }
        if self.current.kept {
            add_part(format_args!("the page could not be laid out again"));
        }
        if self.current.cut {
            add_part(format_args!("the page was painted in part"));
        }
        if doc.url.is_none() && matches!(doc.body, Body::Blank) {
            add_part(format_args!("Ctrl+L for an address, F1 for the keys"));
        }
        if complete {
            Ok(out.into())
        } else {
            Err(out.into())
        }
    }
}

fn push_bounded(list: &mut Vec<Entry>, entry: Entry) {
    if list.len() >= MAX_HISTORY {
        list.remove(0);
    }
    list.push(entry);
}

const PAGE_KEYS: &[(&str, &str)] = &[
    ("Tab, Shift+Tab", "next or previous link, disclosure summary or form control"),
    (
        "Return",
        "follow the focused link, toggle a disclosure summary, press a button, send a text field's form, break a text area's line, or press a file input",
    ),
    (
        "Space (control)",
        "toggle the focused check box or disclosure summary, check the radio button, press a button or a file input",
    ),
    (
        "Up, Down (select)",
        "the focused select's option before or after",
    ),
    (
        "Ctrl+Shift+H (password)",
        "show or mask the focused password's characters",
    ),
    ("Space, PageDown, PageUp", "page down or up"),
    ("Left, Right", "across a page wider than the pane"),
    ("Home, End", "top or bottom"),
    ("/, Ctrl+F", "find in the page, then n and N for next and previous"),
    ("Ctrl+G, F3", "next match, with Shift the previous match"),
    (
        "drag, double or triple click",
        "select text, a word or a paragraph",
    ),
    ("Shift+click", "extend the selection"),
    (
        "Shift+arrows",
        "extend it a character or paragraph; with Ctrl a word",
    ),
    ("Ctrl+A", "select the page"),
    (
        "Escape",
        "stop loading or a save before publication, else clear focus, find and selection",
    ),
];
const BROWSER_KEYS: &[(&str, &str)] = &[
    ("F10", "the browser menu"),
    ("Ctrl+L, F6", "the address"),
    ("Ctrl+K", "search the web"),
    ("Ctrl+J", "downloads"),
    ("Ctrl+,", "browser settings"),
    ("Ctrl+I", "site information, storage and cookies"),
    (
        "Ctrl++, Ctrl+-, Ctrl+0",
        "zoom in, out or reset, or Ctrl+wheel to zoom",
    ),
    ("Alt+Left, Alt+Right", "back, forward"),
    ("Ctrl+R, F5", "reload"),
    (
        "Ctrl+C",
        "copy the selection, else the link's or page's address",
    ),
    ("Ctrl+S", "save the document in Downloads"),
    ("Ctrl+O", "open a PDF td-web does not show in td-pdf-view"),
    ("Ctrl+U", "the page's source in a new tab"),
    (
        "Ctrl+Alt+R",
        "the page's main text alone, or the page again",
    ),
    ("Ctrl+Shift+E", "the encoding the page is decoded in"),
    ("Ctrl+Shift+Delete", "forget every cookie and Web Storage"),
    ("Ctrl+H", "the history"),
    ("Ctrl+Alt+H", "search history"),
    ("Ctrl+Alt+B", "manage bookmarks"),
    ("Ctrl+Delete", "twice in bookmarks to remove"),
    ("Ctrl+D", "bookmark the page, or let its bookmark go"),
    ("Ctrl+Shift+D", "file the page's bookmark in a folder"),
    ("Ctrl+Shift+O", "the bookmarks"),
    (
        "Ctrl+Shift+I, Ctrl+Shift+X",
        "import a bookmarks file, export one into Downloads",
    ),
    (
        "Ctrl+Shift+Backspace",
        "forget history and stop restoring tabs",
    ),
    (
        "Ctrl+Shift+P",
        "a private window: no history, a jar of its own, or not",
    ),
    (
        "Ctrl+Shift+B",
        "blocking off for the page's site, or on again",
    ),
    (
        "Ctrl+Shift+J",
        "toggle JavaScript for this site unless started with --no-script",
    ),
    ("F8", "body text in Sans or Serif"),
    ("F9", "the page without its own styles, or with them"),
    ("Ctrl+T", "a new tab"),
    ("Ctrl+Shift+A", "search open tabs"),
    ("Ctrl+Alt+P", "pin or unpin this tab"),
    ("Ctrl+Alt+D", "duplicate this page in a new tab"),
    (
        "Ctrl+Alt+Y",
        "ask Super+A for a draft in an empty text field",
    ),
    (
        "Ctrl+Alt+I",
        "insert a reviewed draft without pressing Enter",
    ),
    ("Ctrl+Tab, Ctrl+Shift+Tab", "next or previous tab"),
    ("Ctrl+1..Ctrl+8, Ctrl+9", "that tab, or the last"),
    (
        "Ctrl+click, middle click, Ctrl+Return",
        "open a link and start loading it in a background tab",
    ),
    ("Ctrl+W", "close the tab; the window with its last"),
    ("Ctrl+Shift+T", "open the last tab closed again"),
    ("Ctrl+Q", "close the window"),
];

impl Handler for App {
    fn theme_changed(&mut self, theme: &'static td_ui::theme::Theme) {
        self.follow_theme(theme);
    }

    fn app_id(&self) -> &str {
        "td-web"
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn control_wheel(
        &mut self,
        rows: isize,
        columns: isize,
        clipboard: &mut dyn Clipboard,
    ) -> Flow {
        if rows == 0 || self.menu.is_some() || self.switcher.is_some() || self.prompted() {
            return self.input(Input::Wheel { rows, columns }, clipboard);
        }
        // This synthetic shortcut does not release a physical key.
        let held = self.menu_key;
        let flow = self.input(
            Input::Key {
                chord: if rows < 0 { "C-+" } else { "C--" },
                repeat: false,
            },
            clipboard,
        );
        self.menu_key = held;
        flow
    }

    fn input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> Flow {
        if self.passkey.is_some() {
            self.key_input(input);
            return self.flow();
        }
        if self.stale_search_paste(input, clipboard)
            || self.menu_input(input, clipboard)
            || self.switcher_input(input, clipboard)
        {
            self.rest_address();
            self.interaction_changed();
            return self.flow();
        }
        // The editor as the focus stands before this input, whatever moved
        // it since the last.
        self.track_field();
        if self.draft_input(input) {
            return self.flow();
        }
        // An act of the person's other than a key lets a waiting
        // submission go unsent: a press, the wheel, a paste, a context
        // click. Its prompt is then replaced at once, whatever the arm
        // below does, so no prompt is shown that nothing answers.
        let acts = matches!(
            input,
            Input::Pointer {
                phase: PointerPhase::Press,
                ..
            } | Input::Wheel { .. }
                | Input::Paste(_)
                | Input::PasteImage { .. }
                | Input::Context { .. }
        );
        let escape = matches!(
            input,
            Input::Key {
                chord: "Escape",
                ..
            }
        );
        let warned = escape && self.slow && self.warn_script();
        let page_escape = warned
            || escape
                && self.focus == Focus::Page
                && !self.prompted()
                && self.current.picking.is_none();
        match input {
            Input::CancelPointer
            | Input::Pointer {
                phase: PointerPhase::Press,
                ..
            } => self.pressed = None,
            // The compositor may grant focus after delivering a press.
            Input::Pointer { .. } | Input::Focus(true) => {}
            // Intervening input cancels activation, not the physical hold.
            _ if self.pressed.is_some() => self.pressed = Some(navigation::Hit::Disabled),
            _ => {}
        }
        if self.pending_field_input(&input) {
            self.message = Some(Cow::Borrowed("wait for the field to take focus"));
            self.redraw = true;
            return self.flow();
        }
        if let Input::Key { chord, repeat } = input {
            if self.script_key(chord, repeat) || self.queue_history_key(chord) {
                self.redraw = true;
                return self.flow();
            }
        }
        // A toolbar gesture acts only on release. A same-document
        // traversal must preserve the session running the click.
        let toolbar = matches!(input,Input::Pointer{phase:PointerPhase::Press,x,y,..} if self.navigation_hit(x,y).is_some());
        if acts && toolbar {
            self.suppress_click();
        } else if acts || !page_escape && matches!(input, Input::Key { .. } | Input::CancelPointer)
        {
            self.supersede_click();
        }
        let unsent = acts && self.let_unsent();
        match input {
            Input::Key { .. } if warned => {
                self.slow = false;
                self.stop();
            }
            // A key held past the repeat delay repeats the press that
            // raised a prompt: never its answer, nor anything else while
            // it waits.
            Input::Key { repeat: true, .. } if self.prompted() => {}
            // A held `Ctrl+O` opens one viewer, not one a repeat.
            Input::Key {
                chord: "C-o" | "F10" | "C-M-p" | "C-M-d" | "C-S-a",
                repeat: true,
            } => {}
            Input::Key { chord, .. } => {
                // A submission waiting on the person is the next key's
                // only while its prompt is what the person sees: the
                // status row still says it and the page has the keys.
                // Then `Enter` sends it and any other key does not; else
                // it is let go and the key is the window's.
                let prompted = self.prompted();
                self.message = None;
                match self.current.pending.take() {
                    Some((waits, _)) if prompted => {
                        if chord == "Return" {
                            self.do_pending(waits);
                        } else {
                            self.message = Some(Cow::Borrowed("the form is not sent"));
                        }
                    }
                    _ => self.key(chord, clipboard),
                }
            }
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                extend,
                ..
            } if self.find_press(x, y, extend) => self.message = None,
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                follow,
            } => {
                if phase == PointerPhase::Press {
                    self.message = None;
                }
                self.pointer(phase, x, y, extend, follow);
            }
            Input::CancelPointer => {
                self.gesture.cancel();
            }
            Input::Wheel { rows, columns } => {
                self.message = None;
                self.scroll(rows);
                // A column across is a `Left` or `Right` press's cells.
                self.scroll_across((columns as i64).saturating_mul(ACROSS));
                self.refresh_hover();
                self.reselect();
            }
            Input::Resize(surface) => {
                self.surface = surface;
                self.current.fitted = PictureFit::Empty;
                self.relayout();
            }
            Input::Paste(text) => {
                self.message = None;
                self.paste(text);
            }
            Input::Context { x, y } => self.page_menu(x, y),
            Input::Close => self.quit = true,
            Input::Focus(focused) => {
                self.window_blurred = !focused;
                if focused {
                    return self.flow();
                }
                self.discard_page_keys();
                self.let_suggestions_go();
            }
            _ => return self.flow(),
        }
        if unsent {
            self.message = Some(Cow::Borrowed("the form is not sent"));
        }
        // The one place an input may have moved the focus onto a text
        // field or off it: its editor follows.
        self.track_field();
        // Suggestions are the address row's: they go when it loses the
        // focus, however it lost it.
        if self.focus != Focus::Address {
            self.let_suggestions_go();
        }
        self.rest_address();
        self.interaction_changed();
        self.redraw = true;
        self.flow()
    }

    fn poll(&mut self, now: u64) -> Flow {
        // What the tab shown made or laid since the last turn may want
        // the room a parked tab's page holds.
        self.evict_kept(self.keep_reserve);
        self.renderer.release();
        if self.passkey.is_some() {
            self.key_poll();
            return self.flow();
        }
        let had_task = self.current.task.is_some();
        self.settle_task();
        if self.passkey.is_some() {
            return self.flow();
        }
        if self.loading.is_some() {
            self.settle();
            self.redraw = true;
        }
        self.pictures();
        for tab in self.tabs.parked_mut() {
            if let Some(pictures) = tab.kept.as_mut().and_then(|k| k.page.pictures.as_mut()) {
                self.redraw |= pictures.take_icon();
            }
        }
        self.fonts();
        // How a viewer ended, said once the status row is not a prompt's.
        let ended = match self.prompted() {
            true => 0,
            false => self.viewers.ended.swap(0, Ordering::SeqCst),
        };
        if ended != 0 {
            self.message = Some(Cow::Borrowed(match ended {
                VIEWER_REFUSED => {
                    "td-pdf-view could not open it: encrypted, too large, or it does not open; \
                     Ctrl+S saves it"
                }
                _ => "td-pdf-view ended with an error",
            }));
            self.redraw = true;
        }
        // A profile refusing cookies, said once a run (DESIGN.md §6,
        // "Kept between runs").
        if !self.prompted() && self.cookies.unkept_once() {
            self.message = Some(Cow::Borrowed(cookies::UNKEPT_NOTICE));
            self.redraw = true;
        }
        if self.saving.is_some() {
            self.settle_save();
            self.redraw |= self.saving.is_none();
            if let Some(job) = self.saving.as_mut().filter(|job| job.visible) {
                let current = (
                    job.state.phase.load(Ordering::SeqCst),
                    job.state.written.load(Ordering::Acquire),
                );
                self.redraw |= current != job.progress;
                job.progress = current;
            }
            self.update_downloads();
        }
        if self.current.relayout.is_some() || self.current.again {
            self.settle_relayout();
        }
        self.drag_scroll(now);
        self.serve_control();
        self.take_links();
        self.settle_pick();
        self.settle_import();
        self.poll_behind();
        self.checkpoint(self.clock.now());
        if self.current.task.is_none() && (had_task || self.current.pending_hit_test) {
            self.track_field();
            // An observer of a hover restyle must not start another
            // hit test merely by completing its task.
            let hit_test = std::mem::take(&mut self.current.pending_hit_test);
            self.update_interaction(hit_test);
        }
        self.schedule_timer();
        self.refresh_due();
        let slow = self.warn_script();
        self.redraw |= self.slow != slow;
        self.slow = slow;
        let told = self.current.tally.as_ref().map_or(0, Tally::told);
        self.redraw |= self.current.told != told;
        self.current.told = told;
        // A poll may have moved the focus or given the page the keys
        // (a relayout, a link from outside, the control seam): the
        // editor follows.
        self.track_field();
        self.rest_address();
        self.flow()
    }

    fn wait_ms(&self, now: u64) -> u64 {
        if self.passkey.is_some() {
            return 40;
        }
        if self
            .current
            .doc
            .script
            .as_ref()
            .is_some_and(|s| s.downloads.recent())
        {
            return 1;
        }
        let wait = if self.gesture.drag_past(&self.pane()).is_some() {
            DRAG_SCROLL_MS
        } else if self.loading.is_some()
            || self.current.task.is_some()
            || self.saving.is_some()
            || self.background_busy()
            || self.current.relayout.is_some()
            || self.current.again
            || self.current.pictures.as_ref().is_some_and(Pictures::busy)
            || self.control.is_some()
        {
            LOADING_WAIT_MS
        } else if self.links.is_some() || self.current.picking.is_some() || now < self.viewer_watch
        {
            LINKS_WAIT_MS
        } else {
            IDLE_WAIT_MS
        };
        self.timer_wait()
            .into_iter()
            .chain(self.refresh_wait())
            .min()
            .map_or(wait, |timer| wait.min(timer.max(1)))
    }

    fn needs_redraw(&self) -> bool {
        self.redraw
    }

    fn describes_frame(&self) -> bool {
        !self.private
    }

    fn desktop_search(&mut self, query: &str, out: &mut td_ui::window::FrameText) {
        if self.passkey.is_none() {
            self.desktop_request(query, out);
        }
    }

    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.paint_described(raster, surface, None)
    }

    fn paint_described(
        &mut self,
        raster: &mut Raster<'_, '_>,
        surface: Surface,
        text: Option<&mut td_ui::window::FrameText>,
    ) -> Result<(), String> {
        if let Some(prompt) = self.passkey.as_mut() {
            let bounds = surface.bounds();
            fill(bounds, CHROME, bounds, &mut |d| raster.draw(d));
            if prompt.present(surface, raster).is_none() {
                self.finish_key_prompt(None);
                return Ok(());
            }
        } else {
            self.describe_frame(surface, raster, text);
        }
        self.redraw = false;
        Ok(())
    }

    /// A middle press: on a link, or an image in no link, it opens in a
    /// tab behind, as a Control press does; on a tab in the strip, it
    /// closes that tab; elsewhere it does nothing, pasting no primary
    /// selection (DESIGN.md, "Tabs").
    fn middle(&mut self, x: i64, y: i64) -> Flow {
        if self.passkey.is_some() {
            return self.flow();
        }
        self.discard_draft();
        if self.menu.take().is_some() || self.switcher.take().is_some() {
            self.refresh_hover();
            self.interaction_changed();
            self.redraw = true;
            return self.flow();
        }
        self.pressed = self.pressed.map(|_| navigation::Hit::Disabled);
        self.track_field();
        self.supersede_click();
        // A press, as `input` takes one: a waiting submission goes unsent.
        let unsent = self.let_unsent();
        self.message = None;
        if self.navigation_hit(x, y).is_some() {
            // Consume the press before testing an obscured tab or link.
        } else if let Some(strip) = self.strip().filter(|strip| strip.rect().contains(x, y)) {
            if let Some(TabHit::Select(at) | TabHit::Close(at)) = strip.hit(x, y) {
                self.close_tab_at(at);
            }
        } else if self.page_rect().contains(x, y) {
            // A form control in the ring has no address: it opens nothing.
            match self.link_at(x, y) {
                Some(link)
                    if self.current.doc.script.is_some() && !self.link_on_path(link, x, y) => {}
                Some(link) => self.follow_link(link, true),
                None if self.current.doc.script.is_some() => {}
                None => {
                    if let Some(image) = self.image_at(x, y) {
                        self.follow_src(image, true);
                    }
                }
            }
        }
        if unsent {
            self.message = Some(Cow::Borrowed("the form is not sent"));
        }
        self.track_field();
        self.interaction_changed();
        self.redraw = true;
        self.flow()
    }

    fn motion(&mut self, at: Option<(i64, i64)>) {
        if self.passkey.is_some() {
            return;
        }
        let before = self.pointed();
        self.pointer = at;
        if self.menu.is_some() {
            if let Some((x, y)) = at {
                self.menu_motion(x, y);
            }
            return;
        }
        let hover = (self.hover, self.hover_image);
        self.refresh_hover();
        self.interaction_changed();
        if before != self.pointed() || hover != (self.hover, self.hover_image) {
            self.redraw = true;
        }
    }

    fn keys(&self) -> Vec<Section> {
        vec![
            Section::new("Page", PAGE_KEYS),
            Section::new("Browser", BROWSER_KEYS),
        ]
    }

    fn take_show_keys(&mut self) -> bool {
        std::mem::take(&mut self.show_keys)
    }
}

/// What a frame is drawn on: the window's raster, or the seam's
/// recording of it (`control`), so the two draw one stream.
trait Canvas {
    fn draw(&mut self, draw: Draw);
    /// The fitted picture `id` names, its top left at `rect`'s, within
    /// `clip`, each of its pixels `factor` device pixels across.
    fn image(&mut self, clip: Rect, rect: Rect, id: u64, fitted: &Fitted, factor: usize);
    /// The page's own fonts its glyphs name (td-font's `PageFaces`); a
    /// recording, which keeps no glyph's pixels, takes none.
    fn set_page(&mut self, _page: &PageFaces) {}
}

impl Canvas for Raster<'_, '_> {
    fn draw(&mut self, draw: Draw) {
        Raster::draw(self, draw);
    }
    fn set_page(&mut self, page: &PageFaces) {
        Raster::set_page(self, page);
    }
    fn image(&mut self, clip: Rect, rect: Rect, _: u64, fitted: &Fitted, factor: usize) {
        self.image_scaled(clip, rect, fitted, factor);
    }
}

/// The id a picture shown as the page is drawn by, which no layout's
/// inline picture takes.
const PAGE_PICTURE: u64 = u64::MAX;
/// One recording id per tab in the same frame, above layout ids.
const FIRST_TAB_ICON: u64 = PAGE_PICTURE - MAX_TABS as u64;

impl App {
    fn tab_icon(&self, index: usize) -> Option<&Fitted> {
        let page = match self.tabs.iter().nth(index)? {
            Some(parked) => &parked.kept.as_ref()?.page,
            None => &self.current,
        };
        Some(page.pictures.as_ref()?.icon()?.picture())
    }

    /// The window at `surface` drawn on `canvas`: the address row, the
    /// page and the status row.
    fn frame(&mut self, surface: Surface, canvas: &mut dyn Canvas) {
        self.draw_frame(surface, canvas, None);
    }

    /// Whether observation stopped before the paint was complete.
    fn draw_frame(
        &mut self,
        surface: Surface,
        canvas: &mut dyn Canvas,
        report: Option<&mut dyn FnMut(paint::PageChar) -> bool>,
    ) -> bool {
        if self.passkey.is_some() {
            let bounds = surface.bounds();
            fill(bounds, CHROME, bounds, &mut |d| canvas.draw(d));
            return false;
        }
        let mut description_cut = false;
        if surface != self.surface {
            self.menu = None;
            self.switcher = None;
            self.surface = surface;
            self.current.fitted = PictureFit::Empty;
            self.relayout();
        }
        let bounds = surface.bounds();
        fill(bounds, CHROME, bounds, &mut |draw| canvas.draw(draw));
        let address = self.address_rect();
        self.rest_address();
        if let Some(entry) = TextEntry::new(surface, address) {
            self.paint_address(entry, canvas);
        }
        if let Some(strip) = self.strip() {
            let mut names = [const { [0u8; STRIP_NAME] }; MAX_TABS];
            let labels =
                self.tabs
                    .iter()
                    .enumerate()
                    .zip(&mut names)
                    .map(|((index, tab), name)| {
                        let icon = self.tab_icon(index).is_some();
                        let pinned = self.tabs.pinned(index);
                        let columns = strip.title_columns(index, icon).unwrap_or_default();
                        let columns = columns.saturating_sub(usize::from(pinned));
                        (self.strip_name(tab, columns, name), pinned, icon)
                    });
            strip.emit_with_icons(labels, bounds, &mut |draw| canvas.draw(draw));
            for index in 0..self.tabs.len() {
                if let Some(rect) = strip.icon(index) {
                    if let (Some(clip), Some(icon)) =
                        (bounds.intersection(rect), self.tab_icon(index))
                    {
                        canvas.image(
                            clip,
                            rect,
                            FIRST_TAB_ICON + index as u64,
                            icon,
                            surface.scale.value(),
                        );
                    }
                }
            }
        }
        let page = self.page_rect();
        // Whether the raster was given a layout's fonts this frame.
        let mut given = false;
        match &self.current.doc.body {
            Body::Picture(picture) => {
                fill(page, PAPER, bounds, &mut |draw| canvas.draw(draw));
                let (width, height) = picture.fit_size(page.width as usize, page.height as usize);
                let doc = &self.current.doc;
                let fitted = self
                    .current
                    .fitted
                    .get_or_fit(|| doc.fit_picture(width, height));
                if let Some(fitted) = fitted {
                    canvas.image(page, page, PAGE_PICTURE, fitted, 1);
                } else {
                    notice(surface, page, bounds, &mut |draw| canvas.draw(draw));
                }
            }
            Body::Resources => notice(surface, page, bounds, &mut |draw| canvas.draw(draw)),
            Body::Blank => fill(page, PAPER, bounds, &mut |draw| canvas.draw(draw)),
            Body::Page(shown) if shown.laid.is_none() => {
                fill(page, PAPER, bounds, &mut |draw| canvas.draw(draw));
            }
            Body::Page(_) => {
                let pane = self.pane();
                let hover = self.hover.or(self.current.view.focus);
                let link = hover.and_then(|at| {
                    self.current.laid().and_then(|laid| {
                        self.current.view.ring(laid).get(at).map(|(node, _)| *node)
                    })
                });
                let focus = self.focused_control();
                let _ = paint::reserve(&mut self.scratch, self.renderer.budget());
                let mut scratch = std::mem::replace(&mut self.scratch, Scratch::new_empty());
                let painted = match measure_of(
                    &self.current.doc,
                    &mut self.current.measure,
                    &self.renderer,
                ) {
                    Some((laid, measure)) => {
                        let laid = laid.try_clone().ok();
                        laid.map(|laid| {
                            let view = &self.current.view;
                            let marks = Marks {
                                hits: view.hits(),
                                selection: view.selection.and_then(Selection::range),
                                link,
                                focus,
                                controls: Some(&self.current.forms),
                            };
                            let frame = view.frame(&pane);
                            // The page's own fonts its layout measured,
                            // drawn by the raster from now on.
                            let none = PageFaces::default();
                            canvas.set_page(laid.fonts().map_or(&none, |fonts| fonts.faces()));
                            given = true;
                            // An inline picture is its layout's fitted copy.
                            let mut sink = |draw: Draw| match draw.primitive {
                                Primitive::Image { id, rect } => {
                                    if let Some((fitted, factor)) = laid.fitted_by(id) {
                                        canvas.image(draw.clip, rect, id, fitted, factor);
                                    }
                                }
                                _ => canvas.draw(draw),
                            };
                            paint::paint_described(
                                &laid,
                                measure,
                                &frame,
                                bounds,
                                &marks,
                                &mut scratch,
                                &mut sink,
                                report,
                            )
                        })
                    }
                    None => None,
                };
                self.scratch = scratch;
                self.current.cut = painted.is_some_and(|p| p.cut);
                description_cut = painted.is_some_and(|p| p.description_cut);
            }
        }
        // Any other frame lets a page's fonts go from the window's faces:
        // a page left, its layout not yet made, or a picture shown.
        if !given {
            canvas.set_page(&PageFaces::default());
        }
        self.navigation_paint(canvas);
        let status = self.status();
        if self.focus == Focus::Find && self.message.is_none() {
            self.paint_find(canvas);
        } else if self.focus == Focus::Encoding && self.message.is_none() {
            if let Some(entry) = TextEntry::new(surface, status.rect()) {
                self.encodings.reveal(entry);
                let field = self.encodings.field(
                    "encoding: a label, or empty for the page's own",
                    true,
                    true,
                );
                entry.emit(field, bounds, &mut |draw| canvas.draw(draw));
            }
        } else if self.focus == Focus::Folder && self.message.is_none() {
            if let Some(entry) = TextEntry::new(surface, status.rect()) {
                self.folders.reveal(entry);
                let field = self
                    .folders
                    .field("folder: a name, or empty for none", true, true);
                entry.emit(field, bounds, &mut |draw| canvas.draw(draw));
            }
        } else {
            status.emit(self.status_text().chars(), bounds, &mut |draw| {
                canvas.draw(draw)
            });
        }
        self.menu_paint(canvas);
        self.switcher_paint(canvas);
        description_cut
    }

    fn flow(&self) -> Flow {
        if self.quit {
            Flow::Quit
        } else {
            Flow::Continue
        }
    }

    /// Opens the links the portal has handed td-web since the last turn,
    /// each as a typed address, but as another program's choice for its
    /// cookies: one taken while another loads supersedes it, as a second
    /// typed address does.
    fn take_links(&mut self) {
        let Some(links) = self.links.take() else {
            return;
        };
        let mut open = true;
        for _ in 0..LINKS_PER_TURN {
            match links.try_recv() {
                Ok(link) => {
                    self.go_by(&link, Chooser::Elsewhere);
                    self.redraw = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    open = false;
                    break;
                }
            }
        }
        if open {
            self.links = Some(links);
        }
    }

    /// Answers at most `CONTROL_PER_TURN` of what the control socket
    /// asked, through the paths the window's own inputs take; a worker
    /// that stopped is said once and let go.
    fn serve_control(&mut self) {
        let Some(worker) = self.control.take() else {
            return;
        };
        for _ in 0..CONTROL_PER_TURN {
            match worker.try_request() {
                Ok(Some(job)) => {
                    let mut remote = control::Remote::new(self);
                    if let Err(why) =
                        job.respond_with(|payload| driven::request(&mut remote, payload.bytes()))
                    {
                        let _ =
                            writeln!(std::io::stderr().lock(), "td-web: a control reply: {why}");
                    }
                }
                Ok(None) => break,
                Err(why) => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "td-web: the control socket stopped: {why}"
                    );
                    return;
                }
            }
        }
        self.control = Some(worker);
    }
}

#[derive(Debug)]
pub enum RunError {
    Control {
        path: PathBuf,
        cause: std::io::Error,
    },
    Window(String),
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Control { path, cause } => {
                write!(f, "control socket {}: {cause}", path.display())
            }
            Self::Window(message) => f.write_str(message),
        }
    }
}

/// The window on the display, on `start` if given, serving td-ui's seam on
/// a private socket at `control` if given. The socket is bound before the
/// display is connected, so a bad path fails before a window appears.
pub fn run(
    start: Option<String>,
    control: Option<PathBuf>,
    private: bool,
    script: bool,
) -> Result<(), RunError> {
    let control = control
        .map(|path| {
            Socket::bind(&path)
                .and_then(Control::start)
                .map_err(|cause| RunError::Control { path, cause })
        })
        .transpose()?;
    run_window(start, control, private, script).map_err(RunError::Window)
}

fn run_window(
    start: Option<String>,
    control: Option<Control<Payload>>,
    private: bool,
    script: bool,
) -> Result<(), String> {
    let endpoint = td_ui::wayland::endpoint(
        std::env::var_os("WAYLAND_SOCKET"),
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )?;
    let stream = td_ui::wayland::connect(endpoint)?;
    let scale = Scale::new(1).map_err(|why| format!("{why:?}"))?;
    let surface = Surface::new(640, 480, scale).map_err(|why| format!("{why:?}"))?;
    // The monospace face, and the proportional faces sharing its bytes;
    // either missing is said once and drawn without.
    let setting = std::env::var_os(td_ui::pinned_face::SETTING);
    let typeface = td_ui::pinned_face::load_or_note("td-web", setting.as_deref());
    let prose = td_ui::pinned_face::prose_or_note("td-web", setting.as_deref(), typeface.as_ref())
        .map(fonts::with_wide);
    let mut app = App::new(
        Arc::new(fetch::Service),
        surface,
        prose.as_ref().map(Faces::data).cloned(),
    )?;
    app.home = std::env::var_os("HOME").map(PathBuf::from);
    // A window started private opens no profile: it reads and writes
    // nothing of it.
    let opened = if private {
        Err(Unkept::Private)
    } else {
        crate::profile::open(
            std::env::var_os(td_ui::xdg::Base::Data.variable()).as_deref(),
            app.home.as_deref().map(std::path::Path::as_os_str),
        )
    };
    app.private = private;
    app.script = script;
    app.keep_profile(opened);
    app.show_title();
    app.control = control;
    let bus = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    app.links = crate::links::start(
        td_alloc::Alloc::UNLIMITED,
        std::env::var_os(crate::links::SETTING).as_deref(),
        bus.as_deref(),
    );
    static PORTAL: std::sync::OnceLock<pick::Portal> = std::sync::OnceLock::new();
    app.picker = PORTAL.get_or_init(|| pick::Portal::at(bus.as_deref()));
    let kept = td_ui::theme_file::Kept::host(app.app_id());
    app.dark = kept.0.theme().prefers_dark();
    app.launch(start.as_deref());
    let mut renderer = BrowserRenderer::default();
    let ran = td_ui::window::run_with_kept_theme(
        &mut app,
        stream,
        std::env::temp_dir(),
        typeface,
        prose,
        Some(&mut renderer),
        kept,
    )
    .map_err(|why| why.to_string());
    app.finish_saving();
    if ran.is_ok() && app.save_tabs().is_err() {
        eprintln!("td-web could not save the open tabs");
    }
    ran
}

#[derive(Default)]
struct BrowserRenderer {
    device: Option<u64>,
    images: [Option<td_gpu_linux::Surface>; td_ui::client::BUFFERS],
}

impl BrowserRenderer {
    fn layout((width, height): (usize, usize)) -> Option<td_gpu_linux::Layout> {
        td_gpu_linux::Layout::text(width.try_into().ok()?, height.try_into().ok()?).ok()
    }
}

impl td_ui::window::TextRenderer for BrowserRenderer {
    fn discover(&mut self) -> Option<u64> {
        self.device = Some(td_gpu_linux::RenderNode::discover()?.device());
        self.device
    }

    fn supports(&self, size: (usize, usize)) -> bool {
        Self::layout(size).is_some()
    }

    fn render(
        &mut self,
        slot: usize,
        size: (usize, usize),
        data: &[u8],
        prior: Option<&[u8]>,
    ) -> Option<(&std::fs::File, usize)> {
        let image = self.images.get_mut(slot)?;
        let next = match image.take() {
            Some(previous) => previous.redraw(data, None, prior)?,
            None => {
                let layout = Self::layout(size)?;
                td_gpu_linux::RenderNode::reopen(self.device?)?.render(layout, data)?
            }
        };
        *image = Some(next);
        let current = image.as_ref()?;
        Some((current.image(), current.layout().output().pitch as usize))
    }

    fn discard(&mut self, slot: usize) {
        if let Some(image) = self.images.get_mut(slot) {
            *image = None;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    #[test]
    fn text_eligibility_checks_padded_output_per_frame() {
        use td_ui::window::TextRenderer;
        let renderer = super::BrowserRenderer::default();
        assert!(!renderer.supports((3841, 2160)));
        assert!(renderer.supports((3840, 2160)));
    }

    mod address;
    mod async_scripts;
    mod behind;
    mod context;
    mod csp;
    mod desktop;
    mod document_cookie;
    mod downloads;
    mod find;
    mod forge;
    mod icons;
    mod imports;
    mod keys;
    mod modules;
    mod naming;
    mod navigation;
    mod requests;
    mod script_sites;
    mod scripts;
    mod search;
    mod session;
    mod session_history;
    mod sockets;
    mod storage;
    mod tab_tools;
    mod zoom;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;

    thread_local! {
        /// How many pictures sets this thread's relayouts asked made.
        pub(super) static SETS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    use crate::memory;
    use std::sync::Mutex;
    use td_alloc::Budget;

    /// How long a wait on another thread is given: a bound on a hang,
    /// never on lateness. A debug build on a loaded host's checks takes
    /// seconds for what an idle one does in milliseconds.
    pub(super) const WAIT: std::time::Duration = std::time::Duration::from_secs(60);

    #[test]
    fn failed_picture_fit_is_remembered_until_reset() {
        let mut cache = PictureFit::Empty;
        let picture = td_ui::picture::Picture::new(1, 1, vec![255; 4]).unwrap();
        assert!(cache.get_or_fit(|| None).is_none());
        assert!(matches!(cache, PictureFit::Failed));
        let mut retried = false;
        assert!(cache
            .get_or_fit(|| {
                retried = true;
                picture.fit(&UNLIMITED, 1, 1).and_then(|image| {
                    let budget = crate::memory::root(usize::MAX).ok()?;
                    let bytes = image.bgra.capacity();
                    td_page::memory::Resident::new(image, budget.charge(bytes).ok()?, bytes).ok()
                })
            })
            .is_none());
        assert!(!retried);
        cache = PictureFit::Empty;
        assert!(cache
            .get_or_fit(|| picture.fit(&UNLIMITED, 1, 1).and_then(|image| {
                let budget = crate::memory::root(usize::MAX).ok()?;
                let bytes = image.bgra.capacity();
                td_page::memory::Resident::new(image, budget.charge(bytes).ok()?, bytes).ok()
            }))
            .is_some());
    }

    use crate::fetch::tests::{jar, Table};
    use crate::fetch::Reply;
    use crate::fetch::{Ask, Fetcher};
    use std::ops::ControlFlow;
    use std::path::Path;

    #[derive(Default)]
    struct Board {
        copies: Vec<String>,
    }

    impl Clipboard for Board {
        fn available(&self) -> bool {
            true
        }
        fn has_text(&self) -> bool {
            false
        }
        fn pasting(&self) -> bool {
            false
        }
        fn copy(&mut self, text: Arc<str>) -> Result<(), td_ui::window::Refusal> {
            self.copies.push(text.to_string());
            Ok(())
        }
        fn copy_owned(&mut self, text: OwnedText) -> Result<(), td_ui::window::Refusal> {
            self.copies.push(text.as_str().to_string());
            Ok(())
        }
        fn paste(&mut self) -> Result<(), td_ui::window::Refusal> {
            Ok(())
        }
    }

    /// Answers each request only when the test releases it.
    struct Held {
        table: Table,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl Fetcher for Held {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            let _ = self.release.lock().unwrap().recv();
            self.table.get(url, ask, cookie)
        }
    }

    fn surface(width: usize) -> Surface {
        Surface::new(width, 600, Scale::new(1).unwrap()).unwrap()
    }

    /// The window over `fetcher`, its pages waiting for their sheets
    /// longer than any test but one about lateness takes, even in a debug
    /// build on a loaded host.
    pub(super) fn app_over(fetcher: Arc<dyn Fetcher>) -> App {
        let mut app = App::new(fetcher, surface(800), None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        app
    }

    pub(super) fn app(table: Table) -> App {
        app_over(Arc::new(table))
    }

    pub(super) fn with_window_admission<R>(
        app: &mut App,
        attempts: usize,
        run: impl FnOnce(&mut App) -> R,
    ) -> R {
        let parent = &app.window_budget;
        let child = parent
            .child_with_reservation_limit(parent.limit(), attempts)
            .unwrap();
        let owner = std::mem::replace(&mut app.window_budget, child);
        let result = run(app);
        app.window_budget = owner;
        result
    }

    fn with_page_admission(app: &mut App, attempts: usize, run: impl FnOnce(&mut App)) {
        let page = app.current.doc.page_mut().unwrap();
        let child = page
            .budget
            .child_with_reservation_limit(page.budget.limit(), attempts)
            .unwrap();
        let owner = std::mem::replace(&mut page.budget, child);
        run(app);
        app.current.doc.page_mut().unwrap().budget = owner;
    }

    /// Waits for the fetch out to answer and takes it: a deadline rather
    /// than a count, since a large page made in a debug build under a
    /// loaded host's checks takes seconds.
    pub(super) fn settle(app: &mut App) {
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline {
            app.poll(0);
            if app.loading.is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the fetch did not answer");
    }

    /// Polls the window until `told` hears a drop `wanted` takes. A
    /// let-go the full lane refuses is held by the renderer until a poll
    /// posts it (DESIGN.md §10, "Handover"), so a wait that does not poll
    /// can wait on a drop never sent to the render thread.
    fn heard<T>(app: &mut App, told: &mpsc::Receiver<T>, wanted: impl Fn(&T) -> bool) -> T {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            app.poll(0);
            match told.try_recv() {
                Ok(item) if wanted(&item) => return item,
                Ok(_) => continue,
                Err(TryRecvError::Disconnected) => panic!("the drop's watch went"),
                Err(TryRecvError::Empty) if std::time::Instant::now() >= deadline => {
                    panic!("the drop was not heard")
                }
                Err(TryRecvError::Empty) => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        }
    }

    /// The first drop `dropped` hears, polling the window as `heard` does.
    fn dropped_by<T>(app: &mut App, dropped: &mpsc::Receiver<T>) -> T {
        heard(app, dropped, |_| true)
    }

    /// Waits until the render thread has dropped all the renderer was
    /// given to let go: those the full lane refused are posted as it
    /// frees room, not just as many as one `release` fits.
    fn drained(renderer: &Renderer) {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            renderer.idle();
            renderer.release();
            if !renderer.holding() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "a let-go stayed held");
        }
        renderer.idle();
    }

    /// Waits for the relayouts asked to come and takes them.
    pub(super) fn relaid(app: &mut App) {
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline {
            app.poll(0);
            if app.current.relayout.is_none() && !app.current.again {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the relayout did not come");
    }

    /// The window resized to `width` and the page laid out again for it.
    fn resize(app: &mut App, width: usize) {
        app.input(Input::Resize(surface(width)), &mut Board::default());
        relaid(app);
    }

    /// Waits for every worker to end.
    fn idle(app: &App) {
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline {
            if app.workers.load(Ordering::SeqCst) == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("a worker did not end");
    }

    fn key(app: &mut App, chord: &str) {
        let mut board = Board::default();
        app.input(
            Input::Key {
                chord,
                repeat: false,
            },
            &mut board,
        );
    }

    fn type_address(app: &mut App, text: &str) {
        key(app, "C-l");
        for c in text.chars() {
            key(app, &c.to_string());
        }
        key(app, "Return");
    }

    pub(super) fn typed(app: &mut App, text: &str) {
        type_address(app, text);
        settle(app);
    }

    pub(super) fn site() -> Table {
        Table::default()
            .page(
                "https://example.org/",
                "text/html",
                "<title>Home</title><p><a href=\"/a\">to a</a> \
                 <a href=\"mailto:x@example.org\">mail</a></p>",
            )
            .page(
                "https://example.org/a",
                "text/html",
                "<title>A</title><p>page a</p>",
            )
            .page(
                "https://example.org/b",
                "text/html",
                "<title>B</title><p>page b</p>",
            )
            .page(
                "https://example.org/c",
                "text/html",
                "<title>C</title><p>page c</p>",
            )
    }

    /// The layout shown.
    fn laid(app: &App) -> &Laid {
        app.current.laid().unwrap()
    }

    /// The text between two places, as a copy takes it.
    fn between(laid: &Laid, start: Place, end: Place) -> String {
        let mut out = String::new();
        let _ = text::copy(laid, start, end, &mut |piece| {
            out.push_str(piece);
            ControlFlow::Continue(())
        });
        out
    }

    /// The whole page's text, as a copy takes it.
    fn page_text(app: &App) -> String {
        let laid = laid(app);
        let (start, end) = text::page_bounds(laid);
        between(laid, start, end)
    }

    /// The text line `line` of the layout shows.
    fn line_text(app: &App, line: usize) -> String {
        let laid = laid(app);
        let (start, end) = text::bounds(laid, &laid.lines()[line]).unwrap();
        between(laid, start, end)
    }

    /// The top's place.
    fn top(app: &App) -> Anchor {
        app.anchor().unwrap()
    }

    /// The line the top's place lies on.
    fn top_line(app: &App) -> usize {
        text::line_of(laid(app), top(app).place)
    }

    fn history(app: &App) -> (Vec<String>, Vec<String>) {
        let paths = |list: &Vec<Entry>| list.iter().map(|entry| entry.url.text()).collect();
        (paths(&app.back), paths(&app.forward))
    }

    /// `count` paragraphs, `line N` each.
    fn numbered(count: usize) -> String {
        (0..count).map(|n| format!("<p>line {n}</p>")).collect()
    }

    #[test]
    fn portal_links_obey_the_startup_policy() {
        const URL: &str = "https://example.org/script";
        for enabled in [true, false] {
            let mut app = app(site().page(
                URL,
                "text/html",
                "<p id=x>off</p><script>document.getElementById('x').textContent='on'</script>",
            ));
            app.script = enabled;
            let (links, window) = mpsc::sync_channel(1);
            app.links = Some(window);
            links.send(URL.to_string()).unwrap();
            settle(&mut app);
            assert_eq!(page_text(&app).trim(), if enabled { "on" } else { "off" });
        }
    }

    /// Portal navigation keeps history and uses cross-site cookie rules.
    /// Intake closes with the sender and the last link of a turn wins.
    #[test]
    fn links_handed_to_td_web_open_in_the_window() {
        let mut app = app(site());
        let (links, window) = mpsc::sync_channel(4);
        app.links = Some(window);
        links.send("https://example.org/".to_string()).unwrap();
        settle(&mut app);
        links.send("HTTPS://EXAMPLE.ORG/a".to_string()).unwrap();
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/a");
        assert_eq!(history(&app).0, vec!["https://example.org/".to_string()]);
        links
            .send("https://example.org/missing".to_string())
            .unwrap();
        links.send("https://example.org/".to_string()).unwrap();
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/");
        drop(links);
        app.poll(0);
        assert!(app.links.is_none());
    }

    #[test]
    fn an_address_loads_and_titles_the_window() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        assert_eq!(app.title(), "Home - td-web");
        assert_eq!(app.address.text(), "https://example.org/");
        assert_eq!(laid(&app).links().len(), 2);
        assert_eq!(app.focus, Focus::Page);
    }

    #[test]
    fn a_link_is_followed_and_history_steps_back_and_forward() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        key(&mut app, "Tab");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web");
        assert_eq!(app.back.len(), 1);
        key(&mut app, "M-Left");
        settle(&mut app);
        assert_eq!(app.title(), "Home - td-web");
        assert_eq!((app.back.len(), app.forward.len()), (0, 1));
        key(&mut app, "M-Right");
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web");
        assert_eq!((app.back.len(), app.forward.len()), (1, 0));
        key(&mut app, "C-r");
        settle(&mut app);
        assert_eq!(app.back.len(), 1, "a reload is no step");
    }

    /// The URLs `table` was asked for since `from`.
    fn asked_since(table: &Table, from: usize) -> Vec<String> {
        table.urls().get(from..).unwrap_or_default().to_vec()
    }

    /// A press and release at `at` with Control held.
    fn control_click(app: &mut App, (x, y): (i64, i64)) {
        for phase in [PointerPhase::Press, PointerPhase::Release] {
            let pointer = Input::Pointer {
                phase,
                x,
                y,
                extend: false,
                follow: true,
            };
            app.input(pointer, &mut Board::default());
        }
    }

    /// A tab whose page was let go keeps its history and its place: shown
    /// again, its page is fetched again as a reload fetches it and opens
    /// at the text it was left at. `Ctrl+T` opens a
    /// tab with no page, the address row focused; `Ctrl+Tab`,
    /// `Ctrl+Shift+Tab`, `Ctrl+1` to `Ctrl+8` and `Ctrl+9` choose one.
    #[test]
    fn tabs_keep_their_history_and_place_and_load_their_page_when_shown() {
        let long = format!("<title>Long</title>{}", numbered(200));
        let table = Arc::new(site().page("https://example.org/long", "text/html", &long));
        let mut app = app_over(table.clone());
        // No page kept: each tab goes back to its entry.
        app.keep_reserve = usize::MAX;
        typed(&mut app, "example.org");
        typed(&mut app, "example.org/long");
        key(&mut app, "PageDown");
        key(&mut app, "PageDown");
        let left_at = line_text(&app, top_line(&app));
        assert_ne!(left_at, "line 0");
        key(&mut app, "C-t");
        assert_eq!((app.tabs.len(), app.tabs.active()), (2, 1));
        assert_eq!(app.focus, Focus::Address);
        assert_eq!(app.address.text(), "");
        assert_eq!(app.title(), "td-web");
        assert!(
            matches!(app.current.doc.body, Body::Blank),
            "its page let go"
        );
        assert_eq!(history(&app), (vec![], vec![]));
        typed(&mut app, "example.org/b");
        assert_eq!(app.title(), "B - td-web");
        let from = table.urls().len();
        key(&mut app, "C-S-Tab");
        assert_eq!(app.tabs.active(), 0);
        settle(&mut app);
        assert_eq!(asked_since(&table, from), ["https://example.org/long"]);
        assert_eq!(app.title(), "Long - td-web");
        assert_eq!(history(&app).0, ["https://example.org/"]);
        assert_eq!(
            line_text(&app, top_line(&app)),
            left_at,
            "the text it was left at"
        );
        key(&mut app, "C-Tab");
        settle(&mut app);
        assert_eq!(app.title(), "B - td-web");
        assert_eq!(history(&app), (vec![], vec![]));
        // Round from the last to the first, and by place.
        key(&mut app, "C-Tab");
        assert_eq!(app.tabs.active(), 0);
        settle(&mut app);
        key(&mut app, "C-9");
        assert_eq!(app.tabs.active(), 1);
        settle(&mut app);
        key(&mut app, "C-1");
        assert_eq!(app.tabs.active(), 0);
        settle(&mut app);
        let from = table.urls().len();
        key(&mut app, "C-1");
        key(&mut app, "C-3");
        assert_eq!(app.tabs.active(), 0, "the tab shown, or none");
        assert!(app.loading.is_none());
        assert_eq!(asked_since(&table, from), Vec::<String>::new());
        idle(&app);
    }

    /// A tab left while its navigation is out keeps the page it was going
    /// to, the page shown on its Back as that navigation would have put
    /// it; shown again, the page it was going to is fetched.
    #[test]
    fn a_tab_left_while_it_loads_goes_on_to_its_page_when_shown() {
        let table = Arc::new(site());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        type_address(&mut app, "example.org/a");
        assert!(app.loading.is_some());
        key(&mut app, "C-t");
        assert!(app.loading.is_none(), "its navigation stopped");
        key(&mut app, "C-1");
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web");
        assert_eq!(history(&app).0, ["https://example.org/"]);
        idle(&app);
    }

    /// `Ctrl+click`, or `Ctrl+Return` on the focused link, opens the link
    /// in a tab behind the one shown, fetching nothing until it is shown,
    /// the strip coming and the page laid again in the shorter pane; a
    /// link from another site's page sends no Strict cookie when its tab
    /// first loads it, as the link followed would not.
    #[test]
    fn a_link_opens_in_a_tab_behind_loaded_when_it_is_shown() {
        let table = Arc::new(cookie_sites());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/");
        let pane = app.page_rect();
        let from = table.urls().len();
        let link = point(&app, 0, 1);
        control_click(&mut app, link);
        assert_eq!((app.tabs.len(), app.tabs.active()), (2, 0));
        assert_eq!(app.title(), "Home - td-web", "the page shown stays");
        assert_eq!(
            asked_since(&table, from),
            Vec::<String>::new(),
            "nothing fetched"
        );
        assert_eq!(app.page_rect().y, pane.y + (ROW as i64));
        relaid(&mut app);
        assert_eq!(laid(&app).want.height, f64::from(app.page_rect().height));
        // Shown, it is fetched as the site's own link: Strict and all.
        key(&mut app, "C-Tab");
        settle(&mut app);
        let next = (
            "https://example.org/next".to_string(),
            "s=1; l=1".to_string(),
        );
        assert_eq!(table.sent().last(), Some(&next));
        assert_eq!(app.address.text(), "https://example.org/next");
        // From another site's page, by Ctrl+Return: no Strict one.
        typed(&mut app, "other.example/");
        key(&mut app, "Tab");
        key(&mut app, "C-Return");
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(app.title(), "Other - td-web");
        key(&mut app, "C-Tab");
        settle(&mut app);
        let next = ("https://example.org/next".to_string(), "l=1".to_string());
        assert_eq!(table.sent().last(), Some(&next));
        idle(&app);
    }

    /// A navigation cut short by a change of tab keeps how it stood to its
    /// site: a link from another site's page, opened behind and left
    /// before it answers, stopped on its paper and loaded by `Ctrl+R`, or
    /// followed in the tab shown and left, sends no Strict cookie when it
    /// goes again.
    #[test]
    fn a_navigation_cut_short_by_a_change_of_tab_keeps_its_site() {
        let table = Arc::new(cookie_sites());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/");
        typed(&mut app, "other.example/");
        let lax = ("https://example.org/next".to_string(), "l=1".to_string());
        // Opened behind, shown, and left before it answers.
        let link = point(&app, 0, 1);
        control_click(&mut app, link);
        key(&mut app, "C-Tab");
        assert!(app.loading.is_some());
        key(&mut app, "C-1");
        idle(&app);
        settle(&mut app);
        key(&mut app, "C-2");
        settle(&mut app);
        assert_eq!(table.sent().last(), Some(&lax));
        // Stopped on its paper, then loaded again.
        key(&mut app, "C-w");
        settle(&mut app);
        let link = point(&app, 0, 1);
        control_click(&mut app, link);
        key(&mut app, "C-Tab");
        key(&mut app, "Escape");
        assert!(app.current.held.is_some(), "the paper holds it");
        idle(&app);
        key(&mut app, "C-r");
        settle(&mut app);
        assert_eq!(table.sent().last(), Some(&lax));
        // Followed in the tab shown, and left before it answers.
        key(&mut app, "C-w");
        settle(&mut app);
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert!(app.loading.is_some());
        key(&mut app, "C-t");
        idle(&app);
        key(&mut app, "C-1");
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/next");
        assert_eq!(table.sent().last(), Some(&lax));
        idle(&app);
    }

    /// An image in no link clicked with Control held opens its address in
    /// a tab behind, which sends its cookies as the page led to it.
    #[test]
    fn an_unlinked_image_clicked_with_control_opens_behind() {
        let table = Arc::new(cookie_sites());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/");
        typed(&mut app, "other.example/i");
        wait(&mut app, |app| app.slots.out() == 0);
        let image = point(&app, 0, 1);
        control_click(&mut app, image);
        assert_eq!((app.tabs.len(), app.tabs.active()), (2, 0));
        let parked = app.tabs.iter().flatten().next().unwrap();
        let here = parked.here.as_ref().unwrap();
        assert_eq!(here.url.text(), "https://example.org/pic");
        key(&mut app, "C-Tab");
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/pic");
        let lax = ("https://example.org/pic".to_string(), "l=1".to_string());
        assert_eq!(table.sent().last(), Some(&lax));
        idle(&app);
    }

    /// A middle click opens a link, or an image in no link, in a tab
    /// behind, as a Control click does, and closes a tab in the strip;
    /// on text or a form control it does nothing.
    #[test]
    fn a_middle_click_opens_behind_and_closes_a_tab() {
        let page = "<title>M</title><p>plain words <a href=/a>to a</a> \
                    <img src=/p.png alt=pic> <input id=f value=field>";
        let table = Arc::new(
            site()
                .page("https://example.org/m", "text/html", page)
                .picture("https://example.org/p.png", &png(4, 4, [9, 9, 9])),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/m");
        wait(&mut app, |app| app.slots.out() == 0);
        relaid(&mut app);
        let (x, y) = point(&app, 0, 1);
        assert_eq!(app.middle(x, y), Flow::Continue);
        assert_eq!(app.tabs.len(), 1, "text opens nothing");
        let at = on_control(&app, by_id(&app, "f"));
        app.middle(at.0, at.1);
        assert_eq!(app.tabs.len(), 1, "a control opens nothing");
        // The link's first pixel, and then the image's, which is in no
        // link, each found on the page as it is laid then (the strip
        // comes with the first tab opened).
        fn first(app: &mut App, on: fn(&mut App, i64, i64) -> bool) -> (i64, i64) {
            let page = app.page_rect();
            (page.y..page.y + i64::from(page.height))
                .flat_map(|y| (0..i64::from(page.width)).map(move |x| (x, y)))
                .find(|&(x, y)| on(app, x, y))
                .unwrap()
        }
        let on_link: fn(&mut App, i64, i64) -> bool = |app, x, y| app.link_at(x, y) == Some(0);
        let on_image: fn(&mut App, i64, i64) -> bool =
            |app, x, y| app.link_at(x, y).is_none() && app.image_at(x, y).is_some();
        for (on, url) in [
            (on_link, "https://example.org/a"),
            (on_image, "https://example.org/p.png"),
        ] {
            relaid(&mut app);
            let at = first(&mut app, on);
            let before = app.tabs.len();
            assert_eq!(app.middle(at.0, at.1), Flow::Continue);
            assert_eq!(app.tabs.len(), before + 1, "{url}");
            assert_eq!(app.tabs.active(), 0, "behind");
            let parked = app.tabs.iter().flatten().last().unwrap();
            assert_eq!(parked.here.as_ref().unwrap().url.text(), url);
        }
        // A middle click on a tab in the strip closes it.
        let count = app.tabs.len();
        let strip = app.strip().unwrap();
        let second = strip.tab(1).unwrap();
        app.middle(second.x + 4, second.y + 4);
        assert_eq!(app.tabs.len(), count - 1);
        assert_eq!(app.tabs.active(), 0);
        idle(&app);
    }

    /// A link whose `target` is `_blank` opens in a new tab shown at once,
    /// beside the one it was on, which keeps its page's history.
    #[test]
    fn a_link_targeting_blank_opens_in_a_new_tab() {
        let table = Table::default()
            .page(
                "https://example.org/",
                "text/html",
                "<title>Home</title><p><a href=/a target=_BLANK>to a</a>",
            )
            .page("https://example.org/a", "text/html", "<title>A</title>a");
        let mut app = app(table);
        typed(&mut app, "example.org");
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert_eq!((app.tabs.len(), app.tabs.active()), (2, 1));
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web");
        assert_eq!(history(&app), (vec![], vec![]));
        key(&mut app, "C-Tab");
        settle(&mut app);
        assert_eq!(app.title(), "Home - td-web");
        idle(&app);
    }

    /// `Ctrl+W` closes the tab shown and shows the one after it, else the
    /// one before; `Ctrl+Shift+T` opens the last closed again, its history
    /// with it; `Ctrl+W` on the last tab closes the window.
    #[test]
    fn closing_a_tab_shows_the_next_and_ctrl_shift_t_opens_it_again() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        typed(&mut app, "example.org/a");
        key(&mut app, "C-t");
        typed(&mut app, "example.org/b");
        key(&mut app, "C-t");
        typed(&mut app, "example.org/c");
        key(&mut app, "C-2");
        settle(&mut app);
        key(&mut app, "C-w");
        assert_eq!((app.tabs.len(), app.tabs.active()), (2, 1));
        settle(&mut app);
        assert_eq!(app.title(), "C - td-web", "the one after");
        key(&mut app, "C-w");
        assert_eq!((app.tabs.len(), app.tabs.active()), (1, 0));
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web", "the one before");
        assert!(app.strip().is_none());
        key(&mut app, "C-S-t");
        assert_eq!((app.tabs.len(), app.tabs.active()), (2, 1));
        settle(&mut app);
        assert_eq!(app.title(), "C - td-web");
        key(&mut app, "C-S-t");
        assert_eq!((app.tabs.len(), app.tabs.active()), (3, 1), "at its place");
        settle(&mut app);
        assert_eq!(app.title(), "B - td-web");
        key(&mut app, "C-S-t");
        assert_eq!(app.status_text(), "no closed tab to open again");
        key(&mut app, "C-1");
        settle(&mut app);
        assert_eq!(history(&app).0, ["https://example.org/"]);
        for _ in 0..2 {
            key(&mut app, "C-w");
            assert!(!app.quit);
        }
        key(&mut app, "C-w");
        assert!(app.quit, "the last tab closes the window");
        idle(&app);
    }

    /// The strip names each tab, the one shown by its page's title marked
    /// while it loads; a click shows a tab, and its close mark closes it.
    #[test]
    fn the_tab_strip_names_the_tabs_and_takes_clicks() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        assert!(
            !framed_text(&mut app).contains("Home"),
            "no strip for one tab"
        );
        key(&mut app, "C-t");
        type_address(&mut app, "example.org/a");
        let text = framed_text(&mut app);
        assert!(text.contains("Home"), "{text}");
        assert!(text.contains("… New tab"), "{text}");
        settle(&mut app);
        let text = framed_text(&mut app);
        assert!(text.contains("A") && !text.contains("…"), "{text}");
        let strip = app.strip().unwrap();
        let first = strip.tab(0).unwrap();
        app.mouse(PointerPhase::Press, (first.x + 4, first.y + 4), false);
        app.mouse(PointerPhase::Release, (first.x + 4, first.y + 4), false);
        assert_eq!(app.tabs.active(), 0);
        settle(&mut app);
        assert_eq!(app.title(), "Home - td-web");
        let close = strip.close(1).unwrap();
        app.mouse(PointerPhase::Press, (close.x + 4, close.y + 4), false);
        assert_eq!((app.tabs.len(), app.tabs.active()), (1, 0));
        assert_eq!(app.title(), "Home - td-web", "the tab shown stays");
        idle(&app);
    }

    /// A tab left on a form's answer keeps the form's body: shown again,
    /// it sends the form again only once the person says so, and as the
    /// form was first sent; any other key leaves the paper, its entry
    /// held for a reload.
    #[test]
    fn a_tab_on_a_forms_answer_asks_before_sending_it_again() {
        let form = "<title>F</title><form method=post action=https://bank.example/t>\
                    <input name=to value=x><input type=submit id=go></form>";
        let table = Arc::new(
            site()
                .page("https://evil.example/f", "text/html", form)
                .reply(
                    "POST https://bank.example/t",
                    200,
                    &[("content-type", "text/html")],
                    b"<title>T</title>",
                ),
        );
        let mut app = app_over(table.clone());
        // No page kept: the tab goes back to its entry.
        app.keep_reserve = usize::MAX;
        typed(&mut app, "evil.example/f");
        let at = on_control(&app, by_id(&app, "go"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(app.title(), "T - td-web");
        key(&mut app, "C-t");
        let from = table.urls().len();
        let posts = || table.posts.lock().unwrap().clone();
        let posted = posts();
        assert_eq!(posted.len(), 1);
        key(&mut app, "C-1");
        assert_eq!(app.status_text(), RESEND_PROMPT);
        assert!(app.loading.is_none(), "nothing sent unasked");
        key(&mut app, "x");
        assert_eq!(asked_since(&table, from), Vec::<String>::new());
        assert_eq!(app.address.text(), "https://bank.example/t");
        key(&mut app, "C-r");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "T - td-web");
        assert_eq!(asked_since(&table, from), ["https://bank.example/t"]);
        assert_eq!(posts(), [posted.clone(), posted].concat(), "the same form");
        idle(&app);
    }

    /// A page in windows-1252 by its `<meta>`, its markup's text holding
    /// an é and a tag a page shows none of.
    fn latin_page() -> Table {
        let mut body = b"<meta charset=windows-1252><title>Caf".to_vec();
        body.extend_from_slice(b"\xe9</title><p>caf\xe9 <b>bold</b>");
        Table::default()
            .reply(
                "https://example.org/",
                200,
                &[("content-type", "text/html")],
                &body,
            )
            .page("https://example.org/t", "text/plain", "plain <b>text</b>")
            .picture("https://example.org/p.png", &png(2, 2, [1, 2, 3]))
            .page("https://example.org/z", "application/zip", "PK")
            .reply(
                "https://example.org/gone",
                404,
                &[("content-type", "text/html")],
                b"<title>Gone</title><p>not here",
            )
            .reply("https://example.org/empty", 404, &[], b"")
            .page(
                "https://example.org/f",
                "text/html",
                "<form method=post action=/answer><input type=submit id=go></form>",
            )
            .reply(
                "POST https://example.org/answer",
                200,
                &[("content-type", "text/html")],
                b"<title>Answer</title><p>answered",
            )
    }

    /// `Ctrl+U` shows the page's source in a new tab after it, its markup
    /// decoded as the page was, laid as text, with no fetch; find finds in
    /// it. Its tab's entry keeps it a source: a reload, or the tab shown
    /// again, fetches the page and shows its source, decoded by the page's
    /// rules.
    #[test]
    fn ctrl_u_shows_the_held_source_in_a_tab_and_finds_in_it() {
        let table = Arc::new(latin_page());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        let from = table.urls().len();
        key(&mut app, "C-u");
        assert_eq!((app.tabs.len(), app.tabs.active()), (2, 1));
        settle(&mut app);
        assert_eq!(asked_since(&table, from), Vec::<String>::new(), "no fetch");
        let source = "<meta charset=windows-1252><title>Café</title><p>café <b>bold</b>";
        assert_eq!(page_text(&app), source);
        assert!(app.current.doc.source);
        assert_eq!(app.title(), "source of https://example.org/ - td-web");
        assert_eq!(app.address.text(), "https://example.org/");
        key(&mut app, "C-f");
        for c in ["c", "a", "f", "é"] {
            key(&mut app, c);
        }
        assert_eq!(
            app.current.view.hits().len(),
            2,
            "in the title and the text"
        );
        key(&mut app, "Escape");
        // Fetched again, it is the source still.
        key(&mut app, "C-r");
        settle(&mut app);
        assert_eq!(asked_since(&table, from), ["https://example.org/"]);
        assert_eq!(page_text(&app), source);
        key(&mut app, "C-1");
        settle(&mut app);
        assert_eq!(app.title(), "Café - td-web", "the page itself");
        key(&mut app, "C-2");
        settle(&mut app);
        assert_eq!(page_text(&app), source);
        assert!(app.entry().unwrap().source);
        key(&mut app, "C-u");
        assert_eq!(app.status_text(), "this is a page's source already");
        assert_eq!(app.tabs.len(), 2);
        idle(&app);
    }

    /// A page decoded in an encoding the person chose shows its source
    /// so, and fetched again, its source is decoded so too.
    #[test]
    fn a_source_keeps_the_encoding_the_person_chose() {
        let mut app = app(latin_page());
        typed(&mut app, "example.org");
        key(&mut app, "C-S-e");
        for c in "utf-8".chars() {
            key(&mut app, &c.to_string());
        }
        key(&mut app, "Return");
        settle(&mut app);
        assert!(page_text(&app).contains("caf\u{fffd}"));
        key(&mut app, "C-u");
        settle(&mut app);
        assert!(page_text(&app).contains("<p>caf\u{fffd} <b>"));
        key(&mut app, "C-r");
        settle(&mut app);
        assert!(
            page_text(&app).contains("<p>caf\u{fffd} <b>"),
            "fetched again"
        );
        idle(&app);
    }

    /// Where the page shown holds no source, `Ctrl+U` opens nothing and
    /// says why; fetched as a source, a picture's reply says it has none.
    #[test]
    fn ctrl_u_says_why_there_is_no_source() {
        let table = Arc::new(latin_page());
        let mut app = app_over(table.clone());
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source to show: no page from the web is shown"
        );
        typed(&mut app, "example.org/t");
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source to show: a text page shows its text whole"
        );
        typed(&mut app, "example.org/p.png");
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source to show: td-web keeps no source of a picture"
        );
        typed(&mut app, "example.org/z");
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source to show: td-web shows the source of HTML and text alone"
        );
        typed(&mut app, "example.org/missing");
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source to show: this page is td-web's own"
        );
        // A form's answer would be fetched again by GET in its tab.
        typed(&mut app, "example.org/f");
        let at = on_control(&app, by_id(&app, "go"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(app.title(), "Answer - td-web");
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source to show: a form's answer is not fetched again"
        );
        typed(&mut app, "example.org/");
        type_address(&mut app, "example.org/t");
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source while the page loads; Escape stops it"
        );
        settle(&mut app);
        app.current.doc.body = Body::Resources;
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source to show: the page was refused for memory"
        );
        app.current.held = app.entry();
        app.current.doc = Document::blank();
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "no source to show: the page was let go for room; Ctrl+R loads it again"
        );
        assert_eq!(app.tabs.len(), 1, "no tab opened");
        // Fetched as a source, a picture's reply, an answer with nothing
        // to show and a fetch that fails each say so, a source still.
        for (address, says) in [
            ("https://example.org/p.png", crate::document::NO_SOURCE),
            ("https://example.org/empty", "sent nothing to show"),
            ("https://example.org/missing", "missing"),
        ] {
            let entry = Entry {
                url: Url::parse(address).unwrap(),
                fragment: None,
                top: None,
                posted: None,
                encoding: None,
                context: Context::SameSite,
                resume: None,
                source: true,
            };
            app.load_restoring(entry, Motion::Reload, false, Context::SameSite);
            settle(&mut app);
            assert!(app.current.doc.source, "{address}");
            assert!(
                page_text(&app).contains(says),
                "{address}: {}",
                page_text(&app)
            );
        }
        idle(&app);
    }

    /// A source is shown under its page's status, so `Ctrl+S` in its tab
    /// refuses what the page refuses.
    #[test]
    fn a_source_keeps_its_pages_status() {
        let mut app = app(latin_page());
        typed(&mut app, "example.org/gone");
        key(&mut app, "C-u");
        settle(&mut app);
        assert!(app.current.doc.source);
        assert_eq!(app.current.doc.status, 404);
        key(&mut app, "C-s");
        assert_eq!(app.status_text(), "not saved: the server answered 404");
        idle(&app);
    }

    /// A long page with a navigation beside its story.
    fn story() -> Table {
        let paragraphs: String = (0..120)
            .map(|n| format!("<p>line {n} of the story, long enough to count</p>"))
            .collect();
        let page = format!(
            "<title>Story</title><nav><a href=/a>menu entry</a></nav>\
             <article>{paragraphs}<p><a href=/b>onward to b</a> is a link in its \
             text</p></article>"
        );
        site().page("https://example.org/story", "text/html", &page)
    }

    /// `Ctrl+Alt+R` shows the page's main text in its place, made from
    /// the page shown with no fetch, the page kept beside it; again, the
    /// page comes back as it was left, at its place, with nothing laid or
    /// fetched again.
    #[test]
    fn the_reader_view_shows_the_main_text_and_gives_the_page_back() {
        let table = Arc::new(story());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/story");
        key(&mut app, "PageDown");
        key(&mut app, "PageDown");
        let (left_at, y) = (top(&app), app.current.view.y);
        let page_laid = laid(&app) as *const Laid;
        let from = table.urls().len();
        key(&mut app, "C-M-r");
        assert!(app.loading.is_some());
        settle(&mut app);
        assert_eq!(asked_since(&table, from), Vec::<String>::new(), "no fetch");
        assert!(app.reading.is_some());
        let text = page_text(&app);
        assert!(text.starts_with("Story\nline 0 of the story"), "{text}");
        assert!(!text.contains("menu entry"), "{text}");
        assert!(app
            .status_text()
            .contains("reader view; Ctrl+Alt+R shows the page"));
        assert_eq!(app.title(), "Story - td-web");
        assert_eq!(history(&app), (vec![], vec![]), "no step");
        key(&mut app, "C-M-r");
        assert!(app.reading.is_none());
        assert!(std::ptr::eq(laid(&app), page_laid), "the page as it was");
        assert_eq!((top(&app), app.current.view.y), (left_at, y));
        assert!(!app.status_text().contains("reader view"));
        assert_eq!(asked_since(&table, from), Vec::<String>::new());
        // Resized while the reader view is shown, the page comes back laid
        // for the new width, at its place.
        key(&mut app, "C-M-r");
        settle(&mut app);
        resize(&mut app, 500);
        key(&mut app, "C-M-r");
        relaid(&mut app);
        assert_eq!(laid(&app).want, app.want());
        assert_eq!(top(&app).place, left_at.place);
        idle(&app);
    }

    /// A reader view is no visit; a page of td-web's own shown over it
    /// steps back to its page, and the private toggle lets the page kept
    /// beside it go with it, so neither is shown in the other mode.
    #[test]
    fn the_reader_view_is_no_visit_and_crosses_no_mode() {
        let dir = td_fs::TempDir::new("td-web-reader").unwrap();
        let mut app = app_with_profile(Arc::new(story()), &dir);
        typed(&mut app, "example.org/story");
        let kept = history_rows(&app);
        assert_eq!(kept.len(), 1, "{kept:?}");
        key(&mut app, "C-M-r");
        settle(&mut app);
        assert!(app.reading.is_some());
        assert_eq!(history_rows(&app), kept, "no visit");
        // Ctrl+D keeps the page.
        key(&mut app, "C-d");
        let mut kept_pages = Vec::new();
        app.profile
            .as_ref()
            .unwrap()
            .each(&profile::BOOKMARKS, |k, v| {
                let row = bookmarks::read(k, v).unwrap();
                kept_pages.push(format!("{} {}", row.url, row.title));
            });
        assert_eq!(kept_pages, ["https://example.org/story Story"]);
        key(&mut app, "C-h");
        settle(&mut app);
        assert!(app.reading.is_none());
        assert!(app.current.doc.own_list);
        assert_eq!(history(&app).0, ["https://example.org/story"]);
        key(&mut app, "M-Left");
        settle(&mut app);
        key(&mut app, "C-M-r");
        settle(&mut app);
        assert!(app.reading.is_some());
        key(&mut app, "C-S-p");
        assert!(app.private);
        assert!(app.reading.is_none(), "the page kept beside goes");
        key(&mut app, "C-M-r");
        assert!(app.reading.is_none() && app.current.doc.url.is_none());
        idle(&app);
    }

    /// A link followed from the reader view, a reload or a change of tab
    /// leaves it for the page: the page goes on Back, or is fetched
    /// again, or is what the tab keeps.
    #[test]
    fn the_reader_view_is_left_for_its_page() {
        let table = Arc::new(story());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/story");
        key(&mut app, "C-M-r");
        settle(&mut app);
        let link = laid(&app).links().iter().position(|_| true).unwrap();
        app.follow_link(link, false);
        settle(&mut app);
        assert!(app.reading.is_none());
        assert_eq!(app.address.text(), "https://example.org/b");
        assert_eq!(history(&app).0, ["https://example.org/story"]);
        // A reload is the page's, its fragment with it.
        typed(&mut app, "example.org/story#frag");
        key(&mut app, "C-M-r");
        settle(&mut app);
        let from = table.urls().len();
        key(&mut app, "C-r");
        assert!(app.reading.is_none(), "left at once");
        settle(&mut app);
        assert_eq!(asked_since(&table, from), ["https://example.org/story"]);
        assert_eq!(app.address.text(), "https://example.org/story#frag");
        assert!(page_text(&app).contains("menu entry"), "the page");
        // A tab keeps the page's entry, charged as it holds it.
        key(&mut app, "C-M-r");
        settle(&mut app);
        key(&mut app, "C-t");
        let parked = app.tabs.iter().flatten().next().unwrap();
        let here = parked.here.as_ref().unwrap();
        assert_eq!(here.fragment.as_deref(), Some("frag"));
        let held = list_bytes(&parked.back, parked.back.capacity()) + here.held_bytes();
        assert_eq!(parked._held.bytes(), held);
        key(&mut app, "C-1");
        settle(&mut app);
        assert!(page_text(&app).contains("menu entry"), "the tab kept it");
        // The encoding row and the source are the page's.
        key(&mut app, "C-M-r");
        settle(&mut app);
        key(&mut app, "C-u");
        assert_eq!(
            app.status_text(),
            "a reader view shows no source; Ctrl+Alt+R shows the page"
        );
        key(&mut app, "C-S-e");
        assert!(app.reading.is_none());
        assert_eq!(app.focus, Focus::Encoding);
        idle(&app);
    }

    /// The reader view is shown under its page's status, and `Ctrl+S` in
    /// it saves the page by the page's rules: a form's answer is not
    /// fetched again, a 404 not saved.
    #[test]
    fn the_reader_view_saves_as_its_page() {
        let mut app = app(latin_page());
        typed(&mut app, "example.org/gone");
        key(&mut app, "C-M-r");
        settle(&mut app);
        assert!(app.reading.is_some());
        assert_eq!(app.current.doc.status, 404);
        key(&mut app, "C-s");
        assert!(app.reading.is_none(), "the page's");
        assert_eq!(app.status_text(), "not saved: the server answered 404");
        typed(&mut app, "example.org/f");
        let at = on_control(&app, by_id(&app, "go"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        key(&mut app, "C-M-r");
        settle(&mut app);
        key(&mut app, "C-s");
        assert_eq!(
            app.status_text(),
            "not saved: this page is a form's answer, not fetched again to save"
        );
        idle(&app);
    }

    /// Where there is no page from the web whose markup can be read, the
    /// reader view says so and nothing changes; one being made, `Escape`
    /// or the key again stops it.
    #[test]
    fn the_reader_view_says_why_it_is_not_shown() {
        let table = Arc::new(story().page("https://example.org/t", "text/plain", "plain"));
        let mut app = app_over(table);
        key(&mut app, "C-M-r");
        assert_eq!(app.status_text(), "no page from the web to read");
        typed(&mut app, "example.org/t");
        key(&mut app, "C-M-r");
        assert_eq!(
            app.status_text(),
            "a text page has no reader view: it is its text"
        );
        typed(&mut app, "example.org/story");
        key(&mut app, "C-u");
        settle(&mut app);
        key(&mut app, "C-M-r");
        assert_eq!(app.status_text(), "a page's source has no reader view");
        key(&mut app, "C-1");
        settle(&mut app);
        key(&mut app, "C-M-r");
        key(&mut app, "C-M-r");
        assert!(app.loading.is_none(), "stopped");
        assert_eq!(app.status_text(), "stopped");
        assert!(app.reading.is_none());
        assert!(page_text(&app).contains("menu entry"), "the page stays");
        idle(&app);
    }

    /// A page with a field and lines to scroll through.
    fn field_page() -> Arc<Table> {
        let long = format!("<title>Long</title><p><input id=f>{}", numbered(200));
        Arc::new(latin_page().page("https://example.org/long", "text/html", &long))
    }

    /// The parked tabs, in order, and whether each keeps its page.
    fn kept(app: &mut App) -> Vec<bool> {
        let open = app.tabs.len() - 1;
        app.tabs
            .parked_mut()
            .take(open)
            .map(|parked| parked.kept.is_some())
            .collect()
    }

    /// A tab left keeps its page whole while the root has room: shown
    /// again, it is the page as it was left, its layout, its place and
    /// the text typed into its form, nothing fetched. A form's answer
    /// kept so shows with no prompt, and a reload of it still asks.
    #[test]
    fn a_tab_left_keeps_its_page_and_shows_it_unfetched() {
        let table = field_page();
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/long");
        let field = by_id(&app, "f");
        let at = on_control(&app, field);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        key(&mut app, "h");
        key(&mut app, "i");
        key(&mut app, "Escape");
        key(&mut app, "PageDown");
        key(&mut app, "PageDown");
        let (left_at, shown) = (top(&app), laid(&app) as *const Laid);
        let from = table.urls().len();
        key(&mut app, "C-t");
        assert_eq!(kept(&mut app), [true]);
        key(&mut app, "C-1");
        assert!(app.loading.is_none(), "nothing fetched");
        assert_eq!(asked_since(&table, from), Vec::<String>::new());
        assert!(std::ptr::eq(laid(&app), shown), "the same layout");
        assert_eq!(top(&app), left_at);
        assert_eq!(app.current.forms.typed(field), Some("hi"));
        assert_eq!(app.title(), "Long - td-web");
        assert_eq!(kept(&mut app), [false], "the blank tab keeps none");
        // Shown after the window changed, it is laid again for it.
        key(&mut app, "C-2");
        resize(&mut app, 600);
        key(&mut app, "C-1");
        relaid(&mut app);
        assert_eq!(laid(&app).want, app.want());
        assert_eq!(app.current.forms.typed(field), Some("hi"));
        // A form's answer.
        typed(&mut app, "example.org/f");
        let at = on_control(&app, by_id(&app, "go"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        key(&mut app, "C-2");
        key(&mut app, "C-1");
        assert_eq!(app.title(), "Answer - td-web");
        assert!(app.current.pending.is_none(), "shown, not sent again");
        key(&mut app, "C-r");
        assert_eq!(app.status_text(), RESEND_PROMPT);
        idle(&app);
    }

    /// A page kept is laid by nothing while parked: its relayout under way
    /// is cancelled as its tab is left, and asked again once it is shown.
    /// A page whose relayout let its layout go is not kept. A reader view
    /// being made is stopped, and its page kept.
    #[test]
    fn a_tab_left_cancels_its_relayout_and_its_reader_view_being_made() {
        let table = field_page();
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/long");
        app.input(Input::Resize(surface(600)), &mut Board::default());
        let running = app.current.relayout.as_ref().unwrap();
        assert!(!running.let_go);
        let cancel = running.cancel.try_clone().unwrap();
        key(&mut app, "C-t");
        assert_eq!(kept(&mut app), [true]);
        let parked = app.tabs.parked_mut().next().unwrap();
        assert!(parked.kept.as_ref().unwrap().page.relayout.is_none());
        assert!(cancel.load(Ordering::SeqCst), "cancelled");
        key(&mut app, "C-1");
        relaid(&mut app);
        assert_eq!(laid(&app).want, app.want());
        // A reader view being made: stopped, the page kept and shown again
        // as it was, nothing fetched.
        let shown = laid(&app) as *const Laid;
        key(&mut app, "C-M-r");
        assert!(app.loading.is_some());
        let from = table.urls().len();
        key(&mut app, "C-2");
        assert_eq!(kept(&mut app), [true]);
        key(&mut app, "C-1");
        assert!(app.loading.is_none() && app.reading.is_none());
        assert!(std::ptr::eq(laid(&app), shown), "the same layout");
        assert_eq!(app.title(), "Long - td-web");
        assert_eq!(asked_since(&table, from), Vec::<String>::new());
        idle(&app);
        drop(app);
        // A root with no room for two layouts: the relayout lets the
        // layout go, and the page is not kept, though the reserve would
        // keep it.
        let words: String = (0..400).map(|i| format!("<p>words {i} more</p>")).collect();
        let under = |limit: usize| {
            let root = Budget::new(limit).unwrap();
            let mut app = self::app(site().page("https://example.org/p", "text/html", &words));
            app.renderer = Renderer::with_budget(&root, None).unwrap();
            typed(&mut app, "example.org/p");
            (app, root)
        };
        let (app, root) = under(memory::PAGES);
        let used = root.used();
        idle(&app);
        drop(app);
        // Room for the first layout's transient peak above what it keeps,
        // far short of the second layout's ~300 KiB.
        let (mut app, _root) = under(used + (128 << 10));
        app.keep_reserve = 0;
        app.input(Input::Resize(surface(600)), &mut Board::default());
        assert!(app.current.relayout.as_ref().unwrap().let_go);
        key(&mut app, "C-t");
        assert_eq!(kept(&mut app), [false]);
        idle(&app);
    }

    /// Pages kept are let go to their entries, the least recently left
    /// first: past `MAX_KEPT` of them, and while the page root's headroom
    /// is under its reserve, as each turn looks; a page let go so is
    /// fetched again when its tab is shown. A closed tab keeps none.
    #[test]
    fn kept_pages_are_let_go_least_recently_left_first() {
        let table = field_page();
        let mut app = app_over(table.clone());
        for page in ["example.org/a", "example.org/b", "example.org/c"] {
            typed(&mut app, page);
            key(&mut app, "C-t");
        }
        typed(&mut app, "example.org/");
        key(&mut app, "C-t");
        typed(&mut app, "example.org/long");
        key(&mut app, "C-t");
        assert_eq!(kept(&mut app), [false, true, true, true, true]);
        // The root's headroom one byte short: the least recent goes. What
        // was let go is dropped first, so the root is still.
        idle(&app);
        drained(&app.renderer);
        let root = app.renderer.budget();
        app.keep_reserve = root.limit() - root.used() + 1;
        app.poll(0);
        assert_eq!(kept(&mut app), [false, false, true, true, true]);
        app.keep_reserve = KEEP_RESERVE;
        let from = table.urls().len();
        key(&mut app, "C-2");
        settle(&mut app);
        assert_eq!(asked_since(&table, from), ["https://example.org/b"]);
        // A tab closed behind the one shown keeps no page to open again.
        app.close_tab_at(4);
        assert_eq!(app.tabs.len(), 5);
        assert!(app.tabs.closed_mut().all(|closed| closed.kept.is_none()));
        let from = table.urls().len();
        key(&mut app, "C-S-t");
        settle(&mut app);
        assert_eq!(asked_since(&table, from), ["https://example.org/long"]);
        // A navigation begun, and a relayout asked, let pages go before
        // any turn, so the page they make finds the room.
        assert!(kept(&mut app).contains(&true));
        app.keep_reserve = usize::MAX;
        type_address(&mut app, "example.org/c");
        assert!(!kept(&mut app).contains(&true), "at the navigation");
        settle(&mut app);
        app.keep_reserve = KEEP_RESERVE;
        key(&mut app, "C-1");
        key(&mut app, "C-2");
        assert!(kept(&mut app).contains(&true));
        app.keep_reserve = usize::MAX;
        app.input(Input::Resize(surface(700)), &mut Board::default());
        assert!(!kept(&mut app).contains(&true), "at the relayout");
        idle(&app);
    }

    /// A parked tab's history and entry are charged to the window's
    /// budget while it is parked and given back when it is shown; a
    /// budget that refuses them leaves the tab shown and says so.
    #[test]
    fn a_parked_tab_is_charged_to_the_window_and_refused_without_room() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        typed(&mut app, "example.org/a");
        key(&mut app, "C-t");
        let parked = app.tabs.iter().flatten().next().unwrap();
        let held = list_bytes(&parked.back, parked.back.capacity())
            + parked.here.as_ref().map_or(0, Entry::held_bytes);
        assert!(held > list_bytes(&[], parked.back.capacity()));
        assert_eq!(parked._held.bytes(), held, "its history and entry");
        assert!(parked._held.budget().ptr_eq(&app.window_budget));
        assert!(parked.label.budget().ptr_eq(&app.window_budget));
        key(&mut app, "C-1");
        settle(&mut app);
        let parent = app.window_budget.try_clone().unwrap();
        app.window_budget = parent.child(Budget::metadata_bytes() + 16).unwrap();
        key(&mut app, "C-t");
        assert_eq!(app.tabs.len(), 2, "no tab opened");
        assert_eq!(app.tabs.active(), 0);
        assert_eq!(app.status_text(), NO_ROOM_FOR_TAB);
        assert_eq!(app.title(), "A - td-web", "the page shown stays");
        assert!(matches!(app.current.doc.body, Body::Page(_)));
        app.window_budget = parent;
        idle(&app);
    }

    #[test]
    fn a_stopped_step_leaves_the_history_as_it_was() {
        let pages = [
            "https://example.org/a",
            "https://example.org/b",
            "https://example.org/c",
        ];
        let (gate, release) = gate(site(), &pages);
        let mut app = app_over(gate.clone());
        for page in ["example.org/a", "example.org/b", "example.org/c"] {
            type_address(&mut app, page);
            release.send(()).unwrap();
            settle(&mut app);
        }
        let before = history(&app);
        assert_eq!(before.0.len(), 2);
        key(&mut app, "M-Left");
        // Stopped once its request is out, as a slow server holds it.
        wait(&mut app, |_| out(&gate) == 4);
        key(&mut app, "Escape");
        assert!(app.loading.is_none());
        assert_eq!(app.status_text(), "stopped");
        assert_eq!(history(&app), before);
        assert_eq!(app.title(), "C - td-web");
        // Its late answer is not taken.
        release.send(()).unwrap();
        idle(&app);
        app.poll(0);
        assert_eq!(app.title(), "C - td-web");
        assert_eq!(app.address.text(), "https://example.org/c");
        // Two quick steps back go one page back, as the second overtakes
        // the first, which never arrives.
        key(&mut app, "M-Left");
        wait(&mut app, |_| out(&gate) == 5);
        key(&mut app, "M-Left");
        release.send(()).unwrap();
        release.send(()).unwrap();
        settle(&mut app);
        assert_eq!(app.title(), "B - td-web");
        assert_eq!(
            history(&app),
            (
                vec!["https://example.org/a".to_string()],
                vec!["https://example.org/c".to_string()]
            )
        );
        idle(&app);
    }

    /// `Escape` stops a navigation and leaves the page shown as it was.
    #[test]
    fn escape_stops_a_navigation_and_leaves_the_page() {
        let pages = ["https://example.org/a", "https://example.org/b"];
        let (gate, release) = gate(site(), &pages);
        let mut app = app_over(gate.clone());
        type_address(&mut app, "example.org/a");
        release.send(()).unwrap();
        settle(&mut app);
        key(&mut app, "C-a");
        type_address(&mut app, "example.org/b");
        assert_eq!(app.status_text(), "loading https://example.org/b");
        assert_eq!(app.address.text(), "https://example.org/b");
        wait(&mut app, |_| out(&gate) == 2);
        key(&mut app, "Escape");
        assert!(app.loading.is_none());
        assert_eq!(app.status_text(), "stopped");
        assert_eq!(app.address.text(), "https://example.org/a");
        assert_eq!(app.title(), "A - td-web");
        assert_eq!(page_text(&app), "page a");
        assert!(
            app.current.view.selection.is_some(),
            "a stop clears nothing else"
        );
        release.send(()).unwrap();
        idle(&app);
        app.poll(0);
        assert_eq!(app.title(), "A - td-web");
        assert_eq!(history(&app), (vec![], vec![]));
    }

    #[test]
    fn past_the_workers_a_navigation_is_refused_and_the_history_kept() {
        let (gate, release) = gate(site(), &["https://example.org/a"]);
        let mut app = app_over(gate.clone());
        // Each out before the next overtakes it: one stopped before it
        // asks would end, and free its worker, at once.
        for started in 1..=MAX_WORKERS {
            type_address(&mut app, "example.org/a");
            wait(&mut app, |_| out(&gate) == started);
        }
        assert_eq!(app.workers.load(Ordering::SeqCst), MAX_WORKERS);
        type_address(&mut app, "example.org/b");
        assert!(
            app.status_text().contains("still loading"),
            "{}",
            app.status_text()
        );
        assert_eq!(
            app.loading.as_ref().unwrap().url.text(),
            "https://example.org/a"
        );
        for _ in 0..MAX_WORKERS {
            release.send(()).unwrap();
        }
        settle(&mut app);
        idle(&app);
        assert_eq!(app.title(), "A - td-web");
        assert_eq!(history(&app), (vec![], vec![]));
    }

    #[test]
    fn browser_diagnostic_for_a_refused_navigation_keeps_the_restored_entry() {
        let worker = fetch::tests::observe_worker(204, |fetcher| {
            let root = crate::memory::root(usize::MAX).unwrap();
            let renderer = Renderer::with_budget(&root, None).unwrap();
            let mut app = App::with_renderer(fetcher.clone(), surface(800), renderer).unwrap();
            let entry = || Entry {
                url: Url::parse("https://example.org/a").unwrap(),
                fragment: Some("here".into()),
                top: Some(Anchor {
                    place: Place::default(),
                    dy: 12.0,
                }),
                posted: None,
                encoding: None,
                context: Context::SameSite,
                resume: Some(Context::SameSite.into()),
                source: false,
            };
            // The page's tally, and the host, origin, path and fragment,
            // each need one buffer.
            for attempts in 0..=5 {
                app.message = None;
                with_window_admission(&mut app, attempts, |app| {
                    app.load_restoring(entry(), Motion::Reload, true, Context::SameSite);
                });
                if attempts < 5 {
                    assert!(app.loading.is_none());
                    assert_eq!(app.current.held.take().as_ref(), Some(&entry()));
                    assert!(matches!(
                        app.message,
                        Some(Cow::Borrowed(
                            "the page could not be started: memory exhausted"
                        ))
                    ));
                    assert_eq!(app.workers.load(Ordering::SeqCst), 0);
                } else {
                    assert!(app.loading.is_some());
                    settle(&mut app);
                    assert_eq!(app.current.fragment, entry().fragment);
                }
            }
        });
        assert_eq!(worker.name(), None);
        let worker = fetch::tests::observe_worker(204, |fetcher| {
            let mut app = app_over(fetcher.clone());
            app.open("https://example.org/a#here");
            settle(&mut app);
            assert_eq!(app.current.fragment.as_deref(), Some("here"));
        });
        assert_eq!(worker.name(), Some("td-web fetch"));
    }

    #[test]
    fn browser_diagnostic_for_a_refused_replacement_keeps_the_pending_fetch() {
        let (gate, release) = gate(site(), &["https://example.org/a"]);
        let root = crate::memory::root(usize::MAX).unwrap();
        let renderer = Renderer::with_budget(&root, None).unwrap();
        let mut app = App::with_renderer(gate.clone(), surface(800), renderer).unwrap();
        app.open("https://example.org/a");
        wait(&mut app, |_| out(&gate) == 1);
        with_window_admission(&mut app, 0, |app| app.open("https://example.org/b"));
        assert!(matches!(
            app.message,
            Some(Cow::Borrowed(
                "the page could not be started: memory exhausted"
            ))
        ));
        assert_eq!(app.workers.load(Ordering::SeqCst), 1);
        assert_eq!(
            app.loading.as_ref().unwrap().url.text(),
            "https://example.org/a"
        );
        release.send(()).unwrap();
        settle(&mut app);
        idle(&app);
        assert_eq!(started(&gate), ["https://example.org/a"]);
        assert_eq!(app.title(), "A - td-web");
    }

    #[test]
    fn browser_diagnostics_for_invalid_targets_follow_the_page_root() {
        let root = crate::memory::root(8192).unwrap();
        let renderer = Renderer::with_budget(&root, None).unwrap();
        let table = Table::default().page(
            "https://example.org/p",
            "text/html",
            "<img src='http://[bad'><a href='http://[bad'>bad</a><a href='mailto:x'>mail</a>",
        );
        let mut app = App::with_renderer(Arc::new(table), surface(800), renderer).unwrap();
        typed(&mut app, "example.org/p");
        pictured(&mut app);
        idle(&app);
        let image = laid(&app).tree().pictures()[0];
        app.follow_src(image, false);
        assert!(app.status_text().starts_with("the picture is not opened: "));
        app.follow_link(0, false);
        assert!(app.status_text().starts_with("the link is not followed: "));
        app.follow_link(1, false);
        assert_eq!(app.status_text(), "td-web does not open mailto addresses");
        while td_alloc::Reservations::admit_allocation(&root).is_ok() {}
        app.follow_src(image, false);
        assert!(matches!(
            app.message,
            Some(Cow::Borrowed("the picture is not opened"))
        ));
        app.follow_link(0, false);
        assert!(matches!(
            app.message,
            Some(Cow::Borrowed("the link is not followed"))
        ));
        app.follow_link(1, false);
        assert!(matches!(
            app.message,
            Some(Cow::Borrowed("td-web does not open this address scheme"))
        ));
        app.open("https://example.org/next#here");
        assert!(matches!(
            app.message,
            Some(Cow::Borrowed(
                "the page could not be started: memory exhausted"
            ))
        ));
        assert_eq!(app.workers.load(Ordering::SeqCst), 0);
        assert!(app.loading.is_none());
        assert!(app.back.is_empty());
    }

    #[test]
    fn browser_diagnostic_for_a_control_socket_keeps_its_path_and_cause() {
        let error = run(None, Some("relative".into()), false, false).unwrap_err();
        assert!(error
            .to_string()
            .starts_with("control socket relative: control socket needs an absolute"));
    }

    #[test]
    fn another_scheme_is_named_not_opened() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        assert_eq!(
            app.status_text(),
            "mailto:x@example.org",
            "the focused link"
        );
        key(&mut app, "Return");
        assert!(app.loading.is_none());
        assert!(
            app.status_text().contains("does not open mailto"),
            "{}",
            app.status_text()
        );
        key(&mut app, "Tab");
        assert_eq!(
            app.status_text(),
            "https://example.org/a",
            "said until the next input"
        );
    }

    /// Waits for the save out to answer; what the status row then says.
    /// A deadline on a hang rather than a count of polls: the save's
    /// write and syncs share a loaded host's disk with its checks.
    fn save_done(app: &mut App) -> String {
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline {
            app.poll(0);
            if app.saving.is_none() {
                return app.status_text().into_owned();
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the save did not answer");
    }

    fn downloads_site() -> Table {
        Table::default()
            .reply(
                "https://example.org/report",
                200,
                &[
                    ("content-type", "application/pdf"),
                    (
                        "content-disposition",
                        "attachment; filename=\"Q3 report.pdf\"",
                    ),
                ],
                b"%PDF-1.7 body",
            )
            .page("https://example.org/notes.txt", "text/plain", "some notes")
            .reply(
                "https://example.org/gone",
                404,
                &[("content-type", "application/zip")],
                b"PK",
            )
    }

    /// A home with an empty Downloads, as a host run's or a granted view.
    fn home() -> td_fs::TempDir {
        let temp = td_fs::TempDir::new("td-web-app-save").unwrap();
        std::fs::create_dir(temp.join("Downloads")).unwrap();
        temp
    }

    #[test]
    fn ctrl_o_opens_only_a_pdf_and_only_with_a_viewer_beside_td_web() {
        let table = Arc::new(downloads_site());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/report");
        assert!(app.current.doc.pdf);
        // No td-pdf-view is beside a test's binary.
        key(&mut app, "C-o");
        assert_eq!(
            app.status_text(),
            "not opened: td-pdf-view is not beside td-web"
        );
        typed(&mut app, "example.org/notes.txt");
        assert!(!app.current.doc.pdf);
        key(&mut app, "C-o");
        assert!(
            app.status_text().starts_with("Ctrl+O opens a PDF"),
            "{}",
            app.status_text()
        );
        idle(&app);
    }

    /// Waits for every viewer `Ctrl+O` started to end, then polls.
    fn viewers_done(app: &mut App) {
        let deadline = std::time::Instant::now() + WAIT;
        while app.viewers.running.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll(0);
    }

    #[test]
    fn a_pdf_is_written_to_the_viewer_and_a_refusal_said() {
        // Stand-ins, where the host has them: `cat -` reads the document
        // and ends well, as a viewer that showed it; `ls -` ends with 2,
        // td_ui::viewer::REFUSED, as td-pdf-view refusing a document, where
        // this host's `ls` does (GNU's and uutils' do, busybox's not);
        // `false` ends with 1, failing otherwise.
        let (cat, ls, fails) = (
            std::path::Path::new("/bin/cat"),
            std::path::Path::new("/bin/ls"),
            std::path::Path::new("/bin/false"),
        );
        let refusing = ls.is_file()
            && std::process::Command::new(ls)
                .arg("-")
                .current_dir("/")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.code() == Some(2));
        if !cat.is_file() || !fails.is_file() || !refusing {
            eprintln!("no stand-in viewers on this host: the writer path is not run");
            return;
        }
        let table = Arc::new(downloads_site());
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/report");
        app.open_pdf_with(Some(cat.to_path_buf()));
        assert_eq!(app.status_text(), "opened in td-pdf-view");
        viewers_done(&mut app);
        assert_eq!(app.viewers.running.load(Ordering::SeqCst), 0);
        assert_eq!(app.status_text(), "opened in td-pdf-view");
        app.open_pdf_with(Some(ls.to_path_buf()));
        viewers_done(&mut app);
        assert!(
            app.status_text()
                .starts_with("td-pdf-view could not open it"),
            "{}",
            app.status_text()
        );
        // A viewer failing otherwise is said too.
        app.open_pdf_with(Some(fails.to_path_buf()));
        viewers_done(&mut app);
        assert_eq!(app.status_text(), "td-pdf-view ended with an error");
        // The control seam's key is not the person's.
        app.driven = true;
        app.open_pdf_with(Some(cat.to_path_buf()));
        assert!(
            app.status_text().contains("control seam"),
            "{}",
            app.status_text()
        );
        app.driven = false;
        // The body stays kept, for Ctrl+S, and was never fetched again.
        assert!(app.current.doc.holds());
        assert_eq!(table.reach().len(), 1);
        // No more than MAX_VIEWERS run at once.
        app.viewers.running.store(MAX_VIEWERS, Ordering::SeqCst);
        app.open_pdf_with(Some(cat.to_path_buf()));
        assert_eq!(
            app.status_text(),
            "not opened: td-pdf-view is open four times already"
        );
        app.viewers.running.store(0, Ordering::SeqCst);
        idle(&app);
    }

    #[test]
    fn ctrl_s_saves_a_reply_not_shown_as_it_came_and_keeps_it() {
        let temp = home();
        let table = Arc::new(downloads_site());
        let mut app = app_over(table.clone());
        app.home = Some(temp.to_path_buf());
        typed(&mut app, "example.org/report");
        key(&mut app, "C-s");
        assert_eq!(app.status_text(), "saving in Downloads");
        assert_eq!(
            save_done(&mut app),
            "saved 13 bytes of example.org/report in Downloads as Q3 report.pdf"
        );
        let saved = temp.join("Downloads/Q3 report.pdf");
        assert_eq!(std::fs::read(saved).unwrap(), b"%PDF-1.7 body");
        assert_eq!(table.reach().len(), 1, "the body kept, not fetched again");
        // Kept still, shared with td-pdf-view: the next save writes it
        // again, not fetched, under the next free name.
        key(&mut app, "C-s");
        assert_eq!(
            save_done(&mut app),
            "saved 13 bytes of example.org/report in Downloads as Q3 report (2).pdf"
        );
        assert_eq!(table.reach().len(), 1, "still the body kept");
        idle(&app);
        temp.cleanup().unwrap();
    }

    #[test]
    fn a_written_file_reports_a_directory_sync_failure_even_without_detail_space() {
        // A Linux path descriptor identifies the directory but cannot sync it.
        use std::os::unix::fs::OpenOptionsExt;
        let temp = home();
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(0o10000000)
            .open(temp.join("Downloads"))
            .unwrap();
        let table = downloads_site();
        let jar = jar();
        for attempts in 0..64 {
            let url = Url::parse("https://example.org/notes.txt").unwrap();
            let state = SaveState {
                total: AtomicUsize::new(0),
                written: AtomicUsize::new(usize::MAX),
                phase: AtomicU8::new(FETCHING),
                admission: td_alloc::Alloc::new(attempts),
                columns: 78,
            };
            let message = saved(
                &table,
                &jar,
                &dir,
                url,
                saving::Payload::Get(Context::SameSite.into(), Screen::NONE),
                &state,
            )
            .unwrap();
            let path = temp.join("Downloads/notes.txt");
            if path.exists() {
                assert_eq!(std::fs::read(&path).unwrap(), b"some notes");
                assert_eq!(
                    message,
                    "saved in Downloads, but Downloads could not be synced"
                );
                temp.cleanup().unwrap();
                return;
            }
            assert_eq!(message, "not saved: no memory");
        }
        panic!("no write within the reservation sweep");
    }

    #[test]
    fn the_save_status_cuts_the_path_then_the_subdomains() {
        let long = "a".repeat(63);
        for (url, expected) in [
            (format!("https://a/{}", "q".repeat(58)), None),
            (
                format!("https://a/{}?q", "q".repeat(58)),
                Some(format!("a/{}…", "q".repeat(57))),
            ),
            (
                format!("https://{long}.www.example.org/path"),
                Some("…www.example.org…".to_string()),
            ),
        ] {
            let parsed = Url::parse(&url).unwrap();
            let expected = expected.unwrap_or_else(|| url[8..].to_owned());
            assert_eq!(shown::bare(&parsed, MAX_SAVED_URL).to_string(), expected);
        }
    }

    #[test]
    fn a_save_shares_one_allowance_from_downloads_through_its_worker() {
        let temp = home();
        let downloads = temp.join("Downloads");
        std::fs::write(downloads.join("Q3 report.pdf"), b"existing").unwrap();
        let copy = downloads.join("Q3 report (2).pdf");
        let mut app = app_over(Arc::new(downloads_site()));
        app.home = Some(temp.to_path_buf());
        typed(&mut app, "example.org/report");
        let mut refused_in_window = false;
        let mut refused_on_worker = false;
        let mut saved_without_detail = false;
        for attempts in 0..64 {
            app.save(td_alloc::Alloc::new(attempts));
            let started = app.saving.is_some();
            let message = save_done(&mut app);
            idle(&app);
            assert_eq!(
                std::fs::read(downloads.join("Q3 report.pdf")).unwrap(),
                b"existing"
            );
            if message == "not saved: no memory" {
                assert!(!copy.exists());
                refused_in_window |= !started;
                refused_on_worker |= started;
                continue;
            }
            assert_eq!(std::fs::read(&copy).unwrap(), b"%PDF-1.7 body");
            if message == "saved in Downloads" {
                saved_without_detail = true;
                std::fs::remove_file(&copy).unwrap();
                continue;
            }
            assert_eq!(
                message,
                "saved 13 bytes of example.org/report in Downloads as Q3 report (2).pdf"
            );
            assert!(refused_in_window && refused_on_worker && saved_without_detail);
            temp.cleanup().unwrap();
            return;
        }
        panic!("a complete save exceeded the reservation sweep");
    }

    /// A site setting a Strict and a Lax cookie on its home page, which
    /// links to its own `/next`; and another site linking and redirecting
    /// there.
    fn cookie_sites() -> Table {
        Table::default()
            .reply(
                "https://example.org/",
                200,
                &[
                    ("content-type", "text/html"),
                    ("set-cookie", "s=1; SameSite=Strict"),
                    ("set-cookie", "l=1"),
                ],
                b"<title>Home</title><p><a href=/next>next</a>",
            )
            .page(
                "https://example.org/next",
                "text/plain",
                "next, as its server sends it",
            )
            .page(
                "https://other.example/",
                "text/html",
                "<title>Other</title><p><a href=\"https://example.org/next\">there</a>",
            )
            .redirect("https://other.example/go", "https://example.org/next")
            .page(
                "https://other.example/i",
                "text/html",
                "<p><img src=\"https://example.org/pic\" alt=picture>",
            )
            .page("https://example.org/pic", "text/plain", "not a picture")
            .reply(
                "https://example.org/late",
                200,
                &[("content-type", "text/plain"), ("set-cookie", "late=1")],
                b"late",
            )
    }

    #[test]
    fn strict_cookies_go_where_the_person_or_the_site_itself_chose() {
        let temp = home();
        let table = Arc::new(cookie_sites());
        let mut app = app_over(table.clone());
        app.home = Some(temp.to_path_buf());
        let last = |table: &Table| table.sent().last().cloned().unwrap();
        let next = |cookies: &str| ("https://example.org/next".to_string(), cookies.to_string());
        typed(&mut app, "example.org/");
        assert_eq!(last(&table).1, "", "none kept yet");
        // A link of the site's own.
        key(&mut app, "Tab");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(last(&table), next("s=1; l=1"));
        // A reload, a history step and a save are the person's.
        table.cookies.lock().unwrap().clear();
        key(&mut app, "C-r");
        settle(&mut app);
        key(&mut app, "M-Left");
        settle(&mut app);
        key(&mut app, "M-Right");
        settle(&mut app);
        key(&mut app, "C-s");
        assert!(save_done(&mut app).starts_with("saved"));
        let home = ("https://example.org/".to_string(), "s=1; l=1".to_string());
        let each = [next("s=1; l=1"), home, next("s=1; l=1"), next("s=1; l=1")];
        assert_eq!(table.sent(), each);
        // Led from another site, by a link or a redirect: not the Strict.
        typed(&mut app, "other.example/");
        assert_eq!(last(&table).1, "", "another site's own");
        key(&mut app, "Tab");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(last(&table), next("l=1"));
        typed(&mut app, "other.example/go");
        assert_eq!(last(&table), next("l=1"));
        // So does a picture with no link that another site's page shows.
        typed(&mut app, "other.example/i");
        // Its picture's own fetch, another site's subresource, sent none.
        wait(&mut app, |app| app.slots.out() == 0);
        let pic = ("https://example.org/pic".to_string(), String::new());
        assert_eq!(last(&table), pic);
        let image = point(&app, 0, 1);
        app.mouse(PointerPhase::Press, image, false);
        app.mouse(PointerPhase::Release, image, false);
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/pic");
        assert_eq!(last(&table).1, "l=1");
        // Typed, it is the person's choice again.
        typed(&mut app, "example.org/next");
        assert_eq!(last(&table), next("s=1; l=1"));
        // A link another program hands td-web is no choice of the
        // person's, though the page shown is of its site.
        let (links, window) = mpsc::sync_channel(1);
        app.links = Some(window);
        links.send("https://example.org/".to_string()).unwrap();
        settle(&mut app);
        let home = ("https://example.org/".to_string(), "l=1".to_string());
        assert_eq!(last(&table), home);
        idle(&app);
        temp.cleanup().unwrap();
    }

    /// A page's own site's sheets and pictures send its cookies, Strict
    /// ones too, and keep theirs; another site's send and keep none; and
    /// a `data:` picture asks nothing.
    #[test]
    fn a_pages_own_subresources_have_its_cookies_and_anothers_none() {
        let page = "<link rel=stylesheet href=/a.css>\
                    <link rel=stylesheet href=\"https://cdn.example/b.css\">\
                    <p><img src=/p.png alt=own> <img src=\"https://cdn.example/q.png\" alt=cdn>\
                    <img src=\"data:image/png;base64,AAAA\" alt=data>";
        let set = |cookie| [("content-type", "text/css"), ("set-cookie", cookie)];
        let picture = |cookie| [("content-type", "image/png"), ("set-cookie", cookie)];
        let table = Arc::new(
            Table::default()
                .reply(
                    "https://example.org/",
                    200,
                    &[
                        ("content-type", "text/html"),
                        ("set-cookie", "s=1; SameSite=Strict"),
                        ("set-cookie", "l=1"),
                    ],
                    page.as_bytes(),
                )
                .reply("https://example.org/a.css", 200, &set("a=1"), b"p{}")
                .reply("https://cdn.example/b.css", 200, &set("b=1"), b"p{}")
                .reply("https://example.org/p.png", 200, &picture("p=1"), b"x")
                .reply("https://cdn.example/q.png", 200, &picture("q=1"), b"x")
                .page("https://example.org/next", "text/plain", "next")
                .page("https://cdn.example/next", "text/plain", "next"),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/");
        wait(&mut app, |app| {
            app.slots.out() == 0 && app.workers.load(Ordering::SeqCst) == 0
        });
        let sent = table.sent();
        let of = |at: &str| {
            let all: Vec<&str> = sent
                .iter()
                .filter(|(url, _)| url == at)
                .map(|(_, cookie)| cookie.as_str())
                .collect();
            assert_eq!(all.len(), 1, "{at}: {sent:?}");
            all.first().copied().unwrap_or_default().to_string()
        };
        assert_eq!(of("https://example.org/a.css"), "s=1; l=1");
        // Asked once the sheets have come, so after a=1 was kept.
        assert_eq!(of("https://example.org/p.png"), "s=1; l=1; a=1");
        assert_eq!(of("https://cdn.example/b.css"), "");
        assert_eq!(of("https://cdn.example/q.png"), "");
        assert!(
            table.urls().iter().all(|url| !url.starts_with("data:")),
            "{sent:?}"
        );
        // Kept: the page's own site's; not another's.
        typed(&mut app, "example.org/next");
        let next = table.sent().last().cloned().unwrap();
        assert_eq!(next.1, "s=1; l=1; a=1; p=1");
        typed(&mut app, "https://cdn.example/next");
        assert_eq!(table.sent().last().cloned().unwrap().1, "");
    }

    /// A sheet another site's sheet imports has none of the page's
    /// cookies, of the page's site though it is, nor does one it imports
    /// through a `data:` sheet; a page whose `<base href>` names another
    /// site gives its pictures on that site none.
    #[test]
    fn neither_another_sites_import_nor_a_base_reaches_the_pages_cookies() {
        let css = |cookie| [("content-type", "text/css"), ("set-cookie", cookie)];
        let theme = "@import 'https://example.org/me.css'; \
                     @import 'data:text/css,@import \"https://example.org/deep.css\";';";
        let table = Arc::new(
            Table::default()
                .reply(
                    "https://example.org/",
                    200,
                    &[
                        ("content-type", "text/html"),
                        ("set-cookie", "s=1; SameSite=Strict"),
                    ],
                    b"<link rel=stylesheet href=\"https://cdn.example/theme.css\"><p>home",
                )
                .reply(
                    "https://cdn.example/theme.css",
                    200,
                    &css("t=1"),
                    theme.as_bytes(),
                )
                .reply("https://example.org/me.css", 200, &css("me=1"), b"p{}")
                .reply("https://example.org/deep.css", 200, &css("deep=1"), b"p{}")
                .page(
                    "https://cdn.example/b",
                    "text/html",
                    "<base href=\"https://example.org/\"><p><img src=p.png alt=based>",
                )
                .reply(
                    "https://example.org/p.png",
                    200,
                    &[("content-type", "image/png"), ("set-cookie", "p=1")],
                    b"x",
                )
                .page("https://example.org/next", "text/plain", "next"),
        );
        let mut app = app_over(table.clone());
        let quiet = |app: &App| app.slots.out() == 0 && app.workers.load(Ordering::SeqCst) == 0;
        typed(&mut app, "example.org/");
        wait(&mut app, quiet);
        typed(&mut app, "https://cdn.example/b");
        wait(&mut app, quiet);
        let sent = table.sent();
        for at in [
            "https://example.org/me.css",
            "https://example.org/deep.css",
            "https://example.org/p.png",
        ] {
            let had: Vec<&str> = sent
                .iter()
                .filter(|(url, _)| url == at)
                .map(|(_, cookie)| cookie.as_str())
                .collect();
            assert_eq!(had, [""], "{at}: {sent:?}");
        }
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "s=1", "none of theirs kept");
    }

    /// A background picture of the page's site a foreign sheet names has
    /// none of the page's cookies, `Strict` or not: one another site's
    /// linked sheet names, one a sheet redirected from another site to
    /// the page's names, and one a `data:` sheet another site's sheet
    /// imports names. One the page's own sheet or a `style` attribute
    /// names has them; one of the page's site both name is fetched once
    /// each way, whichever is named first; and another site's both name
    /// is fetched once.
    #[test]
    fn a_foreign_sheets_background_pictures_have_none_of_the_pages_cookies() {
        let theme = "@import 'data:text/css,.c{background:url(https://example.org/c.png)}';\
                     .a{background:url(https://example.org/a.png)}\
                     .e{background:url(https://example.org/e.png)}\
                     .i{background:url(https://example.org/h.png)}\
                     .k{background:url(s.png)}";
        let page = "<link rel=stylesheet href=\"https://cdn.example/theme.css\">\
                    <link rel=stylesheet href=\"https://cdn.example/hop.css\">\
                    <link rel=stylesheet href=/own.css>\
                    <style>div{width:4px;height:4px}</style><body style=margin:0>\
                    <div class=a></div><div class=b></div><div class=c></div>\
                    <div class=d></div><div class=e></div><div class=f></div>\
                    <div style=background:url(g.png)></div>\
                    <div class=h></div><div class=i></div>\
                    <div class=j></div><div class=k></div>";
        let pictures = [
            "https://example.org/a.png",
            "https://example.org/b.png",
            "https://example.org/c.png",
            "https://example.org/d.png",
            "https://example.org/e.png",
            "https://example.org/g.png",
            "https://example.org/h.png",
            "https://cdn.example/s.png",
        ];
        let mut table = Table::default()
            .reply(
                "https://example.org/",
                200,
                &[
                    ("content-type", "text/html"),
                    ("set-cookie", "s=1; SameSite=Strict"),
                    ("set-cookie", "l=1"),
                ],
                page.as_bytes(),
            )
            .sheet("https://cdn.example/theme.css", theme)
            .redirect("https://cdn.example/hop.css", "https://example.org/hop.css")
            .sheet("https://example.org/hop.css", ".b{background:url(b.png)}")
            .sheet(
                "https://example.org/own.css",
                ".d{background:url(d.png)} .f{background:url(e.png)}\
                 .h{background:url(h.png)}\
                 .j{background:url(https://cdn.example/s.png)}",
            );
        for url in pictures {
            table = table.picture(url, &png(4, 4, [255, 0, 0]));
        }
        let table = Arc::new(table);
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/");
        pictured(&mut app);
        wait(&mut app, |app| {
            app.slots.out() == 0 && app.workers.load(Ordering::SeqCst) == 0
        });
        let sent = table.sent();
        // Each at once, so a fetch with the page's cookies shows them all.
        let had: Vec<(&str, Vec<&str>)> = pictures
            .iter()
            .map(|&url| {
                let mut cookies: Vec<&str> = sent
                    .iter()
                    .filter(|(at, _)| at == url)
                    .map(|(_, cookie)| cookie.as_str())
                    .collect();
                cookies.sort_unstable();
                (url, cookies)
            })
            .collect();
        let own = "s=1; l=1";
        let ways = [
            vec![""],
            vec![""],
            vec![""],
            vec![own],
            vec!["", own],
            vec![own],
            vec!["", own],
            vec![""],
        ];
        let want: Vec<(&str, Vec<&str>)> = pictures.into_iter().zip(ways).collect();
        assert_eq!(had, want, "{sent:?}");
    }

    /// A picture whose fetch is out when its page is left keeps none of
    /// its answer's cookies.
    #[test]
    fn a_picture_of_a_page_left_keeps_no_cookie() {
        let pic = "https://example.org/p.png";
        let table = Table::default()
            .page(
                "https://example.org/",
                "text/html",
                "<p><img src=/p.png alt=p>",
            )
            .reply(
                pic,
                200,
                &[("content-type", "image/png"), ("set-cookie", "p=1")],
                b"x",
            )
            .page("https://example.org/next", "text/plain", "next");
        let (gate, release) = gate(table, &[pic]);
        let mut app = app_over(gate.clone());
        typed(&mut app, "example.org/");
        wait(&mut app, |_| out(&gate) == 2);
        typed(&mut app, "example.org/next");
        release.send(()).unwrap();
        wait(&mut app, |app| app.slots.out() == 0);
        typed(&mut app, "example.org/next");
        assert_eq!(gate.table.sent().last().unwrap().1, "", "p=1 not kept");
    }

    /// Ctrl+Shift+Delete forgets every cookie, wherever the focus is,
    /// and the status row says how many; the next request sends none,
    /// and cookies are kept again after.
    #[test]
    fn ctrl_shift_delete_forgets_every_cookie() {
        let one = [("content-type", "text/plain"), ("set-cookie", "o=1")];
        let table = Arc::new(cookie_sites().reply("https://example.org/one", 200, &one, b"one"));
        let mut app = app_over(table.clone());
        assert_eq!(app.focus, Focus::Address);
        key(&mut app, "C-S-Delete");
        assert_eq!(app.status_text(), "no cookies to forget");
        // From the page.
        typed(&mut app, "example.org/");
        assert_eq!(app.focus, Focus::Page);
        key(&mut app, "C-S-Delete");
        assert_eq!(app.status_text(), "forgot 2 cookies");
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "");
        // From the address row, one.
        typed(&mut app, "example.org/one");
        key(&mut app, "C-l");
        assert_eq!(app.focus, Focus::Address);
        key(&mut app, "C-S-Delete");
        assert_eq!(app.status_text(), "forgot 1 cookie");
        // From the find row, its text untouched.
        typed(&mut app, "example.org/");
        key(&mut app, "C-f");
        assert_eq!(app.focus, Focus::Find);
        key(&mut app, "x");
        assert_eq!(app.query.text(), "x");
        key(&mut app, "C-S-Delete");
        assert_eq!(app.status_text(), "forgot 2 cookies");
        assert_eq!(app.focus, Focus::Find);
        assert_eq!(app.query.text(), "x");
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "");
        typed(&mut app, "example.org/");
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "s=1; l=1", "kept again");
        app.forget_cookies(td_alloc::Alloc::new(0));
        assert_eq!(app.status_text(), "forgot every cookie");
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "");
        assert!(BROWSER_KEYS
            .iter()
            .any(|(keys, _)| *keys == "Ctrl+Shift+Delete"));
    }

    /// Cookies the profile refused are said once a run on the status row.
    #[test]
    fn refused_cookies_are_said_once() {
        let mut app = app_over(Arc::new(cookie_sites()));
        app.message = None;
        app.poll(0);
        assert_ne!(app.status_text(), cookies::UNKEPT_NOTICE);
        app.cookies.refuse();
        app.poll(0);
        assert_eq!(app.status_text(), cookies::UNKEPT_NOTICE);
        app.message = None;
        app.cookies.refuse();
        app.poll(0);
        assert_ne!(app.status_text(), cookies::UNKEPT_NOTICE);
    }

    /// Cookies the profile forgot, but whose bytes a refused rewrite left
    /// in its file, are said to be so.
    #[test]
    fn a_refused_rewrite_is_said() {
        let dir = td_fs::TempDir::new("td-web-forget").unwrap();
        let mut app = app_over(Arc::new(cookie_sites()));
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        app.keep_profile(crate::profile::open_at(&file, &aside));
        typed(&mut app, "example.org/");
        // td-kv writes its rewrite here, which a directory refuses.
        std::fs::create_dir(dir.path().join("td-web/profile.tdkv.compact")).unwrap();
        key(&mut app, "C-S-Delete");
        assert_eq!(app.status_text(), FORGOT_NOT_REWRITTEN);
    }

    /// A window over `table` keeping its profile in `dir`.
    fn app_with_profile(table: Arc<Table>, dir: &td_fs::TempDir) -> App {
        let mut app = app_over(table);
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        app.keep_profile(crate::profile::open_at(&file, &aside));
        assert!(app.profile.is_ok());
        app
    }

    /// The history's rows, as `url title visits`.
    fn history_rows(app: &App) -> Vec<String> {
        let mut rows = Vec::new();
        if let Ok(profile) = &app.profile {
            profile.each(&crate::profile::HISTORY, |key, value| {
                let title = std::str::from_utf8(&value[12..]).unwrap();
                let visits = u32::from_be_bytes(value[8..12].try_into().unwrap());
                rows.push(format!(
                    "{} {title} {visits}",
                    std::str::from_utf8(key).unwrap()
                ));
            });
        }
        rows
    }

    /// A page a site answered with success is recorded with its title, a
    /// visit again counted; an error page and a failed answer are not;
    /// `Ctrl+Shift+Backspace` forgets them all.
    #[test]
    fn the_history_records_pages_and_forgets_them() {
        let dir = td_fs::TempDir::new("td-web-history").unwrap();
        let table = Arc::new(cookie_sites().reply(
            "https://example.org/gone",
            404,
            &[("content-type", "text/plain")],
            b"no",
        ));
        let mut app = app_with_profile(table, &dir);
        typed(&mut app, "example.org/");
        typed(&mut app, "example.org/next");
        typed(&mut app, "example.org/");
        typed(&mut app, "example.org/gone");
        typed(&mut app, "nowhere.example/");
        assert_eq!(
            history_rows(&app),
            ["https://example.org/ Home 2", "https://example.org/next  1"]
        );
        key(&mut app, "C-S-Backspace");
        assert_eq!(app.status_text(), "forgot 2 pages of the history");
        assert!(history_rows(&app).is_empty());
        key(&mut app, "C-S-Backspace");
        assert_eq!(app.status_text(), "no history to forget");
        // A rewrite the disk refuses is said, the history gone all the
        // same; td-kv writes its rewrite where this directory stands.
        typed(&mut app, "example.org/next");
        std::fs::create_dir(dir.path().join("td-web/profile.tdkv.compact")).unwrap();
        key(&mut app, "C-S-Backspace");
        assert!(
            app.status_text()
                .starts_with("the history is forgotten, but its pages stay"),
            "{}",
            app.status_text()
        );
        assert!(history_rows(&app).is_empty());
        let mut bare = app_over(Arc::new(cookie_sites()));
        key(&mut bare, "C-S-Backspace");
        assert_eq!(bare.status_text(), "no history is kept");
    }

    /// The window's jars hold at most two terms: a private jar a fetch
    /// still holds after the window left private shares its term with
    /// the next, never a third.
    #[test]
    fn private_jars_share_one_term() {
        let dir = td_fs::TempDir::new("td-web-private").unwrap();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        let term = app.private_terms.0.try_clone().unwrap();
        let none = term.used();
        key(&mut app, "C-S-p");
        assert!(app.private);
        let one = term.used() - none;
        assert!(one > 0);
        // As a fetch out when the window leaves would hold it.
        let held = app.cookies.try_clone().unwrap();
        key(&mut app, "C-S-p");
        assert!(!app.private);
        assert_eq!(term.used() - none, one, "held");
        key(&mut app, "C-S-p");
        assert!(app.private);
        assert_eq!(term.used() - none, 2 * one, "the same term");
        drop(held);
        assert_eq!(term.used() - none, one);
        assert_eq!(term.limit(), cookies::TERM);
    }

    /// `Ctrl+H` shows the history, the page before a step back; a link on
    /// it goes to its page as one typed does, with the site's `Strict`
    /// cookies.
    #[test]
    fn the_history_page_lists_and_follows_the_pages_visited() {
        let dir = td_fs::TempDir::new("td-web-history").unwrap();
        let table = Arc::new(cookie_sites());
        let mut app = app_with_profile(table.clone(), &dir);
        typed(&mut app, "example.org/");
        typed(&mut app, "example.org/next");
        key(&mut app, "C-h");
        settle(&mut app);
        assert_eq!(app.title, "History - td-web");
        assert!(app.current.doc.url.is_none());
        let text = page_text(&app);
        // Two visits within a second may list either first; `pages.rs`
        // holds the order.
        assert!(text.contains("https://example.org/next") && text.contains("Home"));
        assert_eq!(app.back.len(), 2);
        key(&mut app, "Tab");
        key(&mut app, "Return");
        settle(&mut app);
        let followed = app.current.doc.url.as_ref().unwrap().text();
        assert!(followed.starts_with("https://example.org/"), "{followed}");
        assert_eq!(table.sent().last().unwrap().1, "s=1; l=1", "as one typed");
        // The history page itself is no step.
        assert_eq!(app.back.len(), 2);
        key(&mut app, "M-Left");
        settle(&mut app);
        assert_eq!(
            app.current.doc.url.as_ref().unwrap().text(),
            "https://example.org/next"
        );
        let mut bare = app_over(Arc::new(cookie_sites()));
        key(&mut bare, "C-h");
        assert_eq!(bare.status_text(), "no history is kept");
    }

    /// On the paper a page let go for a picture's room left, `Ctrl+H`
    /// keeps that page's held entry as its step back, as an arrival does;
    /// the forward steps and a prompt the page waited on go.
    #[test]
    fn the_history_page_steps_back_to_a_page_let_go() {
        let dir = td_fs::TempDir::new("td-web-history").unwrap();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        typed(&mut app, "example.org/");
        typed(&mut app, "example.org/next");
        key(&mut app, "M-Left");
        settle(&mut app);
        assert_eq!(history(&app).1, ["https://example.org/next"]);
        app.make_room();
        assert!(app.current.held.is_some(), "the paper");
        // A key takes a waiting prompt before it reaches the window, so
        // this is the window's own call, as the key's would be.
        app.current.pending = Some((Pending::Resend(Motion::Reload), RESEND_PROMPT));
        app.message = Some(Cow::Borrowed(RESEND_PROMPT));
        app.show_history();
        assert_eq!(history(&app), (vec!["https://example.org/".into()], vec![]));
        assert!(app.current.held.is_none());
        assert!(app.current.pending.is_none());
        assert_ne!(app.status_text(), RESEND_PROMPT);
    }

    /// Typing in the address row suggests from the history; `Down` and
    /// `Up` step through the suggestions into the row, `Up` from the first
    /// giving back what was typed; with none, `Down` goes to the page.
    #[test]
    fn the_address_row_suggests_from_the_history() {
        let dir = td_fs::TempDir::new("td-web-suggest").unwrap();
        let table = Arc::new(cookie_sites());
        let mut app = app_with_profile(table, &dir);
        typed(&mut app, "example.org/next");
        typed(&mut app, "example.org/next");
        typed(&mut app, "example.org/");
        key(&mut app, "C-l");
        key(&mut app, "Backspace");
        for c in "exa".chars() {
            key(&mut app, &c.to_string());
        }
        assert_eq!(app.address.text(), "exa");
        assert_eq!(app.status_text(), "Down: https://example.org/next and more");
        key(&mut app, "Down");
        assert_eq!(app.address.text(), "https://example.org/next");
        assert_eq!(app.status_text(), "1 of 2: https://example.org/next");
        key(&mut app, "Down");
        assert_eq!(app.address.text(), "https://example.org/");
        assert_eq!(app.status_text(), "2 of 2: Home");
        key(&mut app, "Down");
        assert_eq!(app.address.text(), "https://example.org/", "the last stays");
        key(&mut app, "Up");
        key(&mut app, "Up");
        assert_eq!(app.address.text(), "exa");
        assert_eq!(app.focus, Focus::Address);
        key(&mut app, "Down");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(
            app.current.doc.url.as_ref().unwrap().text(),
            "https://example.org/next"
        );
        key(&mut app, "C-l");
        key(&mut app, "Down");
        assert_eq!(app.focus, Focus::Page, "no suggestions: the page");
    }

    /// Suggestions go when the address row loses the focus, however it
    /// loses it, and a private window shows none.
    #[test]
    fn suggestions_go_with_the_focus_and_a_private_window_shows_none() {
        let dir = td_fs::TempDir::new("td-web-suggest").unwrap();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        typed(&mut app, "example.org/next");
        let type_exa = |app: &mut App| {
            key(app, "C-l");
            key(app, "Backspace");
            for c in "exa".chars() {
                key(app, &c.to_string());
            }
        };
        type_exa(&mut app);
        assert!(app.suggestions.is_some());
        key(&mut app, "C-f");
        assert_eq!(app.focus, Focus::Find);
        assert!(app.suggestions.is_none(), "the find row took the focus");
        key(&mut app, "Escape");
        type_exa(&mut app);
        assert!(app.suggestions.is_some());
        key(&mut app, "C-S-p");
        assert!(app.private);
        assert!(app.suggestions.is_none(), "the toggle lets them go");
        type_exa(&mut app);
        assert!(app.suggestions.is_none(), "private");
        assert!(
            !app.status_text().starts_with("Down:"),
            "{}",
            app.status_text()
        );
        key(&mut app, "Down");
        assert_eq!(app.focus, Focus::Page, "nothing to step through");
    }

    /// A navigation out as the window turns private, or back, is stopped
    /// and never shown or recorded, and the page shown goes, so no step
    /// crosses between the two.
    #[test]
    fn nothing_crosses_the_private_toggle() {
        let dir = td_fs::TempDir::new("td-web-private").unwrap();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        typed(&mut app, "example.org/");
        type_address(&mut app, "example.org/next");
        key(&mut app, "C-S-p");
        settle(&mut app);
        assert!(app.current.doc.url.is_none(), "the blank page");
        assert!(app.back.is_empty());
        typed(&mut app, "other.example/");
        assert!(app.back.is_empty(), "the window's page is no step");
        type_address(&mut app, "example.org/next");
        key(&mut app, "C-S-p");
        settle(&mut app);
        assert!(!app.private);
        assert!(app.current.doc.url.is_none(), "the blank page");
        typed(&mut app, "example.org/");
        assert!(app.back.is_empty(), "the private page is no step");
        let rows = history_rows(&app);
        assert!(!rows.iter().any(|row| row.contains("/next")), "{rows:?}");
        assert!(
            !rows.iter().any(|row| row.contains("other.example")),
            "{rows:?}"
        );
    }

    /// The private toggle closes every other tab and lets the tabs closed
    /// go, so no tab, history step or closed tab of one mode is shown,
    /// stepped to or opened again in the other, and every tab of a mode
    /// sends that mode's cookies.
    #[test]
    fn no_tab_crosses_the_private_toggle() {
        let dir = td_fs::TempDir::new("td-web-private").unwrap();
        let kept_one = [("content-type", "text/plain"), ("set-cookie", "p=1")];
        let table = Arc::new(cookie_sites().reply("https://example.org/p", 200, &kept_one, b"p"));
        let mut app = app_with_profile(table.clone(), &dir);
        typed(&mut app, "example.org/");
        // A tab behind, a tab keeping its page, a tab with a history,
        // and a tab closed, the tab shown after it loading.
        key(&mut app, "Tab");
        key(&mut app, "C-Return");
        key(&mut app, "C-t");
        typed(&mut app, "example.org/next");
        typed(&mut app, "other.example/");
        key(&mut app, "C-t");
        typed(&mut app, "other.example/i");
        key(&mut app, "C-w");
        type_address(&mut app, "example.org/next");
        assert!(app.loading.is_some());
        assert_eq!(app.tabs.len(), 3);
        assert!(app.tabs.can_reopen());
        // The first tab's page is kept: it goes on the render thread.
        let (told, dropped) = mpsc::channel();
        let kept = app.tabs.parked_mut().find_map(|tab| tab.kept.as_mut());
        kept.unwrap().page.doc.recorder = Some(told);
        key(&mut app, "C-S-p");
        settle(&mut app);
        let thread = dropped_by(&mut app, &dropped);
        assert_ne!(thread, std::thread::current().id());
        assert!(app.private);
        assert_eq!(app.tabs.len(), 1, "every other tab closed");
        assert!(!app.tabs.can_reopen(), "no closed tab kept");
        assert!(app.back.is_empty() && app.current.doc.url.is_none());
        key(&mut app, "C-S-t");
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.status_text(), "no closed tab to open again");
        // Its tabs share its jar, and are named as its title has them.
        typed(&mut app, "example.org/p");
        typed(&mut app, "example.org/");
        key(&mut app, "C-t");
        assert_eq!(app.title, "td-web (private)");
        let names: Vec<&str> = app
            .tabs
            .iter()
            .flatten()
            .map(|t| t.label.as_str())
            .collect();
        assert_eq!(names, ["Home"]);
        typed(&mut app, "example.org/next");
        let sent = table.sent().last().unwrap().1.clone();
        assert_eq!(sent, "p=1; s=1; l=1", "the private jar");
        key(&mut app, "C-1");
        assert_eq!(app.title, "Home - td-web (private)");
        settle(&mut app);
        key(&mut app, "C-t");
        typed(&mut app, "other.example/");
        key(&mut app, "C-w");
        settle(&mut app);
        assert_eq!(app.tabs.len(), 2);
        key(&mut app, "C-S-p");
        settle(&mut app);
        assert!(!app.private);
        assert_eq!(app.tabs.len(), 1);
        assert!(!app.tabs.can_reopen());
        assert!(app.back.is_empty() && app.current.doc.url.is_none());
        key(&mut app, "C-t");
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "s=1; l=1", "the window's");
        let rows = history_rows(&app);
        assert!(!rows.iter().any(|row| row.contains("/p ")), "{rows:?}");
    }

    /// A tab opened behind is no visit until it is shown and fetched;
    /// shown again from its kept page, nothing fetched, it is none, and
    /// shown again and fetched again, one more; a private window's tabs
    /// record none.
    #[test]
    fn a_tab_records_its_page_when_it_fetches_it() {
        let dir = td_fs::TempDir::new("td-web-history").unwrap();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        typed(&mut app, "example.org/");
        key(&mut app, "Tab");
        key(&mut app, "C-Return");
        assert_eq!(history_rows(&app), ["https://example.org/ Home 1"]);
        key(&mut app, "C-Tab");
        settle(&mut app);
        let both = ["https://example.org/ Home 1", "https://example.org/next  1"];
        assert_eq!(history_rows(&app), both);
        key(&mut app, "C-Tab");
        settle(&mut app);
        assert_eq!(app.title, "Home - td-web");
        assert_eq!(history_rows(&app), both, "kept, nothing fetched");
        // With no page kept as a tab is left, it is fetched when shown
        // again: the second tab still shows the page it kept.
        app.keep_reserve = usize::MAX;
        key(&mut app, "C-Tab");
        settle(&mut app);
        assert_eq!(history_rows(&app), both);
        key(&mut app, "C-Tab");
        settle(&mut app);
        assert_eq!(app.title, "Home - td-web");
        let again = ["https://example.org/ Home 2", "https://example.org/next  1"];
        assert_eq!(history_rows(&app), again);
        key(&mut app, "C-S-p");
        typed(&mut app, "example.org/");
        key(&mut app, "Tab");
        key(&mut app, "C-Return");
        key(&mut app, "C-Tab");
        settle(&mut app);
        assert!(app.private);
        assert_eq!(
            app.current.doc.url.as_ref().unwrap().text(),
            "https://example.org/next"
        );
        assert_eq!(history_rows(&app), again, "private");
    }

    /// The address row's suggestions and the folder row are the page
    /// shown's: a change of tab lets them go.
    #[test]
    fn a_change_of_tab_lets_the_suggestions_and_the_folder_row_go() {
        let dir = td_fs::TempDir::new("td-web-tabs").unwrap();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        typed(&mut app, "example.org/");
        key(&mut app, "C-t");
        key(&mut app, "C-t");
        for c in "exa".chars() {
            key(&mut app, &c.to_string());
        }
        assert!(app.suggestions.is_some());
        // To a tab with no page, the address row keeping the focus.
        key(&mut app, "C-S-Tab");
        assert_eq!(app.focus, Focus::Address);
        assert!(app.suggestions.is_none());
        key(&mut app, "C-1");
        settle(&mut app);
        key(&mut app, "C-S-d");
        assert_eq!(app.focus, Focus::Folder);
        assert!(app.filing.is_some());
        key(&mut app, "C-Tab");
        assert!(app.filing.is_none());
        assert_ne!(app.focus, Focus::Folder);
        // A tab whose page cannot be fetched, every worker busy, takes
        // neither row with it.
        typed(&mut app, "example.org/next");
        key(&mut app, "C-1");
        settle(&mut app);
        app.workers.fetch_add(MAX_WORKERS, Ordering::SeqCst);
        for (row, focus) in [("C-S-d", Focus::Folder), ("C-S-e", Focus::Encoding)] {
            key(&mut app, row);
            assert_eq!(app.focus, focus);
            key(&mut app, "C-Tab");
            assert_eq!(app.focus, Focus::Page, "{row}");
            key(&mut app, "C-1");
        }
        app.workers.fetch_sub(MAX_WORKERS, Ordering::SeqCst);
    }

    /// A link on the history page opened in a tab behind goes, once that
    /// tab is shown, as the person's choice, as one followed there does.
    #[test]
    fn a_link_on_the_history_page_opens_behind_as_the_persons_choice() {
        let dir = td_fs::TempDir::new("td-web-history").unwrap();
        let table = Arc::new(cookie_sites());
        let mut app = app_with_profile(table.clone(), &dir);
        typed(&mut app, "example.org/");
        typed(&mut app, "example.org/next");
        key(&mut app, "C-h");
        settle(&mut app);
        key(&mut app, "Tab");
        key(&mut app, "C-Return");
        assert_eq!(app.tabs.len(), 2);
        key(&mut app, "C-Tab");
        settle(&mut app);
        let (url, cookie) = table.sent().last().unwrap().clone();
        assert!(url.starts_with("https://example.org/"), "{url}");
        assert_eq!(cookie, "s=1; l=1", "as one typed");
        // Its tab, shown again, shows the list it kept.
        key(&mut app, "C-Tab");
        assert!(app.current.doc.own_list);
        assert_eq!(app.title, "History - td-web");
        // The list is no step: with no page kept, its tab is blank.
        app.keep_reserve = usize::MAX;
        key(&mut app, "C-Tab");
        settle(&mut app);
        key(&mut app, "C-Tab");
        assert!(app.current.doc.url.is_none() && !app.current.doc.own_list);
        assert_eq!(app.back.len(), 2);
    }

    /// Forgetting the history lets a list of td-web's own a parked tab
    /// kept go, so what was forgotten is not shown again.
    #[test]
    fn forgetting_the_history_lets_a_kept_list_go() {
        let dir = td_fs::TempDir::new("td-web-history").unwrap();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        typed(&mut app, "example.org/");
        key(&mut app, "C-h");
        settle(&mut app);
        key(&mut app, "C-t");
        let lists = |app: &mut App| {
            app.tabs
                .parked_mut()
                .filter(|tab| tab.kept.as_ref().is_some_and(|kept| kept.page.doc.own_list))
                .count()
        };
        assert_eq!(lists(&mut app), 1);
        key(&mut app, "C-S-Backspace");
        assert_eq!(app.status_text(), "forgot 1 page of the history");
        assert_eq!(lists(&mut app), 0);
        key(&mut app, "C-1");
        assert!(!app.current.doc.own_list && app.current.doc.url.is_none());
        idle(&app);
    }

    /// A page's source is no visit: shown from the page held, or fetched
    /// again by `Ctrl+R`, it records nothing in the history.
    #[test]
    fn a_source_is_no_visit() {
        let dir = td_fs::TempDir::new("td-web-history").unwrap();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        typed(&mut app, "example.org/");
        let kept = history_rows(&app);
        assert_eq!(kept, ["https://example.org/ Home 1"]);
        key(&mut app, "C-u");
        settle(&mut app);
        assert!(app.current.doc.source);
        assert_eq!(history_rows(&app), kept);
        key(&mut app, "C-r");
        settle(&mut app);
        assert!(app.current.doc.source);
        assert_eq!(history_rows(&app), kept);
    }

    /// `Ctrl+Shift+Delete` in a private window forgets both jars.
    #[test]
    fn a_private_window_forgets_both_jars() {
        let dir = td_fs::TempDir::new("td-web-private").unwrap();
        let kept_one = [("content-type", "text/plain"), ("set-cookie", "p=1")];
        let table = Arc::new(cookie_sites().reply("https://example.org/p", 200, &kept_one, b"p"));
        let mut app = app_with_profile(table.clone(), &dir);
        typed(&mut app, "example.org/");
        key(&mut app, "C-S-p");
        typed(&mut app, "example.org/p");
        key(&mut app, "C-S-Delete");
        assert_eq!(app.status_text(), "forgot 3 cookies");
        key(&mut app, "C-S-p");
        typed(&mut app, "example.org/next");
        assert_eq!(
            table.sent().last().unwrap().1,
            "",
            "the window's own forgotten"
        );
    }

    /// A private window keeps no history and its own jar, which neither
    /// sends the window's cookies nor keeps into them; leaving it forgets
    /// its cookies, and either way the back and forward steps go.
    #[test]
    fn a_private_window_keeps_nothing_and_its_own_jar() {
        let dir = td_fs::TempDir::new("td-web-private").unwrap();
        let kept_one = [
            ("content-type", "text/plain"),
            ("set-cookie", "p=1; Max-Age=60"),
        ];
        let table = Arc::new(cookie_sites().reply("https://example.org/p", 200, &kept_one, b"p"));
        let mut app = app_with_profile(table.clone(), &dir);
        typed(&mut app, "example.org/");
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "s=1; l=1");
        let kept = history_rows(&app);
        let bytes = app.profile.as_ref().unwrap().bytes();
        key(&mut app, "C-S-p");
        assert!(app.private);
        assert!(app.back.is_empty() && app.forward.is_empty());
        assert_eq!(app.title, "td-web (private)");
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "", "not the window's");
        typed(&mut app, "example.org/p");
        typed(&mut app, "example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "p=1", "its own");
        assert_eq!(app.back.len(), 2);
        assert!(app.title.ends_with(" - td-web (private)"), "{}", app.title);
        assert_eq!(
            app.profile.as_ref().unwrap().bytes(),
            bytes,
            "nothing written"
        );
        assert_eq!(history_rows(&app), kept, "no visit recorded");
        key(&mut app, "C-S-p");
        assert!(!app.private);
        assert!(app.back.is_empty());
        assert_eq!(app.title, "td-web");
        typed(&mut app, "example.org/next");
        assert_eq!(
            table.sent().last().unwrap().1,
            "s=1; l=1",
            "the window's again"
        );
        // A window started private stays so.
        let mut started = app_over(Arc::new(cookie_sites()));
        started.private = true;
        started.keep_profile(Err(Unkept::Private));
        key(&mut started, "C-S-p");
        assert!(started.private);
        assert_eq!(started.status_text(), "this window was started private");
    }

    /// Answers from a table, stopping the save `state` once asked.
    struct StoppingSave {
        table: Table,
        state: Arc<SaveState>,
    }

    impl Fetcher for StoppingSave {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            let phase = &self.state.phase;
            let _ = phase.compare_exchange(FETCHING, STOPPED, Ordering::SeqCst, Ordering::SeqCst);
            self.table.get(url, ask, cookie)
        }
    }

    /// A save stopped while its fetch was out keeps none of its answer's
    /// cookies, writes nothing and says nothing.
    #[test]
    fn a_stopped_save_keeps_no_cookie() {
        let temp = home();
        let dir = File::open(temp.join("Downloads")).unwrap();
        let state = Arc::new(SaveState {
            total: AtomicUsize::new(0),
            written: AtomicUsize::new(usize::MAX),
            phase: AtomicU8::new(FETCHING),
            admission: td_alloc::Alloc::new(usize::MAX),
            columns: 78,
        });
        let stopping = StoppingSave {
            table: cookie_sites(),
            state: Arc::clone(&state),
        };
        let jar = jar();
        let late = Url::parse("https://example.org/late").unwrap();
        assert_eq!(
            saved(
                &stopping,
                &jar,
                &dir,
                late,
                saving::Payload::Get(Context::SameSite.into(), Screen::NONE),
                &state
            ),
            None
        );
        let next = Url::parse("https://example.org/next").unwrap();
        let mut header = jar.header_buffer().unwrap();
        jar.header(&next, Context::SameSite, &mut header);
        assert_eq!(header.as_str(), "", "late=1 not kept");
        assert!(!temp.join("Downloads/late").exists());
        temp.cleanup().unwrap();
    }

    /// Answers from a table, raising `stop` once asked.
    struct StoppingNavigation {
        table: Table,
        stop: Arc<AtomicBool>,
    }

    impl Fetcher for StoppingNavigation {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            self.stop.store(true, Ordering::SeqCst);
            self.table.get(url, ask, cookie)
        }
    }

    /// A navigation stopped while its fetch was out makes nothing, an
    /// error page no more than its page.
    #[test]
    fn a_navigation_stopped_while_out_makes_no_page() {
        let stopped = Arc::new(AtomicBool::new(false));
        let fetcher = Arc::new(StoppingNavigation {
            table: cookie_sites(),
            stop: Arc::clone(&stopped),
        });
        let app = app_over(fetcher.clone());
        let mut sheets = Sheets {
            refresh: false,
            cache: None,
            behind: None,
            script: None,
            fetcher,
            cookies: app.cookies.try_clone().unwrap(),
            blocking: app.blocking.try_clone().unwrap(),
            tally: Tally::new(&app.window_budget).unwrap(),
            request: Context::SameSite.into(),
            slots: app.slots.try_clone().unwrap(),
            wait: app.style_wait,
            encoding: None,
            post: None,
            source: false,
            held: None,
        };
        let (send, _answer) = mpsc::channel();
        let (room, _asked) = mpsc::channel();
        let (_given, released) = mpsc::channel();
        let (styles, _styling) = mpsc::channel();
        let told = Told {
            send,
            room,
            released,
            styles,
        };
        let renderer = app.renderer.try_clone().unwrap();
        let used = renderer.budget().used();
        let late = Url::parse("https://example.org/late").unwrap();
        let arrived = arrive(
            &mut sheets,
            &renderer,
            late,
            None,
            |_| app.want(),
            &stopped,
            &told,
        );
        assert!(arrived.is_none(), "an error page was made");
        assert_eq!(renderer.budget().used(), used);
    }

    /// A navigation stopped before its answer came keeps none of its
    /// cookies.
    #[test]
    fn a_stopped_navigation_keeps_no_cookie() {
        let late = "https://example.org/late";
        let (gate, release) = gate(cookie_sites(), &[late]);
        let mut app = app_over(gate.clone());
        type_address(&mut app, "example.org/late");
        // Out, its answer held, when it is stopped.
        wait(&mut app, |_| {
            gate.started.lock().unwrap().iter().any(|url| url == late)
        });
        key(&mut app, "Escape");
        assert!(app.loading.is_none());
        release.send(()).unwrap();
        idle(&app);
        assert_eq!(gate.table.urls(), [late], "the answer was had");
        typed(&mut app, "example.org/next");
        assert_eq!(gate.table.sent().last().unwrap().1, "");
    }

    #[test]
    fn ctrl_s_saves_a_page_shown_as_its_server_sends_it_again() {
        let temp = home();
        let table = Arc::new(downloads_site());
        let mut app = app_over(table.clone());
        app.home = Some(temp.to_path_buf());
        typed(&mut app, "example.org/notes.txt");
        key(&mut app, "C-s");
        assert_eq!(
            save_done(&mut app),
            "saved 10 bytes of example.org/notes.txt in Downloads as notes.txt"
        );
        let saved = temp.join("Downloads/notes.txt");
        assert_eq!(std::fs::read(saved).unwrap(), b"some notes");
        assert_eq!(table.reach().len(), 2);
        idle(&app);
        temp.cleanup().unwrap();
    }

    #[test]
    fn nothing_is_saved_without_a_document_success_or_a_grant() {
        let temp = home();
        let table = Arc::new(downloads_site());
        let mut app = app_over(table.clone());
        app.home = Some(temp.to_path_buf());
        key(&mut app, "C-s");
        assert!(app.saving.is_none());
        assert!(
            app.status_text().starts_with("nothing to save"),
            "{}",
            app.status_text()
        );
        typed(&mut app, "example.org/gone");
        key(&mut app, "C-s");
        assert_eq!(app.status_text(), "not saved: the server answered 404");
        // In td-jail's home, Downloads is the human's only as a mounted
        // grant view, which this host has none of: nothing is fetched or
        // written, the body is kept, and the status row says how to grant.
        typed(&mut app, "example.org/report");
        app.home = Some(PathBuf::from(save::JAIL_HOME));
        if !Path::new("/home/td/Downloads").exists() {
            key(&mut app, "C-s");
            assert!(app.saving.is_none());
            let said = app.status_text();
            assert!(said.contains(save::GRANT), "{said}");
        }
        app.home = None;
        key(&mut app, "C-s");
        assert_eq!(
            app.status_text(),
            "not saved: HOME is not set to an absolute path"
        );
        app.home = Some(temp.to_path_buf());
        key(&mut app, "C-s");
        save_done(&mut app);
        assert_eq!(table.reach().len(), 2, "the two navigations alone");
        let names: Vec<_> = std::fs::read_dir(temp.join("Downloads"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["Q3 report.pdf"]);
        idle(&app);
        temp.cleanup().unwrap();
    }

    #[test]
    fn save_result_replaces_intervening_copy_feedback() {
        let temp = home();
        let (release, held) = mpsc::channel();
        let mut app = app_over(Arc::new(Held {
            table: downloads_site(),
            release: Mutex::new(held),
        }));
        app.home = Some(temp.to_path_buf());
        type_address(&mut app, "example.org/notes.txt");
        release.send(()).unwrap();
        settle(&mut app);
        key(&mut app, "C-s");
        key(&mut app, "C-c");
        assert_eq!(app.status_text(), "copied");
        release.send(()).unwrap();
        assert_eq!(
            save_done(&mut app),
            "saved 10 bytes of example.org/notes.txt in Downloads as notes.txt"
        );
        idle(&app);
        temp.cleanup().unwrap();
    }

    #[test]
    fn find_paints_copy_and_cut_refusals() {
        fn status_pixels(app: &mut App) -> Vec<u8> {
            let font = td_ui::font::pinned().unwrap();
            let surface = app.surface;
            let mut pixels = vec![0u8; surface.width * surface.height * 4];
            let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4).unwrap();
            app.paint(&mut raster, surface).unwrap();
            let status = app.status().rect();
            let first = status.y as usize * surface.width * 4;
            let end = (status.y as usize + status.height as usize) * surface.width * 4;
            pixels[first..end].to_vec()
        }
        for chord in ["C-c", "C-x"] {
            let mut app = app(site());
            key(&mut app, "C-f");
            let query = "abcdefghij".repeat(10);
            app.query.set_text(&query).unwrap();
            app.query.act(Action::SelectAll).unwrap();
            with_window_admission(&mut app, 0, |app| key(app, chord));
            assert_eq!(app.status_text(), "not copied: memory limit");
            assert_eq!(app.query.selected_text().unwrap(), Some(query.as_str()));
            let actual = status_pixels(&mut app);
            app.focus = Focus::Page;
            let expected = status_pixels(&mut app);
            assert!(
                actual == expected,
                "Find must paint the refusal for {chord}"
            );
            app.focus = Focus::Find;
            key(&mut app, "Left");
            assert!(app.message.is_none());
            assert!(
                status_pixels(&mut app) != expected,
                "next input restores Find"
            );
        }
    }

    #[test]
    fn one_save_at_a_time_and_the_status_row_says_so() {
        let temp = home();
        let (release, held) = mpsc::channel();
        let mut app = app_over(Arc::new(Held {
            table: downloads_site(),
            release: Mutex::new(held),
        }));
        app.home = Some(temp.to_path_buf());
        type_address(&mut app, "example.org/notes.txt");
        release.send(()).unwrap();
        settle(&mut app);
        key(&mut app, "C-s");
        app.poll(0);
        assert_eq!(app.status_text(), "saving in Downloads");
        assert_eq!(app.wait_ms(0), LOADING_WAIT_MS);
        key(&mut app, "C-s");
        assert_eq!(app.status_text(), "a save is under way");
        release.send(()).unwrap();
        assert_eq!(
            save_done(&mut app),
            "saved 10 bytes of example.org/notes.txt in Downloads as notes.txt"
        );
        idle(&app);
        temp.cleanup().unwrap();
    }

    /// The files a home's Downloads holds.
    fn downloaded(temp: &td_fs::TempDir) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(temp.join("Downloads"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    /// `Escape` stops a save still fetching at once, so a stalled server
    /// holds no later save back, and the stopped one writes nothing; its
    /// worker's slot is free once its fetch returns.
    #[test]
    fn escape_stops_a_save_still_fetching() {
        let temp = home();
        let notes = "https://example.org/notes.txt";
        let (gate, release) = gate(downloads_site(), &[notes]);
        let mut app = app_over(gate.clone());
        app.home = Some(temp.to_path_buf());
        type_address(&mut app, "example.org/notes.txt");
        release.send(()).unwrap();
        settle(&mut app);
        // The navigation's worker gone too, before workers are counted.
        idle(&app);
        key(&mut app, "C-s");
        assert!(app.saving.is_some());
        // Its fetch out, as a stalled server holds it: a save stopped
        // before it asks asks nothing, and its worker ends at once.
        wait(&mut app, |_| out(&gate) == 2);
        key(&mut app, "Escape");
        assert!(app.saving.is_none());
        assert_eq!(app.status_text(), "save stopped: no file saved");
        // Another save starts at once, beside the stopped one's fetch.
        key(&mut app, "C-s");
        assert!(app.saving.is_some());
        assert_eq!(app.workers.load(Ordering::SeqCst), 2);
        release.send(()).unwrap();
        release.send(()).unwrap();
        assert_eq!(
            save_done(&mut app),
            "saved 10 bytes of example.org/notes.txt in Downloads as notes.txt"
        );
        idle(&app);
        assert_eq!(
            downloaded(&temp),
            ["notes.txt"],
            "the stopped one wrote nothing"
        );
        temp.cleanup().unwrap();
    }

    /// Closing the window drops a save still fetching and waits for one
    /// writing its file; a kept body writes from the start.
    #[test]
    fn closing_waits_for_a_write_not_for_a_fetch() {
        let temp = home();
        let pages = [
            "https://example.org/notes.txt",
            "https://example.org/report",
        ];
        let (gate, release) = gate(downloads_site(), &pages);
        let mut app = app_over(gate.clone());
        app.home = Some(temp.to_path_buf());
        type_address(&mut app, "example.org/notes.txt");
        release.send(()).unwrap();
        settle(&mut app);
        key(&mut app, "C-s");
        // Dropped while its request is out.
        wait(&mut app, |_| out(&gate) == 2);
        app.finish_saving();
        assert!(app.saving.is_none());
        release.send(()).unwrap();
        idle(&app);
        assert!(downloaded(&temp).is_empty(), "dropped while it fetched");
        type_address(&mut app, "example.org/report");
        release.send(()).unwrap();
        settle(&mut app);
        key(&mut app, "C-s");
        app.finish_saving();
        assert_eq!(downloaded(&temp), ["Q3 report.pdf"], "written whole");
        assert_eq!(
            std::fs::read(temp.join("Downloads/Q3 report.pdf")).unwrap(),
            b"%PDF-1.7 body"
        );
        idle(&app);
        temp.cleanup().unwrap();
    }

    /// A completed write cannot be cancelled even before we receive
    /// the worker's answer.
    #[test]
    fn escape_after_publication_keeps_the_file() {
        let temp = home();
        let mut app = app(downloads_site());
        app.home = Some(temp.to_path_buf());
        typed(&mut app, "example.org/report");
        key(&mut app, "C-s");
        let end = std::time::Instant::now() + WAIT;
        while !app.saving.as_ref().unwrap().thread.is_finished() {
            assert!(std::time::Instant::now() < end);
            std::thread::yield_now();
        }
        key(&mut app, "Escape");
        assert_eq!(downloaded(&temp), ["Q3 report.pdf"]);
        idle(&app);
        temp.cleanup().unwrap();
    }

    /// A save that has answered but not yet been shown is shown by
    /// `Escape`, a failure as itself, not as stopped; the selection is
    /// cleared as ever.
    #[test]
    fn escape_shows_a_failed_save_rather_than_calling_it_stopped() {
        let temp = home();
        let (release, held) = mpsc::channel();
        let mut app = app_over(Arc::new(Held {
            table: downloads_site(),
            release: Mutex::new(held),
        }));
        app.home = Some(temp.to_path_buf());
        type_address(&mut app, "example.org/notes.txt");
        release.send(()).unwrap();
        settle(&mut app);
        key(&mut app, "C-a");
        key(&mut app, "C-s");
        // Downloads goes while the save fetches, so it fails to create.
        std::fs::remove_dir(temp.join("Downloads")).unwrap();
        release.send(()).unwrap();
        idle(&app);
        assert!(app.saving.is_some(), "answered, not yet shown");
        key(&mut app, "Escape");
        assert!(app.saving.is_none());
        let said = app.status_text();
        assert!(said.starts_with("not saved: "), "{said}");
        assert!(!said.contains("stopped"), "{said}");
        assert!(app.current.view.selection.is_none());
        temp.cleanup().unwrap();
    }

    #[test]
    fn a_page_that_could_not_be_fetched_is_not_saved() {
        let temp = home();
        let mut app = app(site());
        app.home = Some(temp.to_path_buf());
        typed(&mut app, "example.org/missing");
        key(&mut app, "C-s");
        assert!(app.saving.is_none());
        assert_eq!(
            app.status_text(),
            "not saved: the page could not be fetched"
        );
        temp.cleanup().unwrap();
    }

    #[test]
    fn a_failed_fetch_is_a_page_that_says_why() {
        let mut app = app(site());
        typed(&mut app, "example.org/missing");
        let text = page_text(&app);
        assert!(
            text.contains("no route to https://example.org/missing"),
            "{text}"
        );
        assert_eq!(app.address.text(), "https://example.org/missing");
        assert!(text.contains("Ctrl+L") && text.contains("F5") && text.contains("Alt+Left"));
        assert_eq!(app.back.len(), 0, "the start page is not kept");
    }

    #[test]
    fn a_redirect_elsewhere_is_fetched_public() {
        let table = Arc::new(
            site()
                .redirect("https://example.org/out", "https://other.example/")
                .page("https://other.example/", "text/plain", "there"),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/out");
        assert_eq!(app.address.text(), "https://other.example/");
        assert_eq!(
            table.reach(),
            [
                ("https://example.org/out".to_string(), false),
                ("https://other.example/".to_string(), true)
            ]
        );
        assert_eq!(page_text(&app), "there");
    }

    #[test]
    fn find_marks_matches_through_a_resize_and_copy_takes_the_focused_link() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        key(&mut app, "/");
        for c in ["t", "o"] {
            key(&mut app, c);
        }
        assert_eq!(app.current.view.hits().len(), 1);
        key(&mut app, "Escape");
        key(&mut app, "Tab");
        resize(&mut app, 400);
        assert_eq!(laid(&app).want, app.want());
        assert_eq!(app.current.view.hits().len(), 1, "kept");
        assert_eq!(app.current.view.focus, Some(0), "kept");
        let mut board = Board::default();
        app.input(
            Input::Key {
                chord: "C-c",
                repeat: false,
            },
            &mut board,
        );
        assert_eq!(board.copies, ["https://example.org/a"]);
        // A paste into find finds.
        key(&mut app, "/");
        app.input(Input::Paste("mail\nignored"), &mut board);
        assert_eq!(app.query.text(), "mail");
        assert_eq!(app.current.view.hits().len(), 1);
    }

    #[test]
    fn a_click_on_a_link_follows_it_and_the_inset_is_no_link() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        let link = point(&app, 0, 0);
        let page = app.page_rect();
        app.motion(Some((page.x + app.pane().inset - 1, link.1)));
        assert_eq!(app.hover, None, "the inset");
        app.motion(Some(link));
        assert_eq!(app.hover, Some(0));
        assert_eq!(app.status_text(), "https://example.org/a");
        app.mouse(PointerPhase::Press, link, false);
        assert!(app.loading.is_none(), "followed at the release");
        app.mouse(PointerPhase::Release, link, false);
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web");
        assert_eq!(app.hover, None, "nothing under the pointer on the new page");
    }

    /// A navigated picture refused only because the page shown holds too
    /// much lets that page go, the pane showing paper, and is tried once
    /// more; Back still returns to the page. With nothing shown to let go
    /// it is refused at once (DESIGN.md §10, "Memory").
    #[test]
    fn a_picture_the_page_shown_crowds_out_lets_it_go_and_is_tried_once_more() {
        let words: String = (0..400).map(|i| format!("<p>words {i} more</p>")).collect();
        let table = || {
            site()
                .page("https://example.org/p", "text/html", &words)
                .reply(
                    "https://example.org/g.gif",
                    200,
                    &[("content-type", "image/gif")],
                    crate::picture::tests::GIF,
                )
        };
        let under = |limit: usize| {
            let root = Budget::new(limit).unwrap();
            let mut app = app(table());
            app.renderer = Renderer::with_budget(&root, None).unwrap();
            (app, root)
        };
        // The root's use alone and with the page shown, on a large root.
        let (mut probe, root) = under(memory::PAGES);
        let alone = root.used();
        typed(&mut probe, "example.org/p");
        let page = root.used() - alone;
        assert!(page > 64 << 10, "the page holds {page} bytes");
        drop(probe);

        // Room for the picture's work only once the page is let go.
        let (mut app, _root) = under(alone + memory::PICTURE_WORK + page / 2);
        typed(&mut app, "example.org/p");
        assert!(app.current.doc.page().is_some());
        typed(&mut app, "example.org/g.gif");
        assert!(
            matches!(app.current.doc.body, Body::Picture(_)),
            "shown after the page was let go"
        );
        key(&mut app, "M-Left");
        settle(&mut app);
        assert!(app.current.doc.page().is_some(), "Back returns to the page");

        // A parked tab's page kept goes too: in a new tab, where no page
        // is shown, letting it go makes the room.
        let (mut app, _root) = under(alone + memory::PICTURE_WORK + page / 2);
        app.keep_reserve = 0;
        typed(&mut app, "example.org/p");
        key(&mut app, "C-t");
        assert_eq!(kept(&mut app), [true]);
        typed(&mut app, "example.org/g.gif");
        assert!(
            matches!(app.current.doc.body, Body::Picture(_)),
            "shown once the kept page was let go"
        );
        assert_eq!(kept(&mut app), [false]);

        // Nothing shown to let go: refused at once.
        let (mut app, _root) = under(alone + memory::PICTURE_WORK / 2);
        typed(&mut app, "example.org/g.gif");
        assert!(matches!(app.current.doc.body, Body::Resources));
    }

    /// With the lane full behind a relayout that runs on, a let-go is
    /// held, eight of them, and posted at the window's next poll, so it
    /// is still dropped on the render thread.
    #[test]
    fn a_let_go_the_full_lane_refuses_is_posted_at_the_next_poll() {
        use crate::document::tests::{again_of, hold, WAITS};
        let mut app = app(site());
        typed(&mut app, "example.org");
        let held = hold();
        let page = app.current.doc.page().unwrap();
        let want = Want {
            width: WAITS,
            ..app.want()
        };
        let again = again_of(page, want);
        let (fonts, cancel, answer) = app.renderer.relayout_parts(&app.window_budget).unwrap();
        let posted = app.renderer.post(Lane::Again {
            again,
            fonts,
            page_fonts: None,
            cancel,
            answer,
        });
        assert!(posted.is_ok());
        // The render thread takes it and waits; the lane fills behind it.
        crate::document::tests::held_begun();
        let mut filled = 0;
        while app
            .renderer
            .post(Lane::Drop(Dropped::Document(Document::blank())))
            .is_ok()
        {
            filled += 1;
        }
        assert_eq!(filled, crate::worker::LANE);
        let (told, dropped) = mpsc::channel();
        for _ in 0..8 {
            let mut doc = Document::blank();
            doc.recorder = Some(told.clone());
            app.renderer.let_go(Dropped::Document(doc));
        }
        assert!(app.renderer.holding());
        drop(held);
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline {
            app.poll(0);
            if !app.renderer.holding() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        for _ in 0..8 {
            let thread = dropped.recv_timeout(WAIT).unwrap();
            assert_ne!(thread, std::thread::current().id());
        }
        assert!(!app.renderer.holding());
    }

    /// A relayout lets the old layout go first when the root has no room
    /// for both, and keeps it beside when it has.
    #[test]
    fn a_relayout_keeps_the_old_layout_only_where_both_fit() {
        let words: String = (0..400).map(|i| format!("<p>words {i} more</p>")).collect();
        let under = |limit: usize| {
            let root = Budget::new(limit).unwrap();
            let mut app = app(site().page("https://example.org/p", "text/html", &words));
            app.renderer = Renderer::with_budget(&root, None).unwrap();
            typed(&mut app, "example.org/p");
            (app, root)
        };
        let (mut app, root) = under(memory::PAGES);
        let used = root.used();
        app.input(Input::Resize(surface(500)), &mut Board::default());
        assert!(!app.current.relayout.as_ref().unwrap().let_go);
        assert!(app.current.laid().is_some(), "kept beside");
        relaid(&mut app);
        drop(app);
        // Room for the first layout's transient peak above what it keeps,
        // far short of the second layout's ~300 KiB.
        let (mut app, _root) = under(used + (128 << 10));
        app.input(Input::Resize(surface(500)), &mut Board::default());
        assert!(app.current.relayout.as_ref().unwrap().let_go);
        assert!(app.current.laid().is_none(), "let go first");
        relaid(&mut app);
        assert!(app.current.laid().is_some());
    }

    /// Stopped, or overtaken, on the paper a page left for a picture's
    /// room: a stop shows that page again, and a navigation keeps it for
    /// Back. Its reload stopped, by a second stop or after a reload, the
    /// page is still held, for a reload and for Back.
    #[test]
    fn the_page_let_go_for_room_is_kept_through_a_stop_and_an_overtaking() {
        let words: String = (0..400).map(|i| format!("<p>words {i} more</p>")).collect();
        let table = || {
            site()
                .page("https://example.org/p", "text/html", &words)
                .reply(
                    "https://example.org/g.gif",
                    200,
                    &[("content-type", "image/gif")],
                    crate::picture::tests::GIF,
                )
        };
        let under = |limit: usize| {
            let root = Budget::new(limit).unwrap();
            let mut app = app(table());
            app.renderer = Renderer::with_budget(&root, None).unwrap();
            (app, root)
        };
        // What the render thread holds once all it was asked is done and
        // what it was given to let go is gone.
        let quiet = |app: &mut App| {
            relaid(app);
            drained(&app.renderer);
        };
        let (mut probe, root) = under(memory::PAGES);
        let alone = root.used();
        typed(&mut probe, "example.org/p");
        // Measured with nothing else held beside it, else the limit
        // below could leave the picture room without asking.
        quiet(&mut probe);
        let page = root.used() - alone;
        drop(probe);
        let room = |app: &mut App| {
            // The fetches before have ended, so this one is not refused.
            idle(app);
            type_address(app, "example.org/g.gif");
            // `settle`'s first half alone: the room made and answered, the
            // picture made again behind it never taken here, which a poll
            // could take in the same call and so pass this state by.
            let deadline = std::time::Instant::now() + WAIT;
            while std::time::Instant::now() < deadline {
                let asked = app
                    .loading
                    .as_ref()
                    .is_some_and(|loading| loading.room.try_recv().is_ok());
                if asked {
                    app.make_room();
                }
                app.answer_room();
                let answered = app.loading.as_ref().is_some_and(|l| l.owed.is_none());
                if app.current.held.is_some() && answered {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            panic!("no room asked");
        };
        // A stop: the page let go is shown again.
        let (mut app, _root) = under(alone + memory::PICTURE_WORK + page / 2);
        typed(&mut app, "example.org");
        typed(&mut app, "example.org/p");
        room(&mut app);
        key(&mut app, "Escape");
        settle(&mut app);
        assert_eq!(
            app.current.doc.url.as_ref().unwrap().text(),
            "https://example.org/p"
        );
        assert_eq!(history(&app).0, ["https://example.org/"]);
        // Overtaken: the page let go is kept for Back.
        let (mut app, _root) = under(alone + memory::PICTURE_WORK + page / 2);
        typed(&mut app, "example.org");
        typed(&mut app, "example.org/p");
        room(&mut app);
        typed(&mut app, "example.org/a");
        assert_eq!(
            history(&app).0,
            ["https://example.org/", "https://example.org/p"]
        );
        let held = |app: &App| app.current.held.as_ref().map(|e| e.url.text());
        for first in ["Escape", "C-r"] {
            let (mut app, _root) = under(alone + memory::PICTURE_WORK + page / 2);
            typed(&mut app, "example.org");
            typed(&mut app, "example.org/p");
            room(&mut app);
            // The reload stopped before it arrives.
            key(&mut app, first);
            assert!(app.loading.as_ref().is_some_and(|l| l.restores));
            key(&mut app, "Escape");
            assert!(app.loading.is_none(), "{first}");
            assert_eq!(app.status_text(), "stopped");
            assert_eq!(held(&app).as_deref(), Some("https://example.org/p"));
            key(&mut app, "C-r");
            settle(&mut app);
            assert_eq!(
                app.current.doc.url.as_ref().unwrap().text(),
                "https://example.org/p"
            );
            assert_eq!(history(&app).0, ["https://example.org/"]);
        }
        // A reload refused before it starts holds the page still.
        let (mut app, _root) = under(alone + memory::PICTURE_WORK + page / 2);
        typed(&mut app, "example.org");
        typed(&mut app, "example.org/p");
        room(&mut app);
        app.workers.fetch_add(MAX_WORKERS, Ordering::SeqCst);
        key(&mut app, "Escape");
        app.workers.fetch_sub(MAX_WORKERS, Ordering::SeqCst);
        assert!(app.loading.is_none());
        assert_eq!(held(&app).as_deref(), Some("https://example.org/p"));
    }

    /// A picture's ask for room is answered only once what was let go
    /// for it has left the window: a let-go the full lane holds is
    /// posted first. A render thread lost and not started again answers
    /// it refused rather than leaving the fetch waiting.
    #[test]
    fn room_is_answered_once_the_page_let_go_has_left_the_window() {
        use crate::document::tests::{again_of, hold, WAITS};
        let asking = |app: &mut App| {
            let (released, given) = mpsc::channel();
            let (_ask, room) = mpsc::channel();
            app.loading = Some(Loading {
                activity: None,
                url: Url::parse("https://example.org/g.gif").unwrap(),
                fragment: None,
                motion: Motion::New,
                top: None,
                answer: None,
                stopped: Stopped(Arc::new(AtomicBool::new(false)), None),
                room,
                released,
                owed: None,
                restores: false,
                styles: mpsc::channel().1,
                styling: false,
                posted: None,
                encoding: None,
                request: Context::SameSite.into(),
                source: false,
                tally: Tally::new(&app.window_budget).unwrap(),
                named: true,
            });
            given
        };
        let mut app = app(site());
        typed(&mut app, "example.org");
        let held = hold();
        let want = Want {
            width: WAITS,
            ..app.want()
        };
        let again = again_of(app.current.doc.page().unwrap(), want);
        let (fonts, cancel, answer) = app.renderer.relayout_parts(&app.window_budget).unwrap();
        let posted = app.renderer.post(Lane::Again {
            again,
            fonts,
            page_fonts: None,
            cancel,
            answer,
        });
        assert!(posted.is_ok());
        crate::document::tests::held_begun();
        while app
            .renderer
            .post(Lane::Drop(Dropped::Document(Document::blank())))
            .is_ok()
        {}
        let given = asking(&mut app);
        app.loading.as_mut().unwrap().named = false;
        app.make_room();
        assert_eq!(app.address.text(), "https://example.org/g.gif");
        assert!(app.renderer.holding());
        assert!(given.try_recv().is_err(), "not while the page is held");
        app.poll(0);
        assert!(given.try_recv().is_err());
        drop(held);
        let deadline = std::time::Instant::now() + WAIT;
        let answered = std::iter::from_fn(|| {
            (std::time::Instant::now() < deadline).then(|| {
                app.poll(0);
                std::thread::sleep(std::time::Duration::from_millis(2));
                given.try_recv().ok()
            })
        })
        .flatten()
        .next();
        assert_eq!(answered, Some(true));
        assert!(!app.renderer.holding());

        // Lost, with no room to start it again.
        let root = Budget::new(memory::PAGES).unwrap();
        let mut app = self::app(site());
        app.renderer = Renderer::with_budget(&root, None).unwrap();
        typed(&mut app, "example.org");
        app.renderer.stop_thread();
        let _full = root.charge(root.limit() - root.used()).unwrap();
        let given = asking(&mut app);
        app.make_room();
        assert!(app.renderer.holding());
        assert!(app.renderer.lost());
        assert_eq!(given.try_recv(), Ok(false));
    }

    /// The pointer over an image in no link names where a click opens it.
    #[test]
    fn an_unlinked_image_under_the_pointer_names_its_src() {
        let page = "<p><img src=/pic alt=picture>";
        let mut app = app(site().page("https://example.org/i", "text/html", page));
        typed(&mut app, "example.org/i");
        app.motion(Some(point(&app, 0, 1)));
        assert_eq!(app.status_text(), "https://example.org/pic");
    }

    /// An inline-block's placeholder is no image a click opens.
    #[test]
    fn an_inline_blocks_placeholder_is_no_image() {
        let page = "<p>ab <span style='display:inline-block;padding:8px'>cd</span>";
        let mut app = app(site().page("https://example.org/i", "text/html", page));
        typed(&mut app, "example.org/i");
        let laid = laid(&app);
        let line = &laid.lines()[0];
        let item = text::items(laid, line).find(|i| matches!(i.piece, text::Piece::Replaced(_)));
        assert!(item.is_some());
        let pane = app.pane();
        assert_eq!(
            unlinked_image(laid, item, &app.current.view, &pane, (0, 0)),
            None
        );
    }

    /// An image of `pointer-events: none`, or under a pseudo-element's
    /// box over its line, is no image a click opens.
    #[test]
    fn an_inert_or_covered_image_is_no_image() {
        for (page, shown) in [
            ("<p>see <img src=/pic alt=picture>", true),
            (
                "<p>see <img src=/pic alt=picture style=pointer-events:none>",
                false,
            ),
            (
                "<style>div::after{content:'';position:absolute;inset:0;z-index:1}</style>\
                 <div style=position:relative><p>see <img src=/pic alt=picture></div>",
                false,
            ),
        ] {
            let mut app = app(site().page("https://example.org/i", "text/html", page));
            typed(&mut app, "example.org/i");
            app.motion(Some(point(&app, 0, 5)));
            let named = app.status_text() == "https://example.org/pic";
            assert_eq!(named, shown, "{page}");
        }
    }

    /// The page let go at a navigation is dropped on the render thread,
    /// as is a relayout's answer it had not taken (DESIGN.md §10,
    /// "Pipeline and threads").
    #[test]
    fn the_page_let_go_is_dropped_on_the_render_thread() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        let (told, dropped) = mpsc::channel();
        app.current.doc.recorder = Some(told);
        // A relayout asked and answered, not yet taken.
        resize(&mut app, 600);
        app.input(Input::Resize(surface(500)), &mut Board::default());
        idle(&app);
        typed(&mut app, "example.org/a");
        idle(&app);
        let thread = dropped_by(&mut app, &dropped);
        assert_ne!(thread, std::thread::current().id());
        // A navigation stopped with its answer in hand: the answer is let
        // go there too.
        let mut app2 = self::app(site());
        type_address(&mut app2, "example.org/a");
        let loading = app2.loading.as_ref().unwrap();
        let answer = loading.answer.as_ref().unwrap();
        let arrived = answer.recv_timeout(WAIT);
        let Ok(Some((mut doc, fragment))) = arrived else {
            panic!("no answer");
        };
        let (told, dropped) = mpsc::channel();
        doc.recorder = Some(told);
        // Put back, as if not yet taken, then stopped.
        let (send, receive) = mpsc::channel();
        send.send(Some((doc, fragment))).unwrap();
        app2.loading.as_mut().unwrap().answer = Some(receive);
        key(&mut app2, "Escape");
        assert!(app2.loading.is_none());
        idle(&app2);
        assert_ne!(dropped_by(&mut app2, &dropped), std::thread::current().id());
    }

    /// A relayout's new page replaces the page shown, which, with the
    /// layout it held, is dropped on the render thread, not the window's.
    #[test]
    fn a_replaced_page_and_its_layout_are_dropped_on_the_render_thread() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        let (told, dropped) = mpsc::channel();
        app.current.doc.page_mut().unwrap().witness = td_page::inline::Witnessed::new(
            "page",
            Box::leak(Box::new(move |_| {
                let _ = told.send(std::thread::current().id());
            })),
        );
        resize(&mut app, 500);
        idle(&app);
        let thread = dropped_by(&mut app, &dropped);
        assert_ne!(thread, std::thread::current().id());
    }

    /// A history entry made while a relayout that let the old layout go
    /// runs keeps the top the relayout was asked with.
    #[test]
    fn an_entry_made_during_a_let_go_relayout_keeps_its_top() {
        let mut app = app(site().page("https://example.org/n", "text/html", &numbered(400)));
        typed(&mut app, "example.org/n");
        for _ in 0..3 {
            key(&mut app, "PageDown");
        }
        let anchor = top(&app);
        let laid = app.current.doc.page_mut().unwrap().laid.take();
        let (_, cancel, answer) = app.renderer.relayout_parts(&app.window_budget).unwrap();
        app.current.relayout = Some(Relayout {
            answer,
            cancel,
            top: Some(anchor),
            focused: None,
            want: app.want(),
            let_go: true,
            states: None,
        });
        let entry = app.entry().unwrap();
        assert_eq!(entry.top.map(|top| top.place), Some(anchor.place));
        assert!(!app.show_fragment());
        assert!(app.current.reveal_target);
        app.current.relayout = None;
        app.current.again = true;
        app.current.reveal_target = false;
        assert!(!app.show_fragment());
        assert!(app.current.reveal_target);
        drop(laid);
    }

    /// Scrolling while a relayout runs is kept: the top is the one shown
    /// when the relayout comes, not when it was asked.
    #[test]
    fn scrolling_while_a_relayout_runs_is_kept() {
        let mut app = app(site().page("https://example.org/n", "text/html", &numbered(400)));
        typed(&mut app, "example.org/n");
        for _ in 0..3 {
            key(&mut app, "PageDown");
        }
        app.input(Input::Resize(surface(700)), &mut Board::default());
        for _ in 0..5 {
            key(&mut app, "PageDown");
        }
        let before = top(&app);
        relaid(&mut app);
        assert_eq!(top(&app).place, before.place);
    }

    /// A step down lays another tree: places of the old one are let go,
    /// the selection, matches and focus with them.
    #[test]
    fn a_step_down_lets_the_old_trees_places_go() {
        let mut app = app(site().page(
            "https://example.org/s",
            "text/html",
            "<p>alpha <a href=/a>needle</a> beta",
        ));
        typed(&mut app, "example.org/s");
        key(&mut app, "C-a");
        key(&mut app, "Tab");
        key(&mut app, "C-a");
        assert!(app.current.view.selection.is_some());
        // Another tree's page, answered as a relayout.
        let going = Arc::new(AtomicBool::new(false));
        let other = app
            .renderer
            .document(
                Url::parse("https://example.org/s").unwrap(),
                200,
                Some("text/html"),
                b"<p>alpha needle beta".to_vec(),
                app.want(),
                &going,
            )
            .unwrap();
        let Body::Page(page) = std::mem::replace(&mut { other }.body, Body::Blank) else {
            panic!("a page");
        };
        let (_, cancel, answer) = app.renderer.relayout_parts(&app.window_budget).unwrap();
        *answer.lock().unwrap() = Some(Ok(page));
        app.current.relayout = Some(Relayout {
            answer,
            cancel,
            top: app.anchor(),
            focused: None,
            want: app.want(),
            let_go: false,
            states: None,
        });
        app.poll(0);
        assert!(app.current.relayout.is_none());
        assert_eq!(app.current.view.selection, None);
        assert_eq!(app.current.view.focus, None);
        assert!(app.current.view.hits.is_none());
    }

    /// A text page ending in a newline, its last line empty, copies its
    /// text, not the page's address.
    #[test]
    fn a_text_page_ending_in_a_newline_copies_its_text() {
        let mut app = app(site().page("https://example.org/ip", "text/plain", "203.0.113.7\n"));
        typed(&mut app, "example.org/ip");
        key(&mut app, "C-a");
        assert_eq!(copied(&mut app), ["203.0.113.7"]);
    }

    /// A link whose href does not resolve is shown and copied as written.
    #[test]
    fn a_link_that_does_not_resolve_is_shown_as_written() {
        let mut app = app(site().page(
            "https://example.org/u",
            "text/html",
            "<p><a href=\"http://[bad\">odd</a>",
        ));
        typed(&mut app, "example.org/u");
        key(&mut app, "Tab");
        assert_eq!(app.status_text(), "http://[bad");
    }

    /// A page arriving under a still pointer says what is under it.
    #[test]
    fn a_page_arriving_under_a_still_pointer_is_hovered() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        let link = point(&app, 0, 0);
        app.motion(Some(link));
        assert_eq!(app.hover, Some(0));
        typed(&mut app, "example.org/a");
        app.pointer = Some(link);
        assert_eq!(app.hover, None);
        key(&mut app, "M-Left");
        settle(&mut app);
        assert_eq!(app.hover, Some(0), "hovered without a motion");
    }

    /// A lane relayout whose job ends without answering, as a panic
    /// does, is answered refused; a post to a lost render thread starts
    /// another.
    #[test]
    fn a_lost_relayout_is_answered_and_a_lost_thread_started_again() {
        let renderer = Renderer::start(None).unwrap();
        let (_, _, answer) = renderer.relayout_parts(renderer.budget()).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _unanswered = document::tests::unanswered(&answer);
            panic!("the job");
        }));
        assert!(result.is_err());
        assert!(matches!(
            answer.lock().unwrap().take(),
            Some(Err(Refusal::Limit(_)))
        ));
        renderer.stop_thread();
        let (told, dropped) = mpsc::channel();
        let mut doc = Document::blank();
        doc.recorder = Some(told);
        renderer.let_go(Dropped::Document(doc));
        let thread = dropped.recv_timeout(WAIT).unwrap();
        assert_ne!(thread, std::thread::current().id());
    }

    /// A click on an image with no link opens its `src`; one in a link
    /// follows the link (DESIGN.md §10, "Links").
    #[test]
    fn a_click_on_an_unlinked_image_opens_its_src() {
        let page = "<p><img src=/a alt=picture> <a href=/b><img src=/c alt=linked></a>";
        let mut app = app(site().page("https://example.org/i", "text/html", page));
        typed(&mut app, "example.org/i");
        let image = point(&app, 0, 1);
        app.mouse(PointerPhase::Press, image, false);
        app.mouse(PointerPhase::Release, image, false);
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web");
        key(&mut app, "M-Left");
        settle(&mut app);
        let linked = point(&app, 0, 9);
        app.mouse(PointerPhase::Press, linked, false);
        app.mouse(PointerPhase::Release, linked, false);
        settle(&mut app);
        assert_eq!(app.title(), "B - td-web");
    }

    /// A link on an unwrapped line past the pane's edge is laid whole:
    /// it takes focus there, the page scrolled across to show it, and
    /// the status row names where it goes.
    #[test]
    fn a_link_past_an_unwrapped_lines_edge_takes_focus_and_is_named() {
        let page = format!(
            "<pre>{}<a href=\"/far\">far</a></pre><p><a href=\"/near\">near</a>",
            "x".repeat(300)
        );
        let mut app = app(site().page("https://example.org/w", "text/html", &page));
        typed(&mut app, "example.org/w");
        assert_eq!(line_text(&app, 0), format!("{}far", "x".repeat(300)));
        key(&mut app, "Tab");
        assert_eq!(app.current.view.focus, Some(0));
        assert_eq!(app.status_text(), "https://example.org/far");
        assert!(app.current.view.x > 0, "scrolled across to it");
        key(&mut app, "Tab");
        assert_eq!(app.status_text(), "https://example.org/near");
        assert_eq!(app.current.view.x, 0);
    }

    #[test]
    fn a_refused_status_note_leaves_whole_parts_on_the_window() {
        let mut app = app(site());
        app.current.doc.status = 503;
        app.current.doc.note = Some("long note ".repeat(80));
        let full = app.status_text();
        let parts: Vec<_> = full.split(" · ").collect();
        let mut saw_partial = false;
        for attempts in 0..32 {
            let budget = app
                .renderer
                .budget()
                .child_with_reservation_limit(1 << 20, attempts)
                .unwrap();
            let shown = app
                .try_status_text(&budget, usize::MAX)
                .unwrap_or_else(|partial| partial);
            if shown == full {
                assert!(saw_partial);
                return;
            }
            if !shown.is_empty() {
                assert!(shown.split(" · ").all(|part| parts.contains(&part)));
                saw_partial = true;
            }
        }
        panic!("the full status never fit");
    }

    /// The status row says where the reader is by the layout's lines: the
    /// last one shown whole, of all of them; and nothing on a page shown
    /// whole.
    #[test]
    fn the_status_row_counts_the_layouts_lines() {
        let lines: String = (0..200)
            .map(|n| format!("<p>line {n} with words enough to wrap twice here</p>"))
            .collect();
        let mut app = app(site().page("https://example.org/long", "text/html", &lines));
        typed(&mut app, "example.org/long");
        assert_eq!(app.status_text(), "17 of 200 lines");
        resize(&mut app, 200);
        let count = laid(&app).lines().len();
        assert!(count > 400, "lines wrapped: {count}");
        let (bottom, _) = app.current.view.bottom(laid(&app), &app.pane());
        assert!(bottom > 0);
        assert_eq!(app.status_text(), format!("{bottom} of {count} lines"));
        key(&mut app, "End");
        assert_eq!(app.status_text(), format!("{count} of {count} lines"));
        typed(&mut app, "example.org/a");
        assert_eq!(app.status_text(), "");
    }

    #[test]
    fn hover_follows_the_page_under_a_still_pointer() {
        let lines = format!("<p><a href=\"/a\">to a</a></p>{}", numbered(200));
        let mut app = app(site().page("https://example.org/long", "text/html", &lines));
        typed(&mut app, "example.org/long");
        app.motion(Some(point(&app, 0, 1)));
        assert_eq!(app.hover, Some(0));
        for _ in 0..3 {
            key(&mut app, "Down");
        }
        assert_eq!(app.hover, None, "the link scrolled away");
        for _ in 0..3 {
            key(&mut app, "Up");
        }
        assert_eq!(app.hover, Some(0));
        let mut board = Board::default();
        app.input(
            Input::Wheel {
                rows: 3,
                columns: 0,
            },
            &mut board,
        );
        assert_eq!(app.hover, None);
    }

    #[test]
    fn forge_patch_keeps_tabs_and_scrolls_to_its_last_column() {
        let code = format!("a\tb  {}end", "x".repeat(180));
        let markup=format!("<style>pre{{overflow:auto;tab-size:4}}.patch span{{display:inline-block;min-width:100%;padding:0 .5rem}}</style><pre class=patch><span>{code}</span></pre>");
        let mut app = app(site().page("https://example.org/d", "text/html", &markup));
        typed(&mut app, "example.org/d");
        for width in [390, 1280] {
            resize(&mut app, width);
            assert!(page_text(&app).contains(&code));
            let glyphs = painted(&mut app);
            let a = glyphs.iter().find(|g| g.1 == 'a').unwrap();
            let b = glyphs.iter().find(|g| g.1 == 'b').unwrap();
            assert_eq!(b.0 - a.0, 4 * CELL_WIDTH as i64);
            app.scroll_across(10000);
            assert!(app.current.view.x > 0);
            assert!(painted(&mut app).iter().any(|g| g.1 == 'd'));
            app.scroll_across(-10000);
            assert_eq!(app.current.view.x, 0);
        }
    }

    /// The wheel's columns scroll a page wider than the pane across, as
    /// `Left` and `Right` do.
    #[test]
    fn the_wheels_columns_scroll_across() {
        let page = format!("<pre>{}</pre>", "x".repeat(300));
        let mut app = app(site().page("https://example.org/w", "text/html", &page));
        typed(&mut app, "example.org/w");
        let mut board = Board::default();
        app.input(
            Input::Wheel {
                rows: 0,
                columns: 2,
            },
            &mut board,
        );
        let across = app.current.view.x;
        assert!(across > 0);
        key(&mut app, "Left");
        key(&mut app, "Left");
        assert_eq!(app.current.view.x, 0);
        key(&mut app, "Right");
        app.input(
            Input::Wheel {
                rows: 0,
                columns: 1,
            },
            &mut board,
        );
        assert_eq!(app.current.view.x, across);
        app.input(
            Input::Wheel {
                rows: 0,
                columns: -9,
            },
            &mut board,
        );
        assert_eq!(app.current.view.x, 0);
    }

    #[test]
    fn a_fragment_with_controls_is_shown_encoded() {
        let table = site().page(
            "https://example.org/f",
            "text/html",
            "<p><a href=\"/a#x\u{1}y\">go</a></p>",
        );
        let mut app = app(table);
        typed(&mut app, "example.org/f");
        key(&mut app, "Tab");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/a#x%01y");
    }

    #[test]
    fn native_target_restyles_before_scrolling() {
        let markup=format!("<style>article:target + p {{display:none}} article:target {{scroll-margin-top:1rem}}</style><a href=#two>next</a>{}<article id=one>first</article><p>first-note</p>{}<article id=two>second</article><p>second-note</p>{}",numbered(40),numbered(40),numbered(40));
        let mut app = app(site().page("https://example.org/f", "text/html", &markup));
        typed(&mut app, "example.org/f#one");
        relaid(&mut app);
        let check = |app: &App, shown: &str, hidden: &str| {
            let page = page_text(app);
            assert!(!page.contains(hidden));
            let line = (0..laid(app).lines().len())
                .find(|&i| line_text(app, i) == shown)
                .unwrap();
            let y = laid(app).lines()[line].y;
            assert_eq!(
                app.current.view.y,
                ((y - 16.0) * app.pane().density()).floor() as i64
            );
        };
        check(&app, "first", "first-note");
        app.follow_link(0, false);
        relaid(&mut app);
        check(&app, "second", "second-note");
        assert!(page_text(&app).contains("first-note"));
        typed(&mut app, "example.org/f#missing");
        relaid(&mut app);
        assert!(page_text(&app).contains("second-note"));
    }

    #[test]
    fn native_target_tracks_fragment_changes_while_author_styles_are_off() {
        let markup="<style>article:target + p {display:none}</style><a href=#two>next</a><article id=one>first</article><p>first-note</p><article id=two>second</article><p>second-note</p>";
        let mut app = app(site().page("https://example.org/f", "text/html", markup));
        typed(&mut app, "example.org/f#one");
        relaid(&mut app);
        assert!(!page_text(&app).contains("first-note"));
        key(&mut app, "F9");
        relaid(&mut app);
        app.follow_link(0, false);
        relaid(&mut app);
        assert!(page_text(&app).contains("second-note"));
        key(&mut app, "F9");
        relaid(&mut app);
        assert!(page_text(&app).contains("first-note"));
        assert!(!page_text(&app).contains("second-note"));
    }

    #[test]
    fn native_target_reload_restores_inside_a_revealed_panel() {
        let markup=format!("<style>article{{display:none}} article:target{{display:block}}</style>{}<article id=two><p>inside-panel</p>{}</article>{}",numbered(40),numbered(100),numbered(40));
        let mut app = app(site().page("https://example.org/f", "text/html", &markup));
        typed(&mut app, "example.org/f#two");
        relaid(&mut app);
        assert!(page_text(&app).contains("inside-panel"));
        app.current.view.y += 500;
        let y = app.current.view.y;
        app.reload();
        settle(&mut app);
        relaid(&mut app);
        assert!(page_text(&app).contains("inside-panel"));
        assert_eq!(app.current.view.y, y);
        typed(&mut app, "example.org/f#missing");
        relaid(&mut app);
        assert!(!page_text(&app).contains("inside-panel"));
        key(&mut app, "F9");
        relaid(&mut app);
        typed(&mut app, "example.org/f#two");
        relaid(&mut app);
        app.current.view.y += 500;
        let next = app.current.view.y;
        key(&mut app, "F9");
        relaid(&mut app);
        assert_eq!(app.current.view.y, next);
    }

    /// A URL's fragment scrolls to the element whose `id`, else whose
    /// `a`'s `name`, it names, else to the top; one on the page shown
    /// scrolls without a fetch.
    #[test]
    fn a_url_fragment_scrolls_to_its_element() {
        let page = format!(
            "<p><a href=\"#t\">to t</a> <a href=\"#n\">to n</a></p>{}<p id=t>target</p>{}\
             <p><a name=n>named</a></p>{}",
            numbered(50),
            numbered(50),
            numbered(50)
        );
        let table = Arc::new(site().page("https://example.org/f", "text/html", &page));
        let mut app = app_over(table.clone());
        let shown_at = |app: &App, text: &str| {
            let laid = laid(app);
            let at = (0..laid.lines().len())
                .find(|&at| line_text(app, at) == text)
                .unwrap();
            laid.lines()[at].y as i64
        };
        typed(&mut app, "example.org/f#t");
        assert_eq!(app.address.text(), "https://example.org/f#t");
        assert_eq!(app.current.view.y, shown_at(&app, "target"));
        assert_eq!(line_text(&app, top_line(&app)), "target");
        key(&mut app, "Home");
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert!(app.loading.is_none(), "no fetch for the page shown");
        assert_eq!(table.reach().len(), 1);
        assert_eq!(app.address.text(), "https://example.org/f#n");
        assert_eq!(app.current.view.y, shown_at(&app, "named"));
        typed(&mut app, "example.org/f#nothing");
        assert_eq!(app.current.view.y, 0, "a fragment naming nothing");
    }

    /// A fragment naming a fixed box's element scrolls nothing: the box is
    /// shown however the page is scrolled.
    #[test]
    fn a_url_fragment_naming_a_fixed_box_scrolls_nothing() {
        let page = format!(
            "{}<div id=t style='position:fixed;bottom:0;left:0'>footer</div>",
            numbered(50)
        );
        let mut app = app(site().page("https://example.org/f", "text/html", &page));
        typed(&mut app, "example.org/f#t");
        let laid = laid(&app);
        let footer = (0..laid.lines().len())
            .find(|&at| line_text(&app, at) == "footer")
            .unwrap();
        assert!(laid.lines()[footer].y > 0.0);
        assert_eq!(app.current.view.y, 0);
    }

    /// A fragment scrolls to an inline drawing its `id` names, below the
    /// fold, as to any element; one naming HTML in its `foreignObject`,
    /// which has no box, names nothing, so the page shows its top.
    #[test]
    fn a_url_fragment_scrolls_to_a_drawing_not_into_it() {
        let page = format!(
            "{}<p>chart <svg id=chart width=10 height=10><foreignObject>\
             <p id=inner>in</p></foreignObject></svg></p>{}",
            numbered(50),
            numbered(50)
        );
        let table = Arc::new(site().page("https://example.org/f", "text/html", &page));
        let mut app = app_over(table);
        typed(&mut app, "example.org/f#chart");
        assert!(app.current.view.y > 0);
        assert_eq!(line_text(&app, top_line(&app)).trim_end(), "chart");
        typed(&mut app, "example.org/f#inner");
        assert_eq!(app.current.view.y, 0);
    }

    #[test]
    fn f8_sets_body_text_in_serif_and_back_and_is_listed() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        assert_eq!(laid(&app).want.body, TextFamily::Sans);
        key(&mut app, "F8");
        assert!(
            app.status_text().contains("Serif") && app.status_text().contains("not loaded"),
            "{}",
            app.status_text()
        );
        relaid(&mut app);
        assert_eq!(laid(&app).want.body, TextFamily::Serif);
        assert_eq!(laid(&app).want, app.want());
        key(&mut app, "F8");
        relaid(&mut app);
        assert_eq!(laid(&app).want.body, TextFamily::Sans);
        assert!(BROWSER_KEYS.iter().any(|(keys, _)| *keys == "F8"));
    }

    /// `F8` lays the page out again, its styles kept, and keeps the
    /// selection and the top's place.
    #[test]
    fn f8_lays_out_again_and_keeps_the_selection() {
        let mut app = one_paragraph();
        // The line after the top's, which is in part above the pane.
        let line = top_line(&app) + 1;
        app.drag_from(point(&app, line, 0), point(&app, line + 2, 3));
        let selection = app.current.view.selection;
        let copy = copied(&mut app);
        assert!(copy[0].len() > 100, "{copy:?}");
        let styled = laid(&app).styled_ref().try_clone().unwrap();
        let place = top(&app).place;
        key(&mut app, "F8");
        assert!(app.current.relayout.is_some() || app.current.again);
        relaid(&mut app);
        assert_eq!(laid(&app).want.body, TextFamily::Serif);
        assert!(
            BudgetShared::ptr_eq(laid(&app).styled_ref(), &styled),
            "a layout only"
        );
        assert_eq!(app.current.view.selection, selection);
        assert_eq!(copied(&mut app), copy);
        assert_eq!(top(&app).place, place);
    }

    /// `F9` shows the page without its own styles, and with them again;
    /// on a page with none of its own it says so and lays nothing.
    #[test]
    fn f9_toggles_the_pages_own_styles() {
        let table = site()
            .page(
                "https://example.org/s",
                "text/html",
                "<style>p{display:none}</style><p>hidden text</p>",
            )
            .page("https://example.org/t.txt", "text/plain", "plain text");
        let mut app = app(table);
        key(&mut app, "F9");
        assert_eq!(app.status_text(), "F9 shows a page without its styles");
        typed(&mut app, "example.org/s");
        assert_eq!(page_text(&app), "");
        key(&mut app, "F9");
        assert_eq!(app.status_text(), "the page without its own styles");
        relaid(&mut app);
        assert!(!laid(&app).want.styles);
        assert_eq!(page_text(&app), "hidden text");
        app.message = None;
        assert!(
            app.status_text().contains("without the page's styles (F9)"),
            "{}",
            app.status_text()
        );
        key(&mut app, "F9");
        assert_eq!(app.status_text(), "the page's own styles");
        relaid(&mut app);
        assert_eq!(page_text(&app), "");
        app.message = None;
        assert!(!app.status_text().contains("F9"), "{}", app.status_text());
        // Off again, then another page: it comes with its styles.
        key(&mut app, "F9");
        relaid(&mut app);
        typed(&mut app, "example.org/t.txt");
        assert!(app.current.styles);
        assert!(laid(&app).want.styles);
        key(&mut app, "F9");
        assert_eq!(app.status_text(), "this page shows no styles of its own");
        assert!(app.current.styles);
        assert!(app.current.relayout.is_none() && !app.current.again);
        assert!(BROWSER_KEYS.iter().any(|(keys, _)| *keys == "F9"));
    }

    /// A page that is one long paragraph of numbered words, and an app
    /// scrolled into it.
    fn one_paragraph() -> App {
        let words: Vec<String> = (0..2000).map(|n| format!("w{n}")).collect();
        let page = format!("<div><a href=\"/a\">to a</a> {}</div>", words.join(" "));
        let mut app = app(site().page("https://example.org/p", "text/html", &page));
        typed(&mut app, "example.org/p");
        for _ in 0..30 {
            key(&mut app, "Down");
        }
        app
    }

    /// The first word of the line at the top.
    fn first_word(app: &App) -> String {
        let text = line_text(app, top_line(app));
        text.split(' ').next().unwrap().to_string()
    }

    #[test]
    fn a_resize_or_f8_keeps_the_place_inside_a_logical_line() {
        let mut app = one_paragraph();
        assert_eq!(
            text::paragraph(laid(&app), 0),
            (0, laid(&app).lines().len() - 1)
        );
        // Each time the line at the top holds the word the last top
        // began with.
        for change in [Some(300), Some(800), None] {
            let word = first_word(&app);
            match change {
                Some(width) => resize(&mut app, width),
                None => {
                    key(&mut app, "F8");
                    relaid(&mut app);
                }
            }
            assert!(top_line(&app) > 0, "not the paragraph's start");
            let shown = line_text(&app, top_line(&app));
            assert!(shown.split(' ').any(|w| w == word), "{word} in {shown}");
        }
    }

    /// A resize asks the render thread for a layout at the new width; the
    /// old one is shown meanwhile, the status row saying so, and the new
    /// one shows the line that held the top's place at the top.
    #[test]
    fn a_resize_lays_the_page_out_again_and_keeps_the_top() {
        let mut app = one_paragraph();
        let before = top(&app);
        let word = first_word(&app);
        app.input(Input::Resize(surface(300)), &mut Board::default());
        assert!(app.current.relayout.is_some());
        assert_eq!(laid(&app).want.width, 784.0, "the old layout shown");
        assert!(
            app.status_text().contains("laying out"),
            "{}",
            app.status_text()
        );
        assert_eq!(app.wait_ms(0), LOADING_WAIT_MS);
        relaid(&mut app);
        assert_eq!(laid(&app).want.width, 284.0);
        assert!(!app.status_text().contains("laying out"));
        let after = top(&app);
        assert_eq!(
            text::line_of(laid(&app), before.place),
            text::line_of(laid(&app), after.place)
        );
        let shown = line_text(&app, top_line(&app));
        assert!(shown.split(' ').any(|w| w == word), "{word} in {shown}");
        // Resized and back before the first comes: the page is laid for
        // the window's width at the end.
        app.input(Input::Resize(surface(500)), &mut Board::default());
        app.input(Input::Resize(surface(300)), &mut Board::default());
        relaid(&mut app);
        assert_eq!(laid(&app).want, app.want());
        app.input(Input::Resize(surface(500)), &mut Board::default());
        app.input(Input::Resize(surface(600)), &mut Board::default());
        relaid(&mut app);
        assert_eq!(laid(&app).want, app.want());
    }

    #[test]
    fn back_after_a_resize_opens_at_the_same_text() {
        let mut app = one_paragraph();
        resize(&mut app, 300);
        let word = first_word(&app);
        typed(&mut app, "example.org/a");
        resize(&mut app, 800);
        key(&mut app, "M-Left");
        settle(&mut app);
        relaid(&mut app);
        assert!(top_line(&app) > 0);
        let shown = line_text(&app, top_line(&app));
        assert!(shown.split(' ').any(|w| w == word), "{word} in {shown}");
    }

    /// A history step back opens the page at the top's place and offset
    /// it had.
    #[test]
    fn a_step_back_restores_the_top() {
        let mut app = app(site().page("https://example.org/long", "text/html", &numbered(200)));
        typed(&mut app, "example.org/long");
        for _ in 0..10 {
            key(&mut app, "Down");
        }
        let (y, anchor) = (app.current.view.y, top(&app));
        assert_eq!(y, 160);
        typed(&mut app, "example.org/a");
        key(&mut app, "M-Left");
        settle(&mut app);
        assert_eq!(app.current.view.y, y);
        assert_eq!(top(&app), anchor);
        key(&mut app, "M-Right");
        settle(&mut app);
        assert_eq!(app.current.view.y, 0);
    }

    #[test]
    fn a_relayout_marks_matches_again_without_moving_to_one() {
        let mut app = app(site().page("https://example.org/long", "text/html", &numbered(200)));
        typed(&mut app, "example.org/long");
        key(&mut app, "/");
        for c in "line 15".chars() {
            let chord = if c == ' ' {
                "space".to_string()
            } else {
                c.to_string()
            };
            key(&mut app, &chord);
        }
        key(&mut app, "Return");
        assert!(app.current.view.y > 0, "find moved to a match");
        let at = app.current.view.at;
        let hits = app.current.view.hits().len();
        assert_eq!(hits, 11);
        key(&mut app, "Escape");
        key(&mut app, "Home");
        let selection = app.current.view.selection;
        resize(&mut app, 400);
        assert_eq!(app.current.view.y, 0, "not moved to the match");
        assert_eq!(app.current.view.hits().len(), hits);
        assert_eq!(app.current.view.at, at);
        assert_eq!(app.current.view.selection, selection);
    }

    #[test]
    fn a_stopped_or_overtaken_navigation_tells_its_worker() {
        let (release, held) = mpsc::channel();
        let mut app = app_over(Arc::new(Held {
            table: site(),
            release: Mutex::new(held),
        }));
        type_address(&mut app, "example.org/a");
        let first = Arc::clone(&app.loading.as_ref().unwrap().stopped.0);
        type_address(&mut app, "example.org/b");
        assert!(first.load(Ordering::SeqCst), "overtaken");
        let second = Arc::clone(&app.loading.as_ref().unwrap().stopped.0);
        assert!(!second.load(Ordering::SeqCst));
        key(&mut app, "Escape");
        assert!(second.load(Ordering::SeqCst), "stopped");
        release.send(()).unwrap();
        release.send(()).unwrap();
        idle(&app);
    }

    #[test]
    fn a_narrow_pane_lays_at_the_least_width_and_cuts_lines_at_its_edge() {
        let mut app = one_paragraph();
        resize(&mut app, 40);
        let least = MIN_WRAP_EMS * i64::from(td_ui::prose::SIZE);
        assert_eq!(laid(&app).want.width, least as f64);
        let pane = app.pane();
        let edge = pane.rect.x + i64::from(pane.rect.width);
        let left = pane.rect.x + pane.inset;
        assert!(
            laid(&app)
                .lines()
                .iter()
                .any(|line| left + text::horizontal(line).1 as i64 > edge),
            "lines wider than the pane"
        );
        let pens: Vec<i64> = painted(&mut app).iter().map(|&(x, _, _)| x).collect();
        assert!(!pens.is_empty());
        let overhang = i64::from(td_ui::prose::OVERHANG);
        assert!(pens.iter().all(|&x| x < edge + overhang), "{pens:?}");
    }

    /// `Left` and `Right` scroll a page wider than the pane across it,
    /// within its extent; a page that fits does not move.
    #[test]
    fn left_and_right_scroll_a_page_wider_than_the_pane() {
        let page = format!("<pre>{}END</pre>", "x".repeat(300));
        let mut app = app(site().page("https://example.org/w", "text/html", &page));
        typed(&mut app, "example.org/w");
        key(&mut app, "Right");
        assert_eq!(app.current.view.x, 4 * CELL_WIDTH as i64);
        key(&mut app, "Left");
        assert_eq!(app.current.view.x, 0);
        key(&mut app, "Left");
        assert_eq!(app.current.view.x, 0);
        for _ in 0..200 {
            key(&mut app, "Right");
        }
        let most = app.current.view.x;
        key(&mut app, "Right");
        assert_eq!(app.current.view.x, most, "the extent's edge");
        let pane = app.pane();
        let right = text::horizontal(&laid(&app).lines()[0]).1 as i64;
        assert!(most + pane.width() >= right, "{most} {right}");
        assert!(most < right);
        // Its end is now on the screen.
        let end = point(&app, 0, 300);
        assert!(pane.rect.contains(end.0, end.1));
        let mut app2 = app_over(Arc::new(site()));
        typed(&mut app2, "example.org");
        key(&mut app2, "Right");
        assert_eq!(app2.current.view.x, 0);
    }

    #[test]
    fn a_resize_keeps_the_line_at_the_top() {
        let page: String = (0..100)
            .map(|n| format!("<p>paragraph {n} has words enough to wrap</p>"))
            .collect();
        let mut app = app(site().page("https://example.org/p", "text/html", &page));
        typed(&mut app, "example.org/p");
        while top_line(&app) < 41 {
            key(&mut app, "Down");
        }
        assert_eq!(top_line(&app), 41);
        assert_eq!(line_text(&app, 41), "paragraph 41 has words enough to wrap");
        let place = top(&app).place;
        let wide = laid(&app).lines().len();
        resize(&mut app, 200);
        assert!(laid(&app).lines().len() > wide);
        let at = top_line(&app);
        assert_eq!(top(&app).place, place);
        assert_eq!(text::paragraph(laid(&app), at).0, at, "its first line");
        assert!(line_text(&app, at).starts_with("paragraph 41 "));
    }

    /// The pointer's presses, moves and releases, as methods so a point
    /// read from the app can be an argument.
    trait Pointing {
        fn mouse(&mut self, phase: PointerPhase, at: (i64, i64), extend: bool);
        /// A press at `from`, the pointer moved to `to` and released there.
        fn drag_from(&mut self, from: (i64, i64), to: (i64, i64));
        /// A click at `at`, `ms` after the window began.
        fn click_at(&mut self, at: (i64, i64), ms: u64);
        fn shift_click(&mut self, at: (i64, i64));
    }

    impl Pointing for App {
        fn mouse(&mut self, phase: PointerPhase, (x, y): (i64, i64), extend: bool) {
            let mut board = Board::default();
            self.input(
                Input::Pointer {
                    phase,
                    x,
                    y,
                    extend,
                    follow: false,
                },
                &mut board,
            );
        }

        fn drag_from(&mut self, from: (i64, i64), to: (i64, i64)) {
            self.mouse(PointerPhase::Press, from, false);
            self.mouse(PointerPhase::Move, to, false);
            self.mouse(PointerPhase::Release, to, false);
        }

        fn click_at(&mut self, at: (i64, i64), ms: u64) {
            self.clock.fixed = Some(ms);
            self.mouse(PointerPhase::Press, at, false);
            self.mouse(PointerPhase::Release, at, false);
        }

        fn shift_click(&mut self, at: (i64, i64)) {
            self.mouse(PointerPhase::Press, at, true);
            self.mouse(PointerPhase::Release, at, false);
        }
    }

    /// What Ctrl+C copies.
    fn copied(app: &mut App) -> Vec<String> {
        let mut board = Board::default();
        app.input(
            Input::Key {
                chord: "C-c",
                repeat: false,
            },
            &mut board,
        );
        board.copies
    }

    /// A point a pixel into cell `glyph` of line `line` of the layout:
    /// without faces every scalar is a cell, so its left half.
    fn point(app: &App, line: usize, glyph: usize) -> (i64, i64) {
        let pane = app.pane();
        let frame = app.current.view.frame(&pane);
        let line = &laid(app).lines()[line];
        let left = text::horizontal(line).0;
        let scale = pane.density();
        let x = (left + (CELL_WIDTH * glyph) as f64) * scale;
        (
            frame.x + x as i64 + 1,
            frame.y + (line.y * scale) as i64 + 1,
        )
    }

    /// A point 2 px into the replaced box laid for `node`.
    fn on_control(app: &App, node: NodeId) -> (i64, i64) {
        let pane = app.pane();
        let frame = app.current.view.frame(&pane);
        let laid = laid(app);
        let (x, y) = laid
            .lines()
            .iter()
            .find_map(|line| line.replaced.iter().find(|r| r.node == node))
            .map(|r| (r.x, r.y))
            .or_else(|| laid.control_box(node).map(|b| (b.x, b.y)))
            .unwrap();
        let scale = pane.density();
        (
            frame.x + ((x + 2.0) * scale) as i64,
            frame.y + ((y + 2.0) * scale) as i64,
        )
    }

    /// The node of the element whose `id` is `id`.
    fn by_id(app: &App, id: &str) -> NodeId {
        laid(app)
            .tree()
            .document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
            .map(|(node, _)| node)
            .unwrap()
    }

    /// A frame of the window as it draws it, recorded.
    struct Recorded(Vec<Draw>);
    impl Canvas for Recorded {
        fn draw(&mut self, draw: Draw) {
            self.0.push(draw);
        }
        fn image(&mut self, _: Rect, _: Rect, _: u64, _: &Fitted, _: usize) {}
    }

    fn framed(app: &mut App) -> Vec<Draw> {
        let mut recorded = Recorded(Vec::new());
        let surface = app.surface;
        app.frame(surface, &mut recorded);
        recorded.0
    }

    #[test]
    fn automatic_refresh_repeats_only_the_visible_get_until_stopped() {
        let url = "https://example.org/?log=9";
        let table = Arc::new(site().page(
            url,
            "text/html",
            "<meta http-equiv=refresh content=2><p>Live log",
        ));
        let mut app = app_over(table.clone());
        app.clock.fixed = Some(100);
        typed(&mut app, url);
        assert_eq!(app.current.refresh, Some(2100));
        app.clock.fixed = Some(2099);
        app.poll(0);
        assert_eq!(table.urls(), [url]);
        app.clock.fixed = Some(2100);
        app.poll(0);
        settle(&mut app);
        assert_eq!(table.urls(), [url, url]);
        assert!(app.back.is_empty());
        assert!(app.new_tab(false));
        app.clock.fixed = Some(5000);
        app.poll(0);
        assert_eq!(table.urls(), [url, url]);
        app.close_tab();
        key(&mut app, "Escape");
        app.clock.fixed = Some(9000);
        app.poll(0);
        settle(&mut app);
        assert_eq!(table.urls(), [url, url]);
    }

    #[test]
    fn automatic_refresh_preserves_an_edit_during_the_fetch() {
        use td_page::controls::State;
        let url = "https://example.org/f";
        let mut app = app(site().page(
            url,
            "text/html",
            "<meta http-equiv=refresh content=2><input id=q>",
        ));
        app.clock.fixed = Some(0);
        typed(&mut app, url);
        app.clock.fixed = Some(2000);
        app.poll(0);
        assert!(app.loading.is_some());
        let field = by_id(&app, "q");
        app.focus_control(field);
        key(&mut app, "z");
        settle(&mut app);
        assert_eq!(app.current.forms.typed(field), Some("z"));
        assert_eq!(app.current.refresh, Some(4000));
        assert!(app.refresh_wait().is_none());
    }

    #[test]
    fn automatic_refresh_pauses_for_the_switcher_and_stop_survives_poll() {
        use crate::app::navigation::Hit;
        let url = "https://example.org/log";
        let mut app = app(site().page(
            url,
            "text/html",
            "<meta http-equiv=Refresh content=2><p>Live",
        ));
        app.clock.fixed = Some(0);
        typed(&mut app, url);
        key(&mut app, "C-S-a");
        assert!(app.switcher.is_some());
        app.clock.fixed = Some(2000);
        app.poll(0);
        assert!(app.loading.is_none());
        key(&mut app, "Escape");
        app.poll(0);
        assert!(app.loading.is_some());
        app.mouse(PointerPhase::Press, (160, 10), false);
        app.poll(0);
        assert_eq!(app.navigation_hit(160, 10), Some(Hit::Stop));
        app.mouse(PointerPhase::Release, (160, 10), false);
        assert_eq!(app.navigation_hit(160, 10), Some(Hit::Reload));
        assert_eq!(app.status_text(), "automatic refresh stopped");
        assert!(app.loading.is_none());
    }

    #[test]
    fn automatic_refresh_ignores_urls_zero_body_markup_and_overflow() {
        for content in ["0", "1;url=/a", "1.5", "-1", "18446744073709551615"] {
            let page = format!("<meta http-equiv=refresh content='{content}'><p>Static");
            let mut app = app(site().page("https://example.org/f", "text/html", &page));
            typed(&mut app, "example.org/f");
            assert_eq!(app.current.refresh, None, "{content}");
        }
        let mut app = app(site().page(
            "https://example.org/f",
            "text/html",
            "<body><meta http-equiv=refresh content=2>",
        ));
        typed(&mut app, "example.org/f");
        assert_eq!(app.current.refresh, None);
    }

    #[test]
    fn native_interaction_matches_ancestors_and_keyboard_focus() {
        let markup="<style>article:is(:hover) #h, a:focus-visible ~ #k, a:focus ~ #f {display:none}</style><article><a href=#here>link</a> <span id=h>hover</span> <span id=k>keys</span> <span id=f>focus</span></article><button id=here>next</button>";
        let mut app = app(site().page("https://example.org/f", "text/html", markup));
        typed(&mut app, "example.org/f");
        assert!(page_text(&app).contains("hover"));
        app.motion(Some(point(&app, 0, 1)));
        relaid(&mut app);
        assert!(!page_text(&app).contains("hover"));
        key(&mut app, "F9");
        relaid(&mut app);
        app.motion(None);
        key(&mut app, "F9");
        relaid(&mut app);
        assert!(page_text(&app).contains("hover"));
        app.motion(None);
        relaid(&mut app);
        assert!(page_text(&app).contains("keys"));
        key(&mut app, "Tab");
        relaid(&mut app);
        let text = page_text(&app);
        assert!(
            !text.contains("keys") && !text.contains("focus") && text.contains("hover"),
            "{text}"
        );
        key(&mut app, "Tab");
        relaid(&mut app);
        assert!(page_text(&app).contains("keys"));
        app.click_at(point(&app, 0, 1), 100);
        relaid(&mut app);
        let text = page_text(&app);
        assert!(text.contains("keys") && !text.contains("focus"), "{text}");
        key(&mut app, "PageDown");
        relaid(&mut app);
        assert!(page_text(&app).contains("keys"));
    }

    #[test]
    fn native_interaction_removes_stale_focus_when_a_link_disappears() {
        let markup="<style>a:focus,a:focus-visible + span{display:none}</style><a href=#here>link</a><span>hint</span>";
        let mut app = app(site().page("https://example.org/f", "text/html", markup));
        typed(&mut app, "example.org/f");
        key(&mut app, "Tab");
        relaid(&mut app);
        assert!(app.focused().is_none());
        assert!(page_text(&app).contains("hint"));
    }

    #[test]
    fn native_disclosure_layered_child_activates_summary() {
        let cases=&[
            "<details><summary><span style='position:relative;display:block'>Show</span></summary>inside</details>",
            "<details><summary><span style='position:relative;display:block;visibility:hidden'>Show</span></summary>inside</details>",
        ];
        for &html in cases {
            let mut app = app(site().page("https://example.org/f", "text/html", html));
            typed(&mut app, "example.org/f");
            let line = laid(&app)
                .lines()
                .iter()
                .position(|l| l.fragments.iter().any(|f| !f.generated))
                .unwrap();
            app.click_at(point(&app, line, 1), 100);
            relaid(&mut app);
            assert!(page_text(&app).contains("inside"));
        }
    }

    #[test]
    fn native_disclosure_inline_summary_keeps_inner_field_hits() {
        let html="<details><summary id=s style='display:inline'><label for=i>label</label><input id=i value=hello></summary>inside</details>";
        let mut app = app(site().page("https://example.org/f", "text/html", html));
        typed(&mut app, "example.org/f");
        let s = by_id(&app, "s");
        let i = by_id(&app, "i");
        assert!(laid(&app).control_box(s).is_some());
        let (x, y) = on_control(&app, i);
        app.click_at((x, y), 100);
        assert_eq!(app.focused(), Some(i));
        assert_eq!(app.current.field.as_ref().unwrap().entry.caret(), 0);
        app.focus_control(s);
        app.click_at((x - 8, y + 6), 600);
        assert_eq!(app.focused(), Some(i));
        app.focus_control(s);
        key(&mut app, "Return");
        relaid(&mut app);
        assert!(page_text(&app).contains("inside"));
    }

    #[test]
    fn native_disclosure_recascades_and_keeps_control_state() {
        let html = "<style>details[open]+p {display:none}</style>
          <details>leading<summary id=s><b>Show</b> <a href=#x id=l>link</a></summary>
          secret<input id=i><summary id=late>second</summary></details><p>closed</p>
          <details open><summary id=t>Hide</summary>other</details><p id=x>end</p>";
        let mut app = app(site().page("https://example.org/f", "text/html", html));
        typed(&mut app, "example.org/f");
        let s = by_id(&app, "s");
        let i = by_id(&app, "i");
        let t = by_id(&app, "t");
        let visible = page_text(&app);
        assert!(
            visible.contains("Show") && visible.contains("closed") && visible.contains("other"),
            "{visible}"
        );
        assert!(
            !visible.contains("secret")
                && !visible.contains("leading")
                && !visible.contains("second"),
            "{visible}"
        );
        assert!(app.current.view.index_of(laid(&app), i).is_none());
        let glyphs = painted(&mut app);
        assert!(glyphs.iter().any(|g| g.1 == '▶'), "{glyphs:?}");
        assert!(glyphs.iter().any(|g| g.1 == '▼'));
        let l = by_id(&app, "l");
        let link = app.current.view.index_of(laid(&app), l).unwrap();
        let (_, y) = point(&app, 0, 1);
        assert!((0..300).any(|x| app.link_at(x, y) == Some(link)));
        app.click_at(on_control(&app, s), 100);
        relaid(&mut app);
        assert!(!painted(&mut app).iter().any(|g| g.1 == '▶'));
        assert_eq!(app.focused(), Some(s));
        assert!(page_text(&app).contains("secret"));
        assert!(!page_text(&app).contains("closed"));
        assert!(app
            .current
            .view
            .index_of(laid(&app), by_id(&app, "late"))
            .is_none());
        app.focus_control(i);
        key(&mut app, "x");
        app.focus_control(s);
        key(&mut app, "space");
        relaid(&mut app);
        assert!(!page_text(&app).contains("secret"));
        key(&mut app, "Return");
        relaid(&mut app);
        resize(&mut app, 390);
        assert!(page_text(&app).contains("secret"));
        assert_eq!(app.current.forms.typed(i), Some("x"));
        app.focus_control(t);
        key(&mut app, "Return");
        relaid(&mut app);
        assert!(!page_text(&app).contains("other"));
        assert!(page_text(&app).contains("secret"));
        key(&mut app, "space");
        key(&mut app, "space");
        relaid(&mut app);
        assert!(!page_text(&app).contains("other"));
    }

    #[test]
    fn label_clicks_focus_fields_and_toggle_boxes() {
        use td_page::controls::State;
        let page = "<p><label for=a><span>Name</span></label><input id=a></p>
                    <p><label>Enable<input type=hidden><input type=checkbox id=b></label></p>
                    <p><label for=missing>Wrong<input id=c></label></p>
                    <p><label for=d>Duplicate</label><span id=d></span><input id=d></p>
                    <p><label>Disabled<input disabled><input id=e></label></p>
                    <p><label for=''>Empty<input></label></p>
                    <p><label>Output<output></output><input></label></p>
                    <p><label>Side<select id=s><option>old<option>new</select></label></p>
                    <p><label>Radio<input type=radio name=r id=r></label><input type=radio name=r id=prev checked></p>
                    <p><label for=b><a href=/a>Link</a></label></p>";
        let mut app = app(site().page("https://example.org/f", "text/html", page));
        typed(&mut app, "example.org/f");
        let tree = app.current.doc.page().unwrap().tree.try_clone().unwrap();
        let b = by_id(&app, "b");
        app.click_at(point(&app, 0, 1), 100);
        assert_eq!(app.focused(), Some(by_id(&app, "a")));
        key(&mut app, "x");
        assert_eq!(app.current.forms.typed(by_id(&app, "a")), Some("x"));
        app.click_at(point(&app, 1, 1), 500);
        assert_eq!(app.focused(), Some(b));
        assert_eq!(app.current.forms.checked(&tree, b), Some(true));
        app.click_at(on_control(&app, b), 900);
        assert_eq!(app.current.forms.checked(&tree, b), Some(false));
        for line in 2..=6 {
            app.click_at(point(&app, line, 1), 1500 + line as u64 * 500);
            assert_eq!(app.focused(), None);
        }
        app.click_at(point(&app, 7, 1), 5000);
        let select = by_id(&app, "s");
        assert_eq!(app.focused(), Some(select));
        assert_eq!(app.current.forms.chosen(tree.document(), select), None);
        app.click_at(point(&app, 8, 1), 5500);
        assert_eq!(
            app.current.forms.checked(&tree, by_id(&app, "r")),
            Some(true)
        );
        assert_eq!(
            app.current.forms.checked(&tree, by_id(&app, "prev")),
            Some(false)
        );
        app.click_at(point(&app, 9, 1), 6000);
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/a");
    }

    /// Tab reaches a page's usable controls among its links, a
    /// block-level one below the fold shown; Space toggles a check box,
    /// the page not scrolled, and checks a radio button, clearing its
    /// group's; Up and Down step a select, not past its ends; a click
    /// focuses a control and acts as Space does, a select's stepping
    /// round, and follows no link the control is in; Return on a control
    /// goes nowhere, nor does an `href` on one show; the window paints
    /// each as changed and frames the focused one; a new page forgets it.
    #[test]
    fn a_pages_controls_take_focus_keys_and_clicks() {
        use td_page::controls::State;
        let page = "<title>F</title><p><a href=/a>a</a> \
                    <input type=checkbox id=c href=/evil> \
                    <input type=radio name=r id=r1 checked> <input type=radio name=r id=r2> \
                    <select id=s><option>one<option disabled>off<option>two</select> \
                    <a href=/b>b</a> <a href=/in><input type=checkbox id=k></a> \
                    <input type=checkbox id=off disabled>\
                    <div style=height:3000px></div>\
                    <input type=checkbox id=bk style=display:block>";
        let table = Arc::new(site().page("https://example.org/f", "text/html", page));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        let [c, r1, r2, s, k, bk] = ["c", "r1", "r2", "s", "k", "bk"].map(|id| by_id(&app, id));
        // The ring: links and usable controls in tree order, the
        // disabled box passed by, the block-level one shown.
        let mut ring = Vec::new();
        for _ in 0..9 {
            key(&mut app, "Tab");
            ring.push(app.focused().unwrap());
        }
        let link = |app: &App, node| laid(app).tree().link(node) == Some(node);
        assert!([0, 5, 6].iter().all(|&at| link(&app, ring[at])), "{ring:?}");
        assert_eq!(ring[1..5], [c, r1, r2, s]);
        assert_eq!(ring[7..], [k, bk]);
        let border = laid(&app).control_box(bk).unwrap();
        let pane = app.pane();
        let top = app.current.view.y;
        assert!(top > 0, "scrolled to the block-level box");
        assert!(border.y as i64 >= top && (border.y + border.height) as i64 <= top + pane.height());
        // Space on the box: checked, and the page not scrolled.
        app.current.view.y = 0;
        // Hovering a control holds nothing hovered: the focused link
        // keeps its mark and its address shows.
        app.current.view.focus = Some(0);
        app.motion(Some(on_control(&app, c)));
        assert_eq!(app.hover, None, "a control is not hovered");
        assert_eq!(app.status_text(), "https://example.org/a");
        app.motion(None);
        app.current.view.focus = None;
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(c));
        let tree = app.current.doc.page().unwrap().tree.try_clone().unwrap();
        let document = tree.document();
        let checked = |app: &App, node| app.current.forms.checked(&tree, node);
        key(&mut app, "space");
        assert_eq!(checked(&app, c), Some(true));
        assert_eq!(app.current.view.y, 0, "Space taken, not scrolling");
        key(&mut app, "space");
        assert_eq!(checked(&app, c), Some(false));
        // Its `href` is no link's: nothing shown, nothing followed.
        assert!(!app.status_text().contains("evil"), "{}", app.status_text());
        let asked = table.urls().len();
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(table.urls().len(), asked);
        assert_eq!(app.title(), "F - td-web");
        // The second radio: checked, the first cleared.
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(r2));
        key(&mut app, "space");
        assert_eq!(
            (checked(&app, r1), checked(&app, r2)),
            (Some(false), Some(true))
        );
        // The select: Down past the disabled option, not past its end.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(s));
        let label = |app: &App| {
            app.current
                .forms
                .chosen(document, s)
                .map(|option| td_page::controls::label(document, option).collect::<String>())
        };
        key(&mut app, "Down");
        assert_eq!(label(&app).as_deref(), Some("two"));
        key(&mut app, "Down");
        assert_eq!(label(&app).as_deref(), Some("two"), "not past its end");
        key(&mut app, "Up");
        assert_eq!(label(&app).as_deref(), Some("one"));
        // A click on the box in a link focuses and checks it, following
        // nothing; on the select, steps it on, round from its last to
        // its first; on the block-level box, checks it.
        let at = on_control(&app, k);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(app.focused(), Some(k));
        assert_eq!(checked(&app, k), Some(true));
        assert_eq!(table.urls().len(), asked, "the link it is in not followed");
        let at = on_control(&app, s);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(label(&app).as_deref(), Some("two"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(label(&app).as_deref(), Some("one"), "round");
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(label(&app).as_deref(), Some("two"));
        // The window paints the select as changed and frames it, focused.
        let draws = framed(&mut app);
        let text: String = draws
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { scalar, .. } => Some(scalar),
                _ => None,
            })
            .collect();
        assert!(text.contains("two") && !text.contains("one"), "{text}");
        let frames = draws
            .iter()
            .filter(|d| matches!(d.primitive, Primitive::Fill { color, .. } if color == td_ui::raster::SELECTED))
            .count();
        assert_eq!(frames, 4, "the focused select's frame");
        // The block-level box, clicked where it is shown.
        key(&mut app, "End");
        let at = on_control(&app, bk);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(app.focused(), Some(bk));
        assert_eq!(checked(&app, bk), Some(true));
        // A new page forgets it.
        typed(&mut app, "example.org/f");
        let tree = app.current.doc.page().unwrap().tree.try_clone().unwrap();
        assert_eq!(app.current.forms.checked(&tree, c), None);
    }

    /// The glyphs a frame of the window draws, in order.
    fn framed_text(app: &mut App) -> String {
        framed(app)
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { scalar, .. } => Some(scalar),
                _ => None,
            })
            .collect()
    }

    /// A focused text field is edited in place: typed, moved in,
    /// selected and replaced, the page's keys (`/`, Space) its text; its
    /// text and caret are painted; a password shows bullets until
    /// `Ctrl+Shift+H` and does not copy; a read-only field moves but
    /// takes no text; `maxlength` stops it; a paste's first line goes
    /// in; a click puts the caret; `Return` goes nowhere; `Escape` leaves
    /// it; a new page forgets it.
    #[test]
    fn a_focused_text_field_is_edited_in_place() {
        use td_page::controls::State;
        let page = "<title>T</title><p><input id=q value=ab> \
                    <input id=p type=password value=pw> <input id=r readonly value=ro> \
                    <input id=m maxlength=3> <a href=/x>x</a> \
                    <input id=w value=0123456789abcdefghijklmnop style=width:40px>";
        let table = Arc::new(site().page("https://example.org/t", "text/html", page));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/t");
        let [q, p, r, m] = ["q", "p", "r", "m"].map(|id| by_id(&app, id));
        let value = |app: &App, node| app.current.forms.typed(node).map(str::to_string);
        // Focused by Tab, its caret at its end.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(q));
        let editing = |app: &App, node| app.current.forms.editing(node);
        assert_eq!(editing(&app, q).map(|e| e.caret), Some(2));
        for chord in ["c", "Left", "Left", "X", "/", "space"] {
            key(&mut app, chord);
        }
        assert_eq!(value(&app, q).as_deref(), Some("aX/ bc"));
        assert_eq!(app.focus, Focus::Page, "`/` typed, find not opened");
        key(&mut app, "Backspace");
        assert_eq!(value(&app, q).as_deref(), Some("aX/bc"));
        // Selected and replaced; the window paints it with its caret.
        key(&mut app, "C-a");
        assert_eq!(
            editing(&app, q).map(|e| (e.anchor, e.caret)),
            Some((Some(0), 5))
        );
        for chord in ["h", "i"] {
            key(&mut app, chord);
        }
        assert_eq!(value(&app, q).as_deref(), Some("hi"));
        let text = framed_text(&mut app);
        assert!(text.contains("hi") && !text.contains("ab"), "{text}");
        // `Return` goes nowhere.
        let asked = table.urls().len();
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(table.urls().len(), asked);
        // A password: bullets, shown by Ctrl+Shift+H, never copied.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(p));
        let text = framed_text(&mut app);
        assert!(text.contains("••") && !text.contains("pw"), "{text}");
        key(&mut app, "C-S-h");
        assert_eq!(editing(&app, p).map(|e| e.shown), Some(true));
        let text = framed_text(&mut app);
        assert!(text.contains("pw"), "{text}");
        // Shown, still never copied nor cut.
        key(&mut app, "C-a");
        let mut board = Board::default();
        for chord in ["C-c", "C-x"] {
            app.input(
                Input::Key {
                    chord,
                    repeat: false,
                },
                &mut board,
            );
            assert!(board.copies.is_empty(), "{chord}");
            assert_eq!(app.status_text(), "not copied: a password does not copy");
        }
        assert_eq!(app.current.forms.typed(p), None, "not cut");
        // Shown, it is masked again once the focus leaves and returns,
        // by Tab or by the address row taking the keys.
        key(&mut app, "S-Tab");
        key(&mut app, "Tab");
        assert_eq!(editing(&app, p).map(|e| e.shown), Some(false));
        key(&mut app, "C-S-h");
        key(&mut app, "C-l");
        assert_eq!(
            editing(&app, p),
            None,
            "no field edited from the address row"
        );
        key(&mut app, "Escape");
        assert_eq!(app.focused(), Some(p));
        assert_eq!(editing(&app, p).map(|e| e.shown), Some(false));
        // Read-only: moves, takes nothing.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(r));
        for chord in ["Left", "x", "Backspace", "C-v"] {
            key(&mut app, chord);
        }
        assert_eq!(value(&app, r), None);
        assert_eq!(editing(&app, r).map(|e| e.caret), Some(1));
        app.input(Input::Paste("pasted"), &mut board);
        assert_eq!(value(&app, r), None);
        // `maxlength=3`: four typed, three kept; a paste cut to the room.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(m));
        for chord in ["a", "b", "c", "d"] {
            key(&mut app, chord);
        }
        assert_eq!(value(&app, m).as_deref(), Some("abc"));
        key(&mut app, "Backspace");
        app.input(Input::Paste("xyz\nnext"), &mut board);
        assert_eq!(value(&app, m).as_deref(), Some("abx"));
        // A click at the field's start puts the caret there.
        let at = on_control(&app, q);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(app.focused(), Some(q));
        assert_eq!(editing(&app, q).map(|e| e.caret), Some(0));
        key(&mut app, "!");
        assert_eq!(value(&app, q).as_deref(), Some("!hi"));
        // A field overflowing and not being edited is painted from its
        // start: a click there puts the caret at its start, not as though
        // it were scrolled to its end.
        let w = by_id(&app, "w");
        let at = on_control(&app, w);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(app.focused(), Some(w));
        assert_eq!(editing(&app, w).map(|e| e.caret), Some(0));
        // Escape leaves it, no caret held.
        key(&mut app, "Escape");
        assert_eq!(app.focused(), None);
        assert_eq!(editing(&app, w), None);
        assert_eq!(value(&app, q).as_deref(), Some("!hi"), "its text kept");
        // A new page forgets it.
        typed(&mut app, "example.org/t");
        assert_eq!(value(&app, q), None);
    }

    /// A focused text area is edited in place: its caret at its end;
    /// `Up` and `Down` move by its lines, `Home` and `End` within one,
    /// `Ctrl+Home` and `Ctrl+End` to its ends; `Return` breaks a line and
    /// submits nothing; a paste keeps its lines, a CR LF one break; it is
    /// painted from the line that keeps its caret in sight; a click finds
    /// the line under it as painted; `maxlength` counts a break; and it
    /// is sent as the person left it, its breaks CR LF.
    #[test]
    fn a_focused_text_area_is_edited_in_place() {
        let page = "<title>T</title><form action=/s>\
                    <textarea id=a name=a rows=2>one\ntwo</textarea>\
                    <textarea id=m name=m maxlength=3></textarea>\
                    <input type=submit id=go></form><textarea id=b></textarea>\
                    <textarea id=r type=range readonly>locked</textarea>\
                    <textarea id=n type=number maxlength=1></textarea>";
        let sent = "https://example.org/s?a=one%0D%0Ax%0D%0Atwo%0D%0Athree&m=a%0D%0Ab";
        let table = Arc::new(
            site()
                .page("https://example.org/t", "text/html", page)
                .page(sent, "text/html", "<title>S</title>"),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/t");
        let [a, m] = ["a", "m"].map(|id| by_id(&app, id));
        let value = |app: &App, node| app.current.forms.typed(node).map(str::to_string);
        let caret = |app: &App| app.current.forms.editing(a).map(|e| e.caret);
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(a));
        assert_eq!(caret(&app), Some(7));
        key(&mut app, "Up");
        assert_eq!(caret(&app), Some(3), "one's end, its column kept");
        let asked = table.urls().len();
        key(&mut app, "Return");
        key(&mut app, "x");
        settle(&mut app);
        assert_eq!(table.urls().len(), asked, "nothing submitted");
        assert_eq!(value(&app, a).as_deref(), Some("one\nx\ntwo"));
        for (chord, at) in [
            ("C-Home", 0),
            ("Down", 4),
            ("End", 5),
            ("Down", 7),
            ("Home", 6),
            ("C-End", 9),
            ("Up", 5),
        ] {
            key(&mut app, chord);
            assert_eq!(caret(&app), Some(at), "{chord}");
        }
        // `Shift+Down` selects to the line below.
        key(&mut app, "S-Down");
        let selected = app.current.forms.editing(a).map(|e| (e.anchor, e.caret));
        assert_eq!(selected, Some((Some(5), 7)));
        key(&mut app, "C-End");
        let mut board = Board::default();
        app.input(Input::Paste("\r\nthree"), &mut board);
        assert_eq!(value(&app, a).as_deref(), Some("one\nx\ntwo\nthree"));
        // Two rows: the caret's line and the one above in sight.
        let text = framed_text(&mut app);
        assert!(
            text.contains("two") && text.contains("three") && !text.contains("one"),
            "{text}"
        );
        // A click at its top: the first line in sight, `two`.
        let at = on_control(&app, a);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(caret(&app), Some(6));
        // `maxlength=3`: a break one of them.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(m));
        for chord in ["a", "Return", "b", "c"] {
            key(&mut app, chord);
        }
        assert_eq!(value(&app, m).as_deref(), Some("a\nb"));
        // Past a field's 4 KiB, all of `MAX_AREA` kept.
        let b = by_id(&app, "b");
        let at = on_control(&app, b);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        let long = "x".repeat(td_page::controls::MAX_AREA);
        app.input(Input::Paste(&long), &mut board);
        assert_eq!(value(&app, b).as_deref(), Some(long.as_str()));
        // A byte short of full: a paste the entry's limit refuses whole
        // keeps what fits, and says it is not whole.
        key(&mut app, "Backspace");
        app.input(Input::Paste("yz"), &mut board);
        let kept = value(&app, b).unwrap();
        assert!(
            kept.ends_with("xy") && kept.len() == long.len(),
            "{}",
            &kept[kept.len() - 4..]
        );
        assert_eq!(app.status_text(), "not pasted whole: the field is full");
        // A text area has no `type`: `readonly` and `maxlength` hold
        // whatever its markup says.
        for (id, typed) in [("r", None), ("n", Some("a"))] {
            let node = by_id(&app, id);
            let at = on_control(&app, node);
            app.mouse(PointerPhase::Press, at, false);
            app.mouse(PointerPhase::Release, at, false);
            assert_eq!(app.focused(), Some(node));
            for chord in ["a", "b"] {
                key(&mut app, chord);
            }
            assert_eq!(value(&app, node).as_deref(), typed, "{id}");
        }
        let at = on_control(&app, by_id(&app, "go"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(table.urls().last().map(String::as_str), Some(sent));
        assert_eq!(app.title(), "S - td-web");
    }

    /// A text area's lines wrap at its box, one word a row here: all three
    /// painted in its three rows; `Home`, `End`, `Up` and `Down` move by
    /// the rows, keeping the caret's place across (a wrapped row's end
    /// before its space), `Shift` selecting; a click on the second row
    /// finds it; `wrap=off` keeps the line whole and `Home` at its start.
    #[test]
    fn a_text_areas_lines_wrap_and_its_keys_move_by_rows() {
        let page = "<title>T</title>\
                    <textarea id=a rows=3 style=width:60px>aaaaaa bbbbbb cccccc</textarea>\
                    <textarea id=o rows=3 wrap=off style=width:60px>aaaaaa bbbbbb</textarea>\
                    <textarea id=k rows=3 style=display:block;width:60px>aaaaaa bbbbbb cccccc\
                    </textarea>";
        let table = Arc::new(site().page("https://example.org/t", "text/html", page));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/t");
        let [a, o] = ["a", "o"].map(|id| by_id(&app, id));
        let editing =
            |app: &App, node| app.current.forms.editing(node).map(|e| (e.anchor, e.caret));
        let text = framed_text(&mut app);
        for word in ["aaaaaa", "bbbbbb", "cccccc"] {
            assert!(text.contains(word), "{word} in {text}");
        }
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(a));
        assert_eq!(editing(&app, a), Some((None, 20)));
        for (chord, at) in [
            ("Home", 14),
            ("Up", 7),
            ("End", 13),
            ("Down", 20),
            ("Up", 13),
            ("Up", 6),
            ("Up", 0),
        ] {
            key(&mut app, chord);
            assert_eq!(editing(&app, a).map(|e| e.1), Some(at), "{chord}");
        }
        key(&mut app, "C-End");
        key(&mut app, "S-Up");
        assert_eq!(editing(&app, a), Some((Some(20), 13)));
        // A click 2 px into the box's left on its second row.
        let (x, y) = on_control(&app, a);
        let row = (16.0 * app.pane().scale as f64) as i64;
        app.mouse(PointerPhase::Press, (x, y + row), false);
        app.mouse(PointerPhase::Release, (x, y + row), false);
        assert_eq!(editing(&app, a), Some((None, 7)));
        // Not wrapped: one row, its `Home` the line's start.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(o));
        key(&mut app, "Home");
        assert_eq!(editing(&app, o), Some((None, 0)));
        // A block-level one's box is found as an inline one's.
        key(&mut app, "Tab");
        let k = by_id(&app, "k");
        assert_eq!(app.focused(), Some(k));
        key(&mut app, "Home");
        assert_eq!(editing(&app, k), Some((None, 14)));
    }

    /// The encoding row (Ctrl+Shift+E): a label names the encoding the
    /// page is fetched again and decoded in, over its own; a reload and
    /// its history entry keep it; a label no encoding has is refused, the
    /// row kept; an empty row returns the page to its own; a page gone to
    /// afresh is decoded by its own.
    #[test]
    fn the_encoding_row_decodes_the_page_as_the_person_says() {
        let page = b"<title>J</title><p>\x93\xfa\x96{";
        let table = Arc::new(
            site()
                .reply(
                    "https://example.org/j",
                    200,
                    &[("content-type", "text/html")],
                    page,
                )
                .page("https://example.org/k", "text/html", "<title>K</title><p>k"),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/j");
        let misread = page_text(&app);
        assert_eq!(misread, "“ú–{", "read as windows-1252");
        let mut board = Board::default();
        let choose = |app: &mut App, board: &mut Board, label: &str| {
            key(app, "C-S-e");
            assert_eq!(app.focus, Focus::Encoding);
            key(app, "C-a");
            key(app, "Delete");
            if !label.is_empty() {
                app.input(Input::Paste(label), board);
            }
            key(app, "Return");
            settle(app);
        };
        choose(&mut app, &mut board, "shift_jis");
        assert_eq!(page_text(&app), "日本");
        assert!(
            app.status_text().contains("Shift_JIS"),
            "{}",
            app.status_text()
        );
        // A reload keeps it, and so does its history entry.
        key(&mut app, "C-r");
        settle(&mut app);
        assert_eq!(page_text(&app), "日本");
        typed(&mut app, "example.org/k");
        key(&mut app, "M-Left");
        settle(&mut app);
        assert_eq!(page_text(&app), "日本", "gone back to in it");
        // The row opens on the choice; a label no encoding has is refused.
        key(&mut app, "C-S-e");
        assert_eq!(app.encodings.text(), "Shift_JIS");
        key(&mut app, "Escape");
        let asked = table.urls().len();
        key(&mut app, "C-S-e");
        app.input(Input::Paste("nonesuch"), &mut board);
        key(&mut app, "Return");
        assert_eq!(app.focus, Focus::Encoding, "the row kept");
        assert!(app.status_text().starts_with("no encoding has that name"));
        assert_eq!(table.urls().len(), asked, "nothing fetched");
        key(&mut app, "Escape");
        // Empty: the page's own again.
        choose(&mut app, &mut board, "");
        assert_eq!(page_text(&app), misread);
        choose(&mut app, &mut board, "sjis");
        assert_eq!(page_text(&app), "日本");
        // Gone to afresh, by its own.
        typed(&mut app, "example.org/j");
        assert_eq!(page_text(&app), misread);
        // A form's answer: asked first, then sent again and decoded in
        // the choice; a resend declined leaves the choice standing.
        let form = "<form method=post action=/p><input name=x id=x></form>";
        let table = Arc::new(
            site()
                .page("https://example.org/f", "text/html", form)
                .reply(
                    "POST https://example.org/p",
                    200,
                    &[("content-type", "text/html")],
                    page,
                ),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        key(&mut app, "Tab");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(page_text(&app), misread);
        let posts = table.posts.lock().unwrap().len();
        choose(&mut app, &mut board, "shift_jis");
        assert_eq!(app.status_text(), RESEND_PROMPT);
        assert_eq!(table.posts.lock().unwrap().len(), posts, "asked first");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(page_text(&app), "日本");
        assert_eq!(table.posts.lock().unwrap().len(), posts + 1);
        choose(&mut app, &mut board, "euc-jp");
        key(&mut app, "x");
        assert_eq!(page_text(&app), "日本", "not sent again");
        key(&mut app, "C-S-e");
        assert_eq!(app.encodings.text(), "EUC-JP", "the choice stands");
        // With no page, nothing to decode again.
        let mut blank = app_over(table);
        key(&mut blank, "C-S-e");
        blank.input(Input::Paste("utf-8"), &mut board);
        key(&mut blank, "Return");
        assert_eq!(blank.status_text(), "no page to decode again");
    }

    /// A text field's rules as HTML's: `maxlength` read by its integer
    /// rules ("3px" is 3), counted in UTF-16 code units, a selection
    /// counted as replaced, and not a number's; the page's own moves a
    /// single line's; an empty paste still replaces the selection; a
    /// click on nothing focusable leaves the field, a shown password
    /// masked again; and the page given the keys without an input (a
    /// link from outside, the control seam) has the field's editor
    /// ready for the next key.
    #[test]
    fn a_text_fields_rules_follow_html() {
        use td_page::controls::State;
        let page = "<title>R</title><p><input id=m maxlength=3px> \
                    <input id=u maxlength=4> <input id=n type=number maxlength=1> \
                    <input id=p type=password value=pw> <input id=q value=abcd>\
                    <p>blank text here<p><input id=z> <input id=g type=range readonly>";
        let table = Arc::new(site().page("https://example.org/r", "text/html", page));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/r");
        let [m, u, n, p, q] = ["m", "u", "n", "p", "q"].map(|id| by_id(&app, id));
        let value = |app: &App, node| app.current.forms.typed(node).map(str::to_string);
        let editing = |app: &App, node| app.current.forms.editing(node);
        // "3px": three; a selection's scalar replaced, not refused.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(m));
        for chord in ["a", "b", "c", "d", "S-Left", "x"] {
            key(&mut app, chord);
        }
        assert_eq!(value(&app, m).as_deref(), Some("abx"));
        // UTF-16 code units: two of the astral faces fill four.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(u));
        for _ in 0..3 {
            key(&mut app, "😀");
        }
        assert_eq!(value(&app, u).as_deref(), Some("😀😀"));
        // One unit left: a letter fits, an astral face does not.
        for chord in ["Backspace", "a", "😀"] {
            key(&mut app, chord);
        }
        assert_eq!(value(&app, u).as_deref(), Some("😀a"));
        // A number's `maxlength` is not its.
        key(&mut app, "Tab");
        for chord in ["1", "2", "3"] {
            key(&mut app, chord);
        }
        assert_eq!(value(&app, n).as_deref(), Some("123"));
        // The page's moves, a single line's; an empty paste over the
        // selection empties it.
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(q));
        let y = app.current.view.y;
        key(&mut app, "C-Home");
        assert_eq!(editing(&app, q).map(|e| e.caret), Some(0));
        key(&mut app, "S-Down");
        assert_eq!(
            editing(&app, q).map(|e| (e.anchor, e.caret)),
            Some((Some(0), 4))
        );
        assert_eq!(app.focused(), Some(q), "the page's selection not made");
        key(&mut app, "C-End");
        key(&mut app, "S-Up");
        assert_eq!(
            editing(&app, q).map(|e| (e.anchor, e.caret)),
            Some((Some(4), 0))
        );
        assert_eq!(app.current.view.y, y);
        let mut board = Board::default();
        app.input(Input::Paste("\nnext line"), &mut board);
        assert_eq!(value(&app, q).as_deref(), Some(""));
        // A shown password left by a click on the page's text: no field
        // edited, masked again when it is focused again.
        key(&mut app, "S-Tab");
        assert_eq!(app.focused(), Some(p));
        key(&mut app, "C-S-h");
        let line = laid(&app)
            .lines()
            .iter()
            .position(|line| line.replaced.is_empty())
            .unwrap();
        let at = point(&app, line, 2);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(app.focused(), None);
        assert_eq!(editing(&app, p), None);
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(p));
        assert_eq!(editing(&app, p).map(|e| e.shown), Some(false));
        // The address row takes the keys, then the page has them back
        // with no input (as a link from outside gives them): the next
        // key is the field's, `/` its text, find not opened.
        key(&mut app, "C-l");
        app.focus = Focus::Page;
        key(&mut app, "/");
        assert_eq!(app.focus, Focus::Page);
        assert_eq!(value(&app, p).as_deref(), Some("pw/"));
        // A paste past the field's 4 KiB says it was cut; a read-only
        // range is no read-only field.
        let z = by_id(&app, "z");
        let at = on_control(&app, z);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(app.focused(), Some(z));
        app.input(Input::Paste(&"a".repeat(5000)), &mut board);
        assert_eq!(app.status_text(), "not pasted whole: the field is full");
        assert_eq!(
            value(&app, z).map(|v| v.len()),
            Some(td_page::controls::MAX_FIELD)
        );
        key(&mut app, "Tab");
        let g = by_id(&app, "g");
        assert_eq!(app.focused(), Some(g));
        key(&mut app, "5");
        assert_eq!(value(&app, g).as_deref(), Some("5"));
    }

    /// One answer of `Chooser`'s, in turn.
    enum Answer {
        Files(Vec<(&'static str, Vec<u8>)>),
        Cancel,
        Refuse(&'static str),
        /// Waits, whatever its page does, until released, then cancels.
        Hold(&'static AtomicBool),
        /// Waits until the page that asked is let go, then cancels.
        WaitGone,
    }

    /// A file chooser answering in turn from its list, recording what
    /// each choice asked and whether a waiting one saw its page go.
    #[derive(Default)]
    struct Chooser {
        answers: Mutex<Vec<Answer>>,
        asked: Mutex<Vec<(bool, String, usize)>>,
        saw_gone: AtomicBool,
    }

    impl Chooser {
        /// One for a window's life: a test's, leaked as the window's own
        /// is static.
        fn answering(answers: Vec<Answer>) -> &'static Self {
            Box::leak(Box::new(Self {
                answers: Mutex::new(answers),
                ..Self::default()
            }))
        }
    }

    impl Picker for Chooser {
        fn pick(&self, ask: &pick::Ask, budget: &Budget, gone: &AtomicBool) -> Picked {
            self.asked
                .lock()
                .unwrap()
                .push((ask.multiple, ask.site.to_string(), ask.room));
            match self.answers.lock().unwrap().remove(0) {
                Answer::Files(list) => {
                    let mut files = crate::files::Files::new(budget).unwrap();
                    for (name, bytes) in list {
                        files
                            .add(budget, name, bytes.len(), ask.room)
                            .unwrap()
                            .copy_from_slice(&bytes);
                    }
                    Picked::Chosen(files)
                }
                Answer::Cancel => Picked::Cancelled,
                Answer::Refuse(why) => Picked::Refused(why),
                Answer::Hold(released) => {
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while !released.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Picked::Cancelled
                }
                Answer::WaitGone => {
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while !gone.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    self.saw_gone
                        .store(gone.load(Ordering::SeqCst), Ordering::SeqCst);
                    Picked::Cancelled
                }
            }
        }
    }

    /// `Ctrl+D` keeps the page and lets it go; `Ctrl+Shift+D` files it;
    /// `Ctrl+Shift+O` lists the bookmarks by folder; `Ctrl+Shift+X`
    /// exports them into Downloads and `Ctrl+Shift+I` imports a file
    /// through the chooser, passing over what is kept already. A window
    /// started private refuses.
    #[test]
    fn bookmarks_are_kept_filed_listed_exported_and_imported() {
        let dir = td_fs::TempDir::new("td-web-bookmarks").unwrap();
        let temp = home();
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        app.home = Some(temp.to_path_buf());
        typed(&mut app, "example.org/");
        key(&mut app, "C-d");
        assert_eq!(
            app.status_text(),
            "bookmarked; Ctrl+Shift+D files it in a folder"
        );
        key(&mut app, "C-d");
        assert_eq!(app.status_text(), "the bookmark is let go");
        key(&mut app, "C-S-d");
        assert_eq!(app.focus, Focus::Folder);
        for c in "Work".chars() {
            key(&mut app, &c.to_string());
        }
        key(&mut app, "Return");
        assert_eq!(app.status_text(), "the bookmark is in Work");
        // A folder name holding a bidi control is not kept, nor named.
        key(&mut app, "C-S-d");
        let _ = app.folders.set_text("x\u{202E}y");
        key(&mut app, "Return");
        assert_eq!(app.status_text(), "the bookmark is in no folder");
        key(&mut app, "C-S-d");
        for c in "Work".chars() {
            key(&mut app, &c.to_string());
        }
        key(&mut app, "Return");
        // Ctrl+D with the folder row open lets the bookmark go and closes
        // the row, so no Enter after files what is gone.
        typed(&mut app, "example.org/next");
        key(&mut app, "C-S-d");
        assert_eq!(app.focus, Focus::Folder);
        key(&mut app, "C-d");
        assert_eq!(app.status_text(), "the bookmark is let go");
        assert_eq!(app.focus, Focus::Page);
        assert!(app.filing.is_none());
        key(&mut app, "Return");
        assert!(!app.status_text().starts_with("the bookmark is not filed"));
        key(&mut app, "C-d");
        key(&mut app, "C-S-o");
        settle(&mut app);
        assert_eq!(app.title, "Bookmarks - td-web");
        let text = page_text(&app);
        let unfiled = text.find("No folder").unwrap();
        let work = text.find("Work").unwrap();
        let home_at = text.find("Home").unwrap();
        assert!(unfiled < work && work < home_at, "{text}");
        key(&mut app, "C-S-x");
        assert_eq!(
            app.status_text(),
            "exported the bookmarks into Downloads as bookmarks.html"
        );
        let exported = std::fs::read(temp.join("Downloads/bookmarks.html")).unwrap();
        let exported = String::from_utf8(exported).unwrap();
        assert!(exported.starts_with("<!DOCTYPE NETSCAPE-Bookmark-file-1>"));
        assert!(exported.contains("<DT><H3>Work</H3>"), "{exported}");
        let file = b"<DL><p><DT><H3>Elsewhere</H3><DL><p>\
            <DT><A HREF=\"https://elsewhere.example/\">E</A>\
            <DT><A HREF=\"https://example.org/\">Home again</A></DL><p></DL>"
            .to_vec();
        app.picker = Chooser::answering(vec![Answer::Files(vec![("bookmarks.html", file)])]);
        key(&mut app, "C-S-i");
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.importing.is_some() && Instant::now() < deadline {
            app.poll(0);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.status_text(), "imported 1 bookmark, 1 passed over");
        let Ok(profile) = &app.profile else {
            panic!("no profile");
        };
        assert!(bookmarks::find(profile, "https://elsewhere.example/").is_some());
        let mut started = app_over(Arc::new(cookie_sites()));
        started.private = true;
        started.keep_profile(Err(Unkept::Private));
        typed(&mut started, "example.org/");
        key(&mut started, "C-d");
        assert_eq!(
            started.status_text(),
            "a window started private keeps no bookmarks"
        );
        temp.cleanup().unwrap();
    }

    /// Waits for the chooser's answer and takes it.
    fn picked(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            app.poll(0);
            if app.current.picking.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the chooser did not answer");
    }

    /// A file input pressed, by `Space`, `Enter` or a click, asks the
    /// chooser, the page not scrolled; a refusal says why and changes
    /// nothing. A `multipart/form-data` form is POSTed as one, its file
    /// input with no file a part of no file, and sent again as it was,
    /// its type with it.
    #[test]
    fn a_multipart_form_is_posted_as_one_and_a_file_input_asks_the_chooser() {
        let form = "<title>M</title><form method=post enctype=multipart/form-data action=/p>\
                    <input name=x id=x><input type=file name=up id=up>\
                    <input type=submit id=go></form><div style=height:3000px></div>";
        let table = Arc::new(
            site()
                .page("https://example.org/m", "text/html", form)
                .page(
                    "POST https://example.org/p",
                    "text/html",
                    "<title>P</title>",
                ),
        );
        let mut app = app_over(table.clone());
        let chooser = Chooser::answering(vec![
            Answer::Refuse("refused for the test"),
            Answer::Cancel,
            Answer::Refuse("refused again"),
        ]);
        app.picker = chooser;
        typed(&mut app, "example.org/m");
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(by_id(&app, "x")));
        key(&mut app, "h");
        key(&mut app, "i");
        key(&mut app, "Tab");
        let up = by_id(&app, "up");
        assert_eq!(app.focused(), Some(up));
        for (chord, says) in [
            ("space", "refused for the test"),
            ("Return", "choosing files in td-portal's file chooser"),
        ] {
            key(&mut app, chord);
            assert_eq!(app.current.view.y, 0, "{chord}: not scrolled");
            picked(&mut app);
            if chord == "Return" {
                // A cancel says nothing and leaves the status as it was.
                assert_ne!(app.status_text(), says);
            } else {
                assert_eq!(app.status_text(), says, "{chord}");
            }
            assert!(table.posts.lock().unwrap().is_empty(), "{chord}: not sent");
        }
        let at = on_control(&app, up);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        picked(&mut app);
        assert_eq!(app.status_text(), "refused again", "a click");
        assert_eq!(chooser.asked.lock().unwrap().len(), 3);
        assert!(app.current.forms.file(up, 0).is_none(), "nothing changed");
        key(&mut app, "Tab");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "P - td-web");
        let types = table.posted_types.lock().unwrap().clone();
        let boundary = types[0]
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap()
            .to_string();
        assert!(boundary.starts_with("td-web-form-"), "{boundary}");
        let posts = || table.posts.lock().unwrap().clone();
        let want = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\nhi\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"up\"; filename=\"\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n\r\n--{boundary}--\r\n"
        );
        assert_eq!(
            posts(),
            [(
                "https://example.org/p".to_string(),
                want.clone().into_bytes()
            )]
        );
        // Sent again, asked first, as it was: its body and its type.
        key(&mut app, "C-r");
        assert!(app.prompted());
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(posts().len(), 2);
        assert_eq!(posts()[1].1, want.into_bytes());
        assert_eq!(table.posted_types.lock().unwrap()[1], types[0]);
    }

    /// Files chosen are held for their input, asked with its `multiple`,
    /// the page's host and the room the page's other inputs leave, never
    /// its `accept` (the one below spells a phrase, and reaches no ask);
    /// shown by name; sent as multipart parts with their bytes and types;
    /// and the
    /// answer's body, holding them, is not kept: a reload says to choose
    /// them again and sends nothing. A choice out when its page is let go
    /// is told so, its answer dropped.
    #[test]
    fn chosen_files_are_held_sent_once_and_not_kept() {
        static HELD: AtomicBool = AtomicBool::new(false);
        let form = "<title>F</title><form method=post enctype=multipart/form-data action=/p>\
                    <input type=file name=up id=up multiple accept='text/your-bank-needs,.Enter,.your,.PIN'>\
                    <input type=file name=one id=one>\
                    <input type=submit id=go></form>";
        let table = Arc::new(
            site()
                .page("https://example.org/f", "text/html", form)
                .page(
                    "POST https://example.org/p",
                    "text/html",
                    "<title>P</title>",
                ),
        );
        let mut app = app_over(table.clone());
        let chooser = Chooser::answering(vec![
            Answer::Files(vec![("a.txt", b"hello".to_vec()), ("b.png", vec![0, 1])]),
            Answer::Files(vec![("c.bin", vec![9; 3])]),
            Answer::WaitGone,
            Answer::WaitGone,
            Answer::Hold(&HELD),
            Answer::Cancel,
            Answer::WaitGone,
        ]);
        app.picker = chooser;
        typed(&mut app, "example.org/f");
        key(&mut app, "Tab");
        let (up, one) = (by_id(&app, "up"), by_id(&app, "one"));
        key(&mut app, "space");
        picked(&mut app);
        let held = |app: &App, node, index| {
            app.current
                .forms
                .file(node, index)
                .map(|f| (f.name.to_string(), f.media.to_string(), f.bytes.to_vec()))
        };
        assert_eq!(
            held(&app, up, 1),
            Some(("b.png".into(), "image/png".into(), vec![0, 1]))
        );
        assert_eq!(
            td_page::controls::file_choice(&app.current.forms, up).map(|c| c.count),
            Some(2)
        );
        key(&mut app, "Tab");
        key(&mut app, "space");
        picked(&mut app);
        assert_eq!(held(&app, one, 0).map(|f| f.0), Some("c.bin".into()));
        {
            let asked = chooser.asked.lock().unwrap();
            assert_eq!(
                asked[0],
                (true, "example.org".into(), crate::files::MAX_FILES)
            );
            assert_eq!(
                asked[1],
                (false, "example.org".into(), crate::files::MAX_FILES - 7)
            );
        }
        key(&mut app, "Tab");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "P - td-web");
        let posts = table.posts.lock().unwrap().clone();
        let body = String::from_utf8_lossy(&posts[0].1).into_owned();
        for part in [
            "name=\"up\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nhello\r\n",
            "name=\"up\"; filename=\"b.png\"\r\nContent-Type: image/png\r\n\r\n\u{0}\u{1}\r\n",
            "name=\"one\"; filename=\"c.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n\t\t\t\r\n",
        ] {
            assert!(body.contains(part), "{part:?} in {body:?}");
        }
        // Not kept: no reload prompt, nothing sent, the reason said.
        assert!(app.current.posted.as_ref().unwrap().body.is_none());
        key(&mut app, "C-r");
        assert!(!app.prompted());
        assert_eq!(app.status_text(), FILES_NOT_KEPT);
        // Its tab left and shown again: never fetched, no prompt, its page
        // kept or, with none kept, its paper; their reload says so too.
        let from = table.urls().len();
        key(&mut app, "C-t");
        key(&mut app, "C-1");
        assert!(!app.prompted() && app.loading.is_none());
        assert_eq!(app.title(), "P - td-web", "kept");
        key(&mut app, "C-r");
        assert_eq!(app.status_text(), FILES_NOT_KEPT);
        app.keep_reserve = usize::MAX;
        key(&mut app, "C-2");
        key(&mut app, "C-1");
        assert!(!app.prompted() && app.loading.is_none());
        assert_eq!(app.status_text(), FILES_NOT_KEPT);
        key(&mut app, "Return");
        key(&mut app, "C-r");
        assert_eq!(app.status_text(), FILES_NOT_KEPT);
        assert_eq!(asked_since(&table, from), Vec::<String>::new());
        assert_eq!(table.posts.lock().unwrap().len(), 1);
        key(&mut app, "C-2");
        key(&mut app, "C-w");
        assert_eq!(app.tabs.len(), 1);
        key(&mut app, "Return");
        assert_eq!(table.posts.lock().unwrap().len(), 1);
        app.keep_reserve = KEEP_RESERVE;
        // History past the answer stays reachable both ways: a step to it
        // shows td-web's own page in its place, sends nothing, and the
        // next step goes on.
        typed(&mut app, "example.org/a");
        let at = |app: &App| app.current.doc.url.as_ref().map(Url::text);
        // Stepped to from a reader view, which gives its page back first.
        key(&mut app, "C-M-r");
        settle(&mut app);
        assert!(app.reading.is_some());
        key(&mut app, "M-Left");
        settle(&mut app);
        assert!(app.reading.is_none(), "the reader view left");
        assert_eq!(at(&app).as_deref(), Some("https://example.org/p"));
        assert_eq!(app.status_text(), FILES_NOT_KEPT);
        key(&mut app, "M-Left");
        settle(&mut app);
        assert_eq!(app.title(), "F - td-web");
        key(&mut app, "M-Right");
        settle(&mut app);
        assert_eq!(at(&app).as_deref(), Some("https://example.org/p"));
        assert_eq!(app.status_text(), FILES_NOT_KEPT);
        key(&mut app, "M-Right");
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web");
        key(&mut app, "M-Left");
        key(&mut app, "C-r");
        assert_eq!(app.status_text(), FILES_NOT_KEPT, "its reload too");
        assert_eq!(table.posts.lock().unwrap().len(), 1);
        // A choice out as its page is let go: told, its answer dropped.
        typed(&mut app, "example.org/f");
        key(&mut app, "Tab");
        key(&mut app, "space");
        assert!(app.current.picking.is_some());
        typed(&mut app, "example.org/b");
        let told = |chooser: &Chooser| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !chooser.saw_gone.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            chooser.saw_gone.swap(false, Ordering::SeqCst)
        };
        assert!(told(chooser));
        // A chooser that never answers: `Escape` lets the choice go.
        typed(&mut app, "example.org/f");
        key(&mut app, "Tab");
        key(&mut app, "space");
        assert!(app.current.picking.is_some());
        key(&mut app, "Escape");
        assert!(app.current.picking.is_none());
        assert!(told(chooser));
        assert_eq!(app.status_text(), "the choice of files is let go");
        // A choice let go whose thread still waits (on a stalled bus):
        // no other starts until it ends.
        key(&mut app, "space");
        assert!(app.current.picking.is_some());
        let deadline = Instant::now() + Duration::from_secs(20);
        while chooser.asked.lock().unwrap().len() < 5 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        key(&mut app, "Escape");
        key(&mut app, "space");
        assert!(app.current.picking.is_none());
        assert_eq!(app.status_text(), STILL_ENDING);
        assert_eq!(chooser.asked.lock().unwrap().len(), 5, "not asked again");
        HELD.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.choosers.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        key(&mut app, "space");
        picked(&mut app);
        assert_eq!(
            chooser.asked.lock().unwrap().len(),
            6,
            "asked once it ended"
        );
        // A choice out as its tab is left: told, its page kept without it.
        key(&mut app, "space");
        assert!(app.current.picking.is_some());
        key(&mut app, "C-t");
        assert_eq!(kept(&mut app), [true]);
        let parked = app.tabs.parked_mut().next().unwrap();
        assert!(parked.kept.as_ref().unwrap().page.picking.is_none());
        assert!(told(chooser));
    }

    /// A tab left while its form's chosen files are sent keeps no body
    /// for them: shown again, or closed and opened again, it asks nothing
    /// and sends nothing, its address shown and the status row saying the
    /// files are to be chosen again.
    #[test]
    fn a_tab_left_while_its_files_are_sent_keeps_no_body() {
        let form = "<title>F</title><form method=post enctype=multipart/form-data action=/p>\
                    <input type=file name=up id=up><input type=submit id=go></form>";
        let table = Arc::new(
            site()
                .page("https://example.org/f", "text/html", form)
                .page(
                    "POST https://example.org/p",
                    "text/html",
                    "<title>P</title>",
                ),
        );
        let mut app = app_over(table.clone());
        app.picker = Chooser::answering(vec![
            Answer::Files(vec![("a.txt", b"hi".to_vec())]),
            Answer::WaitGone,
        ]);
        typed(&mut app, "example.org/f");
        key(&mut app, "Tab");
        key(&mut app, "space");
        picked(&mut app);
        key(&mut app, "Tab");
        key(&mut app, "Return");
        assert!(app.loading.is_some(), "the files sent");
        key(&mut app, "C-t");
        idle(&app);
        let posts = || table.posts.lock().unwrap().len();
        let sent = posts();
        assert!(sent <= 1);
        let from = table.urls().len();
        for shown in ["C-1", "C-S-t"] {
            key(&mut app, shown);
            assert!(!app.prompted() && app.loading.is_none(), "{shown}");
            assert_eq!(app.status_text(), FILES_NOT_KEPT);
            assert_eq!(app.address.text(), "https://example.org/p");
            assert_eq!(app.focus, Focus::Page);
            key(&mut app, "Return");
            key(&mut app, "C-r");
            assert_eq!(app.status_text(), FILES_NOT_KEPT);
            key(&mut app, "Return");
            idle(&app);
            assert_eq!(asked_since(&table, from), Vec::<String>::new(), "{shown}");
            assert_eq!(posts(), sent, "{shown}");
            if shown == "C-1" {
                key(&mut app, "C-w");
                assert_eq!(app.tabs.len(), 1);
            }
        }
        // A choice of files out: no reader view, which would hide it.
        typed(&mut app, "example.org/f");
        key(&mut app, "Tab");
        key(&mut app, "space");
        assert!(app.current.picking.is_some());
        key(&mut app, "C-M-r");
        assert!(app.loading.is_none() && app.reading.is_none());
        assert_eq!(
            app.status_text(),
            "no reader view while files are chosen; Escape lets the choice go"
        );
        key(&mut app, "Escape");
        assert!(app.current.picking.is_none());
    }

    /// A POST is sent again only as it was first sent: a cross-site one,
    /// reloaded with `Enter`, still sends the other site's `None` cookie
    /// alone; a reload asked from the address row gives the page the keys,
    /// so the prompt it shows is the one `Enter` answers; and a POST
    /// carrying a password over plain http waits on its prompt.
    #[test]
    fn a_posts_answer_is_sent_again_only_as_first_sent() {
        let form = "<title>F</title><form method=post action=https://bank.example/t>\
                    <input name=to value=x><input type=submit id=go></form>";
        let login = "<title>L</title><form method=post action=/in>\
                     <input type=password name=p id=p><input type=submit></form>";
        let table = Arc::new(
            site()
                .page("https://evil.example/f", "text/html", form)
                .page(
                    "https://evil.example/b",
                    "text/html",
                    "<title>B</title><form method=post action=/bounce>\
                     <input name=to value=y><input type=submit id=bounce></form>",
                )
                .reply(
                    "POST https://evil.example/bounce",
                    307,
                    &[("location", "https://bank.example/t")],
                    b"",
                )
                .reply(
                    "https://bank.example/",
                    200,
                    &[
                        ("content-type", "text/html"),
                        ("set-cookie", "l=1; SameSite=Lax"),
                        ("set-cookie", "n=1; SameSite=None; Secure"),
                    ],
                    b"<title>Bank</title>",
                )
                .reply(
                    "POST https://bank.example/t",
                    200,
                    &[("content-type", "text/html")],
                    b"<title>T</title>",
                )
                .page("http://example.org/l", "text/html", login)
                .reply(
                    "POST http://example.org/in",
                    200,
                    &[("content-type", "text/html")],
                    b"<title>In</title>",
                ),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "bank.example");
        typed(&mut app, "evil.example/f");
        let at = on_control(&app, by_id(&app, "go"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(app.title(), "T - td-web");
        let last_cookie = || table.sent().last().map(|(_, c)| c.clone());
        assert_eq!(
            last_cookie().as_deref(),
            Some("n=1"),
            "cross-site: None alone"
        );
        // Reloaded from the address row: the page takes the keys, and
        // `Enter` sends it again, cross-site still.
        key(&mut app, "C-l");
        key(&mut app, "C-r");
        assert_eq!(app.focus, Focus::Page);
        assert!(app.prompted());
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(table.posts.lock().unwrap().len(), 2);
        assert_eq!(last_cookie().as_deref(), Some("n=1"), "not made same-site");
        // A same-site POST a `307` took to the other site: its answer,
        // reloaded, goes as the hop that answered went, cross-site and
        // asked `public`.
        typed(&mut app, "evil.example/b");
        let at = on_control(&app, by_id(&app, "bounce"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(app.title(), "T - td-web");
        assert_eq!(last_cookie().as_deref(), Some("n=1"));
        key(&mut app, "C-r");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(
            table.posts.lock().unwrap().last().map(|(u, _)| u.clone()),
            Some("https://bank.example/t".to_string()),
            "sent again where it was answered"
        );
        assert_eq!(last_cookie().as_deref(), Some("n=1"), "as it went");
        assert_eq!(
            table.reach().last(),
            Some(&("https://bank.example/t".to_string(), true)),
            "asked public as it went"
        );
        // A POST's password over plain http waits.
        let before = table.posts.lock().unwrap().len();
        typed(&mut app, "http://example.org/l");
        key(&mut app, "Tab");
        for chord in ["p", "w", "Return"] {
            key(&mut app, chord);
        }
        settle(&mut app);
        assert!(app.prompted(), "{}", app.status_text());
        assert_eq!(table.posts.lock().unwrap().len(), before, "not sent yet");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "In - td-web");
        assert_eq!(
            table.posts.lock().unwrap().last().map(|(_, b)| b.clone()),
            Some(b"p=pw".to_vec())
        );
    }

    /// A form's POST a redirect tainted names `null` when its answer is
    /// sent again from history, as it did when first sent: a 307 from
    /// another site back to the form's own cannot pass its origin check
    /// by a reload.
    #[test]
    fn a_tainted_post_names_null_sent_again() {
        let form = "<title>F</title><form method=post action=https://b.example/hop>\
                    <input name=x value=1><input type=submit id=go></form>";
        let table = Arc::new(
            site()
                .page("https://example.org/f", "text/html", form)
                .reply(
                    "POST https://b.example/hop",
                    307,
                    &[("location", "https://example.org/end")],
                    b"",
                )
                .reply(
                    "POST https://example.org/end",
                    200,
                    &[("content-type", "text/html")],
                    b"<title>E</title>",
                ),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        let at = on_control(&app, by_id(&app, "go"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(app.title(), "E - td-web");
        key(&mut app, "C-r");
        assert!(app.prompted());
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "E - td-web");
        assert_eq!(
            table.post_origins.lock().unwrap().as_slice(),
            ["https://example.org", "null", "null"],
            "b's 307 tainted it, and the reload sends it tainted"
        );
    }

    /// A POST form is sent, its answer not saved by fetching it again and
    /// reached again by a reload or a step only once the person says so.
    /// A GET form is sent as a link the page followed: `Enter` in a field
    /// by the form's default button, its typed text urlencoded; a click,
    /// `Space` or `Enter` on a submit button by that button; a password
    /// to a host not this machine's over plain http waits on the
    /// person's `Enter`, any other key or a press not sending it.
    #[test]
    fn a_form_is_sent_by_get_and_by_post() {
        let form = "<title>F</title><form action=/s>\
                    <input name=q id=q value=a><input type=submit name=btn value=Go id=go>\
                    <input type=submit name=btn value=Other id=other></form>\
                    <form method=post action=/p><input name=x id=x><input type=submit id=post></form>";
        let login = "<title>L</title><form action=/in><input type=password name=p id=p>\
                     <input type=submit id=in></form>";
        let table = Arc::new(
            site()
                .page("https://example.org/f", "text/html", form)
                .reply(
                    "POST https://example.org/p",
                    200,
                    &[("content-type", "text/html")],
                    b"<title>P</title>",
                )
                .page(
                    "https://example.org/s?q=ab+c&btn=Go",
                    "text/html",
                    "<title>S</title>",
                )
                .page("http://example.org/l", "text/html", login)
                .page(
                    "http://example.org/in?p=pw",
                    "text/html",
                    "<title>In</title>",
                ),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        // `Enter` in the field: by the default button, the first.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(by_id(&app, "q")));
        for chord in ["b", "space", "c", "Return"] {
            key(&mut app, chord);
        }
        settle(&mut app);
        assert_eq!(app.title(), "S - td-web");
        assert!(table
            .urls()
            .contains(&"https://example.org/s?q=ab+c&btn=Go".to_string()));
        // Back, and a click on the second button: by it.
        key(&mut app, "M-Left");
        settle(&mut app);
        let at = on_control(&app, by_id(&app, "other"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert!(
            table
                .urls()
                .iter()
                .any(|u| u == "https://example.org/s?q=a&btn=Other"),
            "{:?}",
            table.urls()
        );
        // `Space` on the focused first button: by it.
        key(&mut app, "M-Left");
        settle(&mut app);
        let asked = table.urls().len();
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(by_id(&app, "go")));
        key(&mut app, "space");
        settle(&mut app);
        assert_eq!(table.urls().len(), asked + 1);
        assert_eq!(
            table.urls().last().map(String::as_str),
            Some("https://example.org/s?q=a&btn=Go")
        );
        // `Enter` on it: by it.
        key(&mut app, "M-Left");
        settle(&mut app);
        let asked = table.urls().len();
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(by_id(&app, "go")));
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(table.urls().len(), asked + 1);
        // A POST form: sent, its body the entries.
        key(&mut app, "M-Left");
        settle(&mut app);
        let x = by_id(&app, "x");
        app.current
            .forms
            .write(
                app.renderer.budget(),
                x,
                "a b",
                td_page::controls::MAX_FIELD,
            )
            .unwrap();
        let at = on_control(&app, by_id(&app, "post"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(app.title(), "P - td-web");
        let posts = || table.posts.lock().unwrap().clone();
        assert_eq!(
            posts(),
            [("https://example.org/p".to_string(), b"x=a+b".to_vec())]
        );
        // Its answer is not fetched again to save.
        key(&mut app, "C-s");
        assert!(
            app.status_text().contains("form's answer"),
            "{}",
            app.status_text()
        );
        // A reload asks first; another key does not send it again.
        key(&mut app, "C-r");
        assert!(app.prompted());
        key(&mut app, "x");
        settle(&mut app);
        assert_eq!(posts().len(), 1);
        // Away and back: back to it asks first; `Enter` sends it again.
        typed(&mut app, "example.org/f");
        key(&mut app, "M-Left");
        settle(&mut app);
        assert!(app.prompted(), "{}", app.status_text());
        assert_eq!(app.title(), "F - td-web", "not gone back yet");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "P - td-web");
        assert_eq!(posts().len(), 2);
        assert_eq!(posts()[1].1, b"x=a+b", "the same body");
        assert_eq!(
            table.post_origins.lock().unwrap().as_slice(),
            ["https://example.org", "https://example.org"],
            "each names the form's document's origin, sent again too"
        );
        key(&mut app, "M-Left");
        settle(&mut app);
        // A password over plain http waits; another key does not send it;
        // `Enter` does.
        typed(&mut app, "http://example.org/l");
        key(&mut app, "Tab");
        for chord in ["p", "w", "Return"] {
            key(&mut app, chord);
        }
        settle(&mut app);
        let asked = table.urls().len();
        assert!(
            app.status_text().contains("password unencrypted"),
            "{}",
            app.status_text()
        );
        key(&mut app, "x");
        settle(&mut app);
        assert_eq!(table.urls().len(), asked, "not sent");
        assert_eq!(app.status_text(), "the form is not sent");
        assert_eq!(
            app.current.forms.typed(by_id(&app, "p")),
            Some("pw"),
            "the key was the prompt's, not the field's"
        );
        // The `Enter` that raised it, held and repeating, is no answer;
        // hover and the window's focus leave it waiting.
        key(&mut app, "Return");
        assert!(app.prompted());
        let mut board = Board::default();
        app.input(
            Input::Key {
                chord: "Return",
                repeat: true,
            },
            &mut board,
        );
        app.input(Input::Hover(None), &mut board);
        app.input(Input::Focus(false), &mut board);
        settle(&mut app);
        assert_eq!(table.urls().len(), asked, "not sent by a repeat");
        assert!(app.prompted(), "still waiting");
        // Another input lets it go unsent: the wheel.
        app.input(
            Input::Wheel {
                rows: 1,
                columns: 0,
            },
            &mut board,
        );
        assert!(app.current.pending.is_none());
        assert_eq!(app.status_text(), "the form is not sent");
        // So does a middle press, on nothing it opens.
        key(&mut app, "Return");
        assert!(app.prompted());
        assert_eq!(app.middle(0, 0), Flow::Continue);
        assert!(app.current.pending.is_none());
        assert_eq!(app.status_text(), "the form is not sent");
        // A prompt no longer shown (another message over it) is no
        // consent: the next `Enter` is the field's, which asks again.
        key(&mut app, "Return");
        assert!(app.prompted());
        app.message = Some(Cow::Borrowed("saved in Downloads"));
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(table.urls().len(), asked, "not sent");
        assert!(app.prompted(), "asked again");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "In - td-web");
        assert_eq!(
            table.urls().last().map(String::as_str),
            Some("http://example.org/in?p=pw")
        );
    }

    /// A `button` element is in the focus ring: `Space`, `Enter` and a
    /// click press it, a submit one sending its form by it, its name and
    /// value among the entries; a plain one does nothing, nor does a key
    /// on it scroll; a disabled one is passed by.
    #[test]
    fn a_button_element_is_focused_and_pressed() {
        let form = "<title>F</title><form action=/s><input name=q id=q value=a>\
                    <button type=button id=plain>Plain</button>\
                    <button disabled id=off name=b value=off>Off</button>\
                    <button name=b value=go id=go><b>Go</b></button></form>\
                    <div style=height:4000px></div>";
        let table = Arc::new(
            site()
                .page("https://example.org/f", "text/html", form)
                .page(
                    "https://example.org/s?q=a&b=go",
                    "text/html",
                    "<title>S</title>",
                ),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        let asked = table.urls().len();
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(by_id(&app, "plain")));
        for chord in ["space", "Return"] {
            key(&mut app, chord);
        }
        settle(&mut app);
        assert_eq!(table.urls().len(), asked, "a plain button sends nothing");
        assert_eq!(app.current.view.y, 0, "nor scrolls");
        key(&mut app, "Tab");
        assert_eq!(
            app.focused(),
            Some(by_id(&app, "go")),
            "the disabled passed"
        );
        for (press, how) in ["space", "Return", "click"].iter().zip(0..) {
            if how > 0 {
                key(&mut app, "M-Left");
                settle(&mut app);
                assert_eq!(app.title(), "F - td-web");
            }
            let asked = table.urls().len();
            if *press == "click" {
                let at = on_control(&app, by_id(&app, "go"));
                app.mouse(PointerPhase::Press, at, false);
                app.mouse(PointerPhase::Release, at, false);
            } else {
                key(&mut app, "Tab");
                key(&mut app, "Tab");
                key(&mut app, "Tab");
                assert_eq!(app.focused(), Some(by_id(&app, "go")), "{press}");
                key(&mut app, press);
            }
            settle(&mut app);
            assert_eq!(app.title(), "S - td-web", "{press}");
            assert_eq!(table.urls().len(), asked + 1, "{press}");
            assert_eq!(
                table.urls().last().map(String::as_str),
                Some("https://example.org/s?q=a&b=go"),
                "{press}"
            );
        }
    }

    /// A reset button, an `input` given `Space` or a `button` clicked,
    /// puts each control of its form as its markup gives it, a field
    /// focused being edited taking its markup's text again; another
    /// form's changes are kept, and nothing is sent.
    #[test]
    fn a_reset_button_restores_its_forms_controls() {
        let form = "<title>F</title><form action=/s>\
                    <input name=q id=q value=a><input type=checkbox id=c>\
                    <input type=radio name=r id=r1 checked><input type=radio name=r id=r2>\
                    <select id=s><option>one<option id=two>two</select>\
                    <textarea id=t>markup</textarea>\
                    <input type=reset id=reset><button type=reset id=again>Again</button></form>\
                    <form><input id=other value=o></form>";
        let table = Arc::new(site().page("https://example.org/f", "text/html", form));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        let asked = table.urls().len();
        let tree = app.current.doc.page().unwrap().tree.try_clone().unwrap();
        let document = tree.document();
        let id = |name| by_id(&app, name);
        let (q, c, r1, r2, s, t, other, two, reset, again) = (
            id("q"),
            id("c"),
            id("r1"),
            id("r2"),
            id("s"),
            id("t"),
            id("other"),
            id("two"),
            id("reset"),
            id("again"),
        );
        let change = |app: &mut App| {
            let (forms, budget) = (&mut app.current.forms, app.renderer.budget());
            forms.check(budget, c, true).unwrap();
            forms.pick(budget, &tree, r2).unwrap();
            forms.choose(budget, s, two).unwrap();
            forms
                .write(budget, t, "typed", td_page::controls::MAX_AREA)
                .unwrap();
            forms
                .write(budget, other, "kept", td_page::controls::MAX_FIELD)
                .unwrap();
        };
        change(&mut app);
        // The field focused and typed in, then the reset pressed by a key.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(q));
        key(&mut app, "b");
        assert_eq!(app.current.forms.typed(q), Some("ab"));
        for _ in 0..6 {
            key(&mut app, "Tab");
        }
        assert_eq!(app.focused(), Some(reset));
        key(&mut app, "space");
        let forms = &app.current.forms;
        assert_eq!(forms.typed(q), None);
        assert_eq!(forms.checked(&tree, c), None);
        assert_eq!(
            (forms.checked(&tree, r1), forms.checked(&tree, r2)),
            (None, None)
        );
        assert_eq!(forms.chosen(document, s), None);
        assert_eq!(forms.typed(t), None);
        assert_eq!(forms.typed(other), Some("kept"), "another form's");
        // Focused on the field again, its editor holds the markup's.
        key(&mut app, "S-Tab");
        key(&mut app, "S-Tab");
        key(&mut app, "S-Tab");
        key(&mut app, "S-Tab");
        key(&mut app, "S-Tab");
        key(&mut app, "S-Tab");
        assert_eq!(app.focused(), Some(q));
        key(&mut app, "x");
        assert_eq!(app.current.forms.typed(q), Some("ax"));
        // A reset `button` clicked while the field is focused and being
        // edited: the click moves the focus first and lets the editor go
        // unwritten, so the reset leaves no typed text behind.
        change(&mut app);
        let at = on_control(&app, again);
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        let forms = &app.current.forms;
        assert_eq!(forms.typed(q), None);
        assert_eq!(forms.checked(&tree, c), None);
        assert_eq!(forms.typed(t), None);
        assert_eq!(forms.typed(other), Some("kept"));
        settle(&mut app);
        assert_eq!(table.urls().len(), asked, "nothing sent");
    }

    /// A control outside a form whose `form` attribute names it is that
    /// form's: in the ring in tree order, `Enter` in it submits that form
    /// as implicit submission does, a submit button so placed submits it
    /// by itself, and its entries are the form's in tree order; one
    /// inside naming another form is that one's.
    #[test]
    fn a_form_attribute_places_a_control_in_the_form_it_names() {
        let page = "<title>F</title><input name=a id=a value=1 form=f>\
                    <form id=f action=/s><input name=in value=2><input name=x form=g value=x></form>\
                    <form id=g action=/g></form>\
                    <button name=b value=out id=out form=f>Out</button>";
        let table = Arc::new(
            site()
                .page("https://example.org/f", "text/html", page)
                .page(
                    "https://example.org/s?a=1z&in=2&b=out",
                    "text/html",
                    "<title>S</title>",
                ),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        // `Enter` in the field before the form: by its default button,
        // the one after it that names it.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(by_id(&app, "a")));
        key(&mut app, "z");
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(app.title(), "S - td-web", "{:?}", table.urls());
        assert_eq!(
            table.urls().last().map(String::as_str),
            Some("https://example.org/s?a=1z&in=2&b=out")
        );
        // Back, and the button clicked: the form it names, by it.
        key(&mut app, "M-Left");
        settle(&mut app);
        let asked = table.urls().len();
        let budget = app.renderer.budget().try_clone().unwrap();
        let a = by_id(&app, "a");
        app.current
            .forms
            .write(&budget, a, "1z", td_page::controls::MAX_FIELD)
            .unwrap();
        let at = on_control(&app, by_id(&app, "out"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        settle(&mut app);
        assert_eq!(table.urls().len(), asked + 1);
        assert_eq!(app.title(), "S - td-web");
    }

    /// A form whose control does not satisfy its constraints is not
    /// sent: its first such control in tree order is focused, shown and
    /// edited, and the status row says why; once it does, the form goes.
    /// `formnovalidate` on the submitter and `novalidate` on the form
    /// send it as it is.
    #[test]
    fn an_invalid_form_is_not_sent_and_its_control_focused() {
        let page = "<title>F</title><form action=/s>\
                    <input name=q id=q value=a><input type=number name=n id=n min=1>\
                    <div style=height:4000px></div><input name=r id=r required>\
                    <input type=submit id=go><input type=submit id=skip formnovalidate></form>\
                    <form action=/s novalidate><input name=q id=q2 required>\
                    <input type=submit id=plain></form>";
        let table = Arc::new(
            site()
                .page("https://example.org/f", "text/html", page)
                .page(
                    "https://example.org/s?q=a&n=&r=yes",
                    "text/html",
                    "<title>S</title>",
                )
                .page(
                    "https://example.org/s?q=a&n=&r=",
                    "text/html",
                    "<title>S</title>",
                )
                .page("https://example.org/s?q=", "text/html", "<title>S</title>"),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        let asked = table.urls().len();
        // `Enter` in the first field: the required one below is focused,
        // scrolled to and said.
        key(&mut app, "Tab");
        assert_eq!(app.focused(), Some(by_id(&app, "q")));
        key(&mut app, "Return");
        settle(&mut app);
        assert_eq!(table.urls().len(), asked, "not sent");
        assert_eq!(app.focused(), Some(by_id(&app, "r")));
        assert_eq!(
            app.status_text(),
            "the form is not sent: fill out this field"
        );
        assert!(app.current.view.y > 0, "shown");
        assert_eq!(
            app.current.field.as_ref().map(|f| f.node),
            Some(by_id(&app, "r")),
            "edited"
        );
        // A number typed that is no number: that field, before.
        key(&mut app, "S-Tab");
        key(&mut app, "x");
        assert_eq!(app.focused(), Some(by_id(&app, "n")));
        key(&mut app, "Return");
        assert_eq!(app.focused(), Some(by_id(&app, "n")));
        assert_eq!(app.status_text(), "the form is not sent: enter a number");
        key(&mut app, "Backspace");
        // Filled in, the form goes.
        key(&mut app, "Tab");
        for chord in ["y", "e", "s", "Return"] {
            key(&mut app, chord);
        }
        settle(&mut app);
        assert_eq!(app.title(), "S - td-web");
        assert_eq!(
            table.urls().last().map(String::as_str),
            Some("https://example.org/s?q=a&n=&r=yes")
        );
        // `formnovalidate`: sent as it is.
        key(&mut app, "M-Left");
        settle(&mut app);
        let budget = app.renderer.budget().try_clone().unwrap();
        let r = by_id(&app, "r");
        app.current
            .forms
            .write(&budget, r, "", td_page::controls::MAX_FIELD)
            .unwrap();
        // Below the pane: focused and shown, then pressed.
        app.focus_control(by_id(&app, "skip"));
        key(&mut app, "space");
        settle(&mut app);
        assert_eq!(
            table.urls().last().map(String::as_str),
            Some("https://example.org/s?q=a&n=&r=")
        );
        // A `novalidate` form: sent as it is.
        key(&mut app, "M-Left");
        settle(&mut app);
        app.focus_control(by_id(&app, "plain"));
        key(&mut app, "space");
        settle(&mut app);
        assert_eq!(
            table.urls().last().map(String::as_str),
            Some("https://example.org/s?q=")
        );
    }

    /// A click on a submit button refused focuses and scrolls to the
    /// invalid control: the click's point, over that control now, does
    /// not place its caret, which stands at its text's end.
    #[test]
    fn a_refused_click_places_no_caret() {
        let page = "<title>F</title><body style=margin:0><form action=/s>\
                    <input type=submit id=go><div style=height:3000px></div>\
                    <textarea id=t name=t minlength=5 \
                    style=display:block;height:2000px;width:400px>abc</textarea></form>";
        let table = Arc::new(site().page("https://example.org/f", "text/html", page));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/f");
        let t = by_id(&app, "t");
        let budget = app.renderer.budget().try_clone().unwrap();
        app.current
            .forms
            .write(&budget, t, "abc", td_page::controls::MAX_AREA)
            .unwrap();
        let asked = table.urls().len();
        let at = on_control(&app, by_id(&app, "go"));
        app.mouse(PointerPhase::Press, at, false);
        app.mouse(PointerPhase::Release, at, false);
        assert_eq!(table.urls().len(), asked, "not sent");
        assert_eq!(app.focused(), Some(t));
        assert!(app.current.view.y > 0, "scrolled to it");
        assert_eq!(
            app.current.field.as_ref().map(|f| f.entry.caret()),
            Some(3),
            "{}",
            app.status_text()
        );
    }

    /// Each glyph a paint of the page draws: its pen, its scalar and
    /// whether it is on the selection's ground.
    fn painted(app: &mut App) -> Vec<(i64, char, bool)> {
        let pane = app.pane();
        let frame = app.current.view.frame(&pane);
        let view = &app.current.view;
        let marks = Marks {
            hits: view.hits(),
            selection: view.selection.and_then(Selection::range),
            link: None,
            focus: None,
            controls: None,
        };
        let mut scratch = Scratch::new_empty();
        paint::reserve(&mut scratch, app.renderer.budget()).unwrap();
        let (laid, measure) =
            measure_of(&app.current.doc, &mut app.current.measure, &app.renderer).unwrap();
        let mut glyphs = Vec::new();
        paint::paint(
            &laid,
            measure,
            &frame,
            app.surface.bounds(),
            &marks,
            &mut scratch,
            &mut |draw| {
                if let td_ui::raster::Primitive::Glyph {
                    x, scalar, style, ..
                } = draw.primitive
                {
                    glyphs.push((x, scalar, style.background == td_ui::raster::SELECTED));
                }
            },
        );
        glyphs
    }

    /// The glyphs the page paints on the selection's ground that ink,
    /// spaces passed over.
    fn painted_selection(app: &mut App) -> String {
        painted(app)
            .into_iter()
            .filter(|&(_, scalar, selected)| selected && scalar != ' ')
            .map(|(_, scalar, _)| scalar)
            .collect()
    }

    /// Two paragraphs on a pane 240 pixels wide, the first wrapped.
    fn two_paragraphs() -> App {
        let page = "<p>alpha beta gamma delta epsilon zeta</p><p>second para</p>";
        let mut app = app(site().page("https://example.org/t", "text/html", page));
        resize(&mut app, 240);
        typed(&mut app, "example.org/t");
        let lines: Vec<String> = (0..laid(&app).lines().len())
            .map(|at| line_text(&app, at))
            .collect();
        assert_eq!(
            lines,
            ["alpha beta gamma delta", "epsilon zeta", "second para"]
        );
        app
    }

    #[test]
    fn copying_addresses_reserves_only_the_clipboard_backing() {
        let long = format!("mailto:{}", "x".repeat(160));
        let mut app = app(Table::default().page(
            "https://example.org/p",
            "text/html",
            &format!("<a href='/a#x\u{2028}y'>short</a><a href='{long}'>long</a>"),
        ));
        typed(&mut app, "example.org/p");
        let mut board = Board::default();
        with_window_admission(&mut app, 0, |app| app.copy(&mut board));
        key(&mut app, "Tab");
        with_window_admission(&mut app, 0, |app| app.copy(&mut board));
        assert_eq!(
            board.copies,
            ["https://example.org/p", "https://example.org/a#x%E2%80%A8y"]
        );
        key(&mut app, "Tab");
        for attempts in 0..2 {
            with_window_admission(&mut app, attempts, |app| app.copy(&mut board));
            assert_eq!(app.message.as_deref(), Some("not copied: memory limit"));
            assert_eq!(board.copies.len(), 2);
        }
        with_window_admission(&mut app, 2, |app| app.copy(&mut board));
        assert_eq!(board.copies.last(), Some(&long));
        let oversized = "\x7f".repeat(MAX_COPY / 3 + 1);
        let address = ShownAddress::Written(&oversized);
        let refused = crate::memory::root(0).unwrap();
        assert!(matches!(
            OwnedText::from_pieces(&refused, address.pieces(), MAX_COPY),
            Err(TextError::TooLong)
        ));
    }

    #[test]
    fn copying_refuses_every_reservation_without_replacing_the_clipboard_or_selection() {
        let mut app = app(site().page(
            "https://example.org/copy",
            "text/plain",
            &"second para\n".repeat(100),
        ));
        typed(&mut app, "example.org/copy");
        key(&mut app, "C-a");
        let before = (
            app.current.view.selection,
            app.current.view.y,
            app.current.view.focus,
        );
        let memory = app.renderer.budget().try_clone().unwrap();
        let used = memory.used();
        // The reservations a copy takes.
        const NEEDED: usize = 3;
        for allowed in 0..=NEEDED {
            let mut board = Board {
                copies: vec!["previous".into()],
            };
            with_page_admission(&mut app, allowed, |app| app.copy(&mut board));
            assert_eq!(
                (
                    app.current.view.selection,
                    app.current.view.y,
                    app.current.view.focus
                ),
                before
            );
            assert_eq!(memory.used(), used);
            if allowed < NEEDED {
                assert_eq!(board.copies, ["previous"], "{allowed}");
                assert_eq!(app.message.as_deref(), Some("not copied: memory limit"));
            } else {
                assert_eq!(board.copies.len(), 2);
                assert!(board.copies[1].contains("second para"));
                assert_eq!(app.message.as_deref(), Some("copied"));
            }
        }
        let pressure = memory.charge(memory.limit() - memory.used()).unwrap();
        assert!(matches!(
            app.selected_text(),
            Some(Err(TextError::Resource(td_alloc::BudgetError::Limit)))
        ));
        drop(pressure);
        let owned = app.selected_text().unwrap().unwrap();
        drop(app);
        assert!(memory.used() > 0);
        assert!(owned.contains("second para"));
        drop(owned);
        assert_eq!(memory.used(), td_alloc::Budget::metadata_bytes());
    }

    #[test]
    fn cut_keeps_the_entry_when_allocation_or_the_clipboard_refuses() {
        let memory = crate::memory::root(usize::MAX).unwrap();
        let refused = crate::memory::root(0).unwrap();
        let mut entry = EntryModel::new(512).unwrap();
        let text = "é hello".repeat(30);
        let mut notice = None;
        entry.set_text(&text).unwrap();
        entry.act(Action::SelectAll).unwrap();
        let mut board = Board::default();
        App::edit(&mut entry, "C-x", &mut board, &refused, &mut notice);
        assert_eq!(entry.text(), text);
        assert_eq!(notice.as_deref(), Some("not copied: memory limit"));
        App::edit(
            &mut entry,
            "C-x",
            &mut td_ui::window::NoClipboard,
            &memory,
            &mut notice,
        );
        assert_eq!(entry.text(), text);
        App::edit(&mut entry, "C-x", &mut board, &memory, &mut notice);
        assert_eq!(entry.text(), "");
        assert_eq!(board.copies, [text]);
    }

    /// Same fixture on the merged base and branch; select with TD_COPY_BENCH.
    #[test]
    #[ignore]
    fn copy_benchmark() {
        use std::hint::black_box;
        #[derive(Default)]
        struct Capture {
            legacy: Option<Arc<str>>,
            owned: Option<td_ui::clipboard::OwnedText>,
        }
        impl Clipboard for Capture {
            fn available(&self) -> bool {
                true
            }
            fn has_text(&self) -> bool {
                false
            }
            fn pasting(&self) -> bool {
                false
            }
            fn paste(&mut self) -> Result<(), td_ui::window::Refusal> {
                Ok(())
            }
            fn copy(&mut self, text: Arc<str>) -> Result<(), td_ui::window::Refusal> {
                self.legacy = Some(text);
                Ok(())
            }
            fn copy_owned(
                &mut self,
                text: td_ui::clipboard::OwnedText,
            ) -> Result<(), td_ui::window::Refusal> {
                self.owned = Some(text);
                Ok(())
            }
        }
        impl Capture {
            fn text(&self) -> &str {
                self.owned
                    .as_ref()
                    .map(|text| text.as_str())
                    .or(self.legacy.as_deref())
                    .unwrap()
            }
        }

        let case = std::env::var("TD_COPY_BENCH").unwrap();
        let (kind, body, rounds) = match case.as_str() {
            "short" => ("text/plain", "alpha beta gamma\n".repeat(4), 200_000),
            "large" => ("text/plain", "abcd efgh ijkl mnop\n".repeat(45_000), 300),
            "rich" => (
                "text/html",
                "<p><b>alpha</b> <i>beta</i> <a href='/x'>gamma</a> delta</p>".repeat(8_000),
                600,
            ),
            "unicode" => ("text/plain", "é界 Αβγ café\n".repeat(35_000), 400),
            "entry" => ("text/plain", "hello".into(), 100_000),
            _ => panic!("unknown copy scenario"),
        };
        let mut app = app(site().page("https://example.org/copy", kind, &body));
        typed(&mut app, "example.org/copy");
        if case == "entry" {
            app.focus = Focus::Address;
            app.address.set_text(&"aé".repeat(1200)).unwrap();
            app.address.act(Action::SelectAll).unwrap();
        } else {
            key(&mut app, "C-a");
        }
        let mut board = Capture::default();
        app.copy(&mut board);
        let expected = board.text().to_string();
        let cpu_ns = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/schedstat")
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let cpu_started = cpu_ns();
        let started = Instant::now();
        let mut count = 0;
        for _ in 0..rounds {
            app.copy(black_box(&mut board));
            let text = black_box(board.text());
            count += text.len();
            assert_eq!(text, expected);
        }
        let cpu_ms = (cpu_ns() - cpu_started) as f64 / 1_000_000.0;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        let rss = std::fs::read_to_string("/proc/self/status").unwrap();
        let peak = rss.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        println!(
            "copy-bench {case} ms={elapsed} cpu_ms={cpu_ms} bytes={count} root={} {peak}",
            app.renderer.budget().used()
        );
    }

    #[test]
    fn forge_theme_reselects_picture_sources() {
        let table=Arc::new(Table::default().page("https://example.org/m","text/html",
            "<picture><source media='(prefers-color-scheme: dark)' srcset=/dark.png><img src=/light.png></picture>")
            .picture("https://example.org/light.png", &png(4,4,[255,0,0]))
            .picture("https://example.org/dark.png", &png(12,4,[0,255,0])));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/m");
        pictured(&mut app);
        assert_eq!(fits(&app)[0].1, 4);
        app.theme_changed(&td_ui::theme::DUSK);
        relaid(&mut app);
        pictured(&mut app);
        assert_eq!(fits(&app)[0].1, 12);
    }

    #[test]
    fn forge_theme_follows_light_and_dark_changes() {
        use td_ui::theme::{DUSK, EMBER, SAND};
        let markup = "<style>@media (prefers-color-scheme:dark){#a{display:none}} @media (prefers-color-scheme:light){#b{display:none}}</style><p id=a>light</p><p id=b>dark</p>";
        let mut app = app(site().page("https://example.org/d", "text/html", markup));
        app.follow_theme(&DUSK);
        typed(&mut app, "example.org/d");
        for (theme, word) in [
            (&DUSK, "dark"),
            (&EMBER, "dark"),
            (&SAND, "light"),
            (&DUSK, "dark"),
        ] {
            app.theme_changed(theme);
            relaid(&mut app);
            assert_eq!(laid(&app).lines().len(), 1);
            assert_eq!(line_text(&app, 0), word);
        }
    }

    #[test]
    fn forge_selection_copies_the_handoff_and_omits_patch_numbers() {
        let markup="<style>.handoff pre{user-select:all;white-space:pre-wrap}.patch i{user-select:none}</style><div class=handoff><pre>git fetch origin\ngit <b>switch</b> review</pre></div><pre class=patch><i>123 </i>+one\n<i>124 </i>+two</pre>";
        let mut app = app(site().page("https://example.org/d", "text/html", markup));
        typed(&mut app, "example.org/d");
        app.click_at(point(&app, 1, 6), 100);
        assert_eq!(copied(&mut app), ["git fetch origin\ngit switch review"]);
        app.drag_from(point(&app, 2, 1), point(&app, 3, 6));
        assert!(app.current.view.selection.is_none());
        key(&mut app, "C-a");
        assert_eq!(
            copied(&mut app),
            ["git fetch origin\ngit switch review\n+one\n+two"]
        );
    }

    #[test]
    fn forge_selection_has_atomic_shift_click_drag_and_keyboard_edges() {
        let markup = "<p><b style='user-select:all'>first</b> after</p><p>copy <b style='user-select:all'>second</b><i style='user-select:none'>123</i></p>";
        let mut app = app(site().page("https://example.org/d", "text/html", markup));
        typed(&mut app, "example.org/d");
        app.shift_click(point(&app, 1, 7));
        assert_eq!(copied(&mut app), ["second"]);
        app.shift_click(point(&app, 1, 1));
        assert_eq!(copied(&mut app), ["opy second"]);
        app.shift_click(point(&app, 1, 12));
        assert_eq!(copied(&mut app), ["second"]);
        app.drag_from(point(&app, 1, 7), point(&app, 0, 3));
        assert_eq!(copied(&mut app), ["first after\ncopy second"]);
        key(&mut app, "S-Left");
        assert_eq!(copied(&mut app), ["first after\ncopy second"]);
        key(&mut app, "S-Right");
        assert_eq!(copied(&mut app), [" after\ncopy second"]);
        app.click_at(point(&app, 1, 22), 500);
        assert!(app.current.view.selection.is_none());
        key(&mut app, "S-Right");
        assert_eq!(copied(&mut app), ["first"]);
        key(&mut app, "S-Left");
        assert!(app
            .current
            .view
            .selection
            .and_then(Selection::range)
            .is_none());
    }

    #[test]
    fn forge_selection_keeps_an_excluded_edge_out_on_shift_click() {
        let html = "<p><b style='user-select:all'>one</b></p><p>after</p>";
        let mut app = app(site().page("https://example.org/d", "text/html", html));
        typed(&mut app, "example.org/d");
        app.drag_from(point(&app, 0, 20), point(&app, 1, 2));
        assert_eq!(copied(&mut app), ["af"]);
        app.shift_click(point(&app, 1, 4));
        assert_eq!(copied(&mut app), ["afte"]);
    }

    #[test]
    fn forge_selection_snaps_interior_margin_and_find_positions() {
        let html = "<p>start</p><p><b style='user-select:all'>one<br>two</b> after</p>";
        let mut app = app(site().page("https://example.org/d", "text/html", html));
        typed(&mut app, "example.org/d");
        app.drag_from(point(&app, 0, 0), point(&app, 1, 20));
        assert_eq!(copied(&mut app), ["start\none\ntwo"]);
        app.shift_click(point(&app, 1, 20));
        assert_eq!(copied(&mut app), ["start\none\ntwo"]);
        let start = text::bounds(laid(&app), &laid(&app).lines()[1]).unwrap().0;
        let focus = text::page_bounds(laid(&app)).1;
        app.current.view.select(Some(Selection {
            anchor: text::Place { offset: 1, ..start },
            focus,
        }));
        key(&mut app, "S-Left");
        assert_eq!(copied(&mut app), ["one\ntwo afte"]);
    }

    #[test]
    fn a_drag_selects_across_wrapped_and_logical_lines_and_copies_them() {
        let mut app = two_paragraphs();
        app.drag_from(point(&app, 0, 6), point(&app, 2, 7));
        // The space the wrap dropped is the page's, and a paragraph ends
        // in one newline.
        assert_eq!(copied(&mut app), ["beta gamma delta epsilon zeta\nsecond "]);
        assert_eq!(app.status_text(), "copied");
        // Dragged up past where it began, it selects before it.
        app.drag_from(point(&app, 1, 8), point(&app, 0, 11));
        assert_eq!(copied(&mut app), ["gamma delta epsilon "]);
        // A plain click clears it.
        app.click_at(point(&app, 2, 1), 0);
        assert_eq!(app.current.view.selection, None);
    }

    #[test]
    fn a_double_click_selects_a_word_and_a_triple_click_its_logical_line() {
        let mut app = two_paragraphs();
        let gamma = point(&app, 0, 12);
        app.click_at(gamma, 1000);
        assert_eq!(app.current.view.selection, None, "a click selects nothing");
        app.click_at(gamma, 1000 + MULTI_CLICK_MS);
        assert_eq!(copied(&mut app), ["gamma"]);
        app.click_at((gamma.0 + NEAR, gamma.1 - 1), 1600);
        assert_eq!(
            copied(&mut app),
            ["alpha beta gamma delta epsilon zeta"],
            "from its first wrapped line to its last"
        );
        // A fourth is a first again, as is a slow or distant second.
        app.click_at(gamma, 1700);
        assert_eq!(app.current.view.selection, None);
        app.click_at(gamma, 1701 + MULTI_CLICK_MS);
        assert_eq!(app.current.view.selection, None, "slow");
        app.click_at((gamma.0 + NEAR + 1, gamma.1), 2400);
        assert_eq!(app.current.view.selection, None, "distant");
        // On a continuation, the word and its paragraph; a drag after a
        // double click does not move what it selected.
        let epsilon = point(&app, 1, 2);
        app.click_at(epsilon, 5000);
        app.clock.fixed = Some(5100);
        app.mouse(PointerPhase::Press, epsilon, false);
        app.mouse(PointerPhase::Move, point(&app, 2, 3), false);
        app.mouse(PointerPhase::Release, point(&app, 2, 3), false);
        assert_eq!(copied(&mut app), ["epsilon"]);
        // Off a word, a double click selects nothing.
        let space = point(&app, 0, 5);
        app.click_at(space, 9000);
        app.click_at(space, 9100);
        assert_eq!(app.current.view.selection, None);
        // The word under the pointer, not the caret's: on the right half
        // of a word's last letter, that word; on either half of the space
        // before a word, nothing.
        let half = CELL_WIDTH as i64 - 2;
        let (x, y) = point(&app, 0, 9);
        app.click_at((x + half, y), 12_000);
        app.click_at((x + half, y), 12_100);
        assert_eq!(copied(&mut app), ["beta"]);
        let (x, y) = point(&app, 0, 10);
        app.click_at((x + half, y), 15_000);
        app.click_at((x + half, y), 15_100);
        assert_eq!(app.current.view.selection, None);
    }

    /// A double click on a fixed header's word, the page scrolled across,
    /// takes the word drawn under it, where the header stays.
    #[test]
    fn a_double_click_on_a_fixed_headers_word_takes_it_scrolled() {
        let page = "<div style='position:fixed;top:0;left:0;background:#fff'>alpha beta</div>\
                    <p style=width:3000px>wide</p>";
        let mut app = app(site().page("https://example.org/t", "text/html", page));
        resize(&mut app, 240);
        typed(&mut app, "example.org/t");
        assert_eq!(line_text(&app, 0), "alpha beta");
        app.current.view.x = 100;
        let pane = app.pane();
        let frame = app.current.view.frame(&pane);
        let line = &laid(&app).lines()[0];
        let scale = pane.density();
        let x = (text::horizontal(line).0 + (CELL_WIDTH * 7) as f64) * scale;
        let at = (
            frame.fixed.0 + x as i64 + 1,
            frame.fixed.1 + (line.y * scale) as i64 + 1,
        );
        app.click_at(at, 1000);
        app.click_at(at, 1000 + MULTI_CLICK_MS);
        assert_eq!(copied(&mut app), ["beta"]);
    }

    #[test]
    fn a_shift_click_extends_the_selection_from_its_anchor() {
        let mut app = two_paragraphs();
        app.drag_from(point(&app, 0, 6), point(&app, 0, 10));
        assert_eq!(copied(&mut app), ["beta"]);
        app.shift_click(point(&app, 0, 17));
        assert_eq!(copied(&mut app), ["beta gamma "]);
        app.shift_click(point(&app, 0, 0));
        assert_eq!(copied(&mut app), ["alpha "], "the anchor kept");
        // With nothing selected it starts at the press, and its drag
        // extends at once.
        key(&mut app, "Escape");
        app.mouse(PointerPhase::Press, point(&app, 2, 0), true);
        app.mouse(PointerPhase::Move, point(&app, 2, 1), false);
        app.mouse(PointerPhase::Release, point(&app, 2, 1), false);
        assert_eq!(copied(&mut app), ["s"]);
    }

    /// A press and release within `NEAR` of each other on a link follow
    /// it; a drag further selects and follows nothing, as does a Shift
    /// press or a press the pointer's leaving cancels.
    #[test]
    fn a_click_on_a_link_follows_it_and_a_drag_from_it_selects() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        let link = point(&app, 0, 1);
        let near = (link.0 + NEAR, link.1 + NEAR);
        app.mouse(PointerPhase::Press, link, false);
        app.mouse(PointerPhase::Move, near, false);
        app.mouse(PointerPhase::Release, near, false);
        settle(&mut app);
        assert_eq!(app.title(), "A - td-web");
        key(&mut app, "M-Left");
        settle(&mut app);
        let far = (link.0 + NEAR + 1, link.1);
        app.mouse(PointerPhase::Press, link, false);
        app.mouse(PointerPhase::Move, far, false);
        app.mouse(PointerPhase::Release, far, false);
        assert!(app.loading.is_none(), "not followed");
        assert_eq!(copied(&mut app), ["o"]);
        app.shift_click(point(&app, 0, 0));
        assert!(app.loading.is_none(), "not followed");
        assert_eq!(copied(&mut app), ["t"]);
        app.mouse(PointerPhase::Press, link, false);
        let mut board = Board::default();
        app.input(Input::CancelPointer, &mut board);
        app.mouse(PointerPhase::Release, link, false);
        assert!(app.loading.is_none(), "cancelled");
    }

    #[test]
    fn a_drag_past_the_pane_scrolls_at_a_bounded_rate_and_extends() {
        let mut app = app(site().page("https://example.org/long", "text/html", &numbered(200)));
        typed(&mut app, "example.org/long");
        let start = point(&app, 0, 0);
        let pane = app.pane();
        let line = pane.line;
        let bottom = pane.rect.y + pane.height();
        assert_eq!(app.wait_ms(0), IDLE_WAIT_MS);
        app.mouse(PointerPhase::Press, start, false);
        app.mouse(PointerPhase::Move, (start.0, bottom), false);
        assert_eq!(app.wait_ms(0), DRAG_SCROLL_MS);
        let y = |app: &App| app.current.view.y;
        let focus = |app: &App| app.current.view.selection.unwrap().focus;
        assert_eq!(y(&app), 0);
        let first = focus(&app);
        app.poll(1000);
        assert_eq!(y(&app), line);
        app.poll(1000 + DRAG_SCROLL_MS - 1);
        assert_eq!(y(&app), line, "not sooner");
        app.poll(1000 + DRAG_SCROLL_MS);
        assert_eq!(y(&app), 2 * line);
        assert!(focus(&app) > first, "the selection follows");
        // Further past the edge, faster, but at most DRAG_SCROLL_LINES.
        app.mouse(PointerPhase::Move, (start.0, bottom + 2 * line), false);
        app.poll(2000);
        assert_eq!(y(&app), 5 * line);
        app.mouse(PointerPhase::Move, (start.0, bottom + 50 * line), false);
        app.poll(3000);
        assert_eq!(y(&app), (5 + DRAG_SCROLL_LINES) * line);
        let anchor = app.current.view.selection.unwrap().anchor;
        assert_eq!(anchor, text::page_bounds(laid(&app)).0);
        // Above the pane it scrolls back, the selection's end at the top.
        app.mouse(PointerPhase::Move, (start.0, pane.rect.y - 1), false);
        app.poll(4000);
        assert_eq!(y(&app), (4 + DRAG_SCROLL_LINES) * line);
        // Inside the pane, or released, it stops.
        app.mouse(PointerPhase::Move, (start.0, pane.rect.y + 1), false);
        app.poll(5000);
        let held = y(&app);
        assert_eq!(held, (4 + DRAG_SCROLL_LINES) * line);
        app.mouse(PointerPhase::Move, (start.0, bottom), false);
        app.mouse(PointerPhase::Release, (start.0, bottom), false);
        assert_eq!(app.wait_ms(0), IDLE_WAIT_MS);
        app.poll(6000);
        assert_eq!(y(&app), held);
        let copy = copied(&mut app);
        assert!(copy[0].starts_with("line 0\nline 1\n"), "{copy:?}");
    }

    /// A Shift press inside the pane's bottom extends the selection there
    /// and scrolls nothing until the pointer moves; a drag held past the
    /// page's end redraws only when it moves something; and the wheel
    /// turned during a drag moves the selection's end to where the
    /// pointer now falls.
    #[test]
    fn only_a_drag_scrolls_and_only_a_change_redraws() {
        let mut app = app(site().page("https://example.org/long", "text/html", &numbered(200)));
        typed(&mut app, "example.org/long");
        let pane = app.pane();
        let bottom = pane.rect.y + pane.height();
        app.mouse(PointerPhase::Press, (40, bottom - 1), true);
        app.poll(1000);
        app.mouse(PointerPhase::Move, (40, bottom - 1), false);
        app.poll(2000);
        app.mouse(PointerPhase::Release, (40, bottom - 1), false);
        assert_eq!(app.current.view.y, 0, "not scrolled");
        assert!(app.current.view.selection.is_some());
        // At the page's end a drag below it scrolls nothing and asks for
        // no paint.
        key(&mut app, "End");
        let y = app.current.view.y;
        app.mouse(PointerPhase::Press, (40, pane.rect.y + 1), false);
        app.mouse(PointerPhase::Move, (40, bottom), false);
        app.poll(3000);
        app.redraw = false;
        app.poll(3100);
        assert!(!app.redraw);
        assert_eq!(app.current.view.y, y);
        // The wheel turned while the pointer is held over the page.
        app.mouse(PointerPhase::Move, (40, pane.rect.y + 1), false);
        let first = app.current.view.selection.unwrap().focus;
        let mut board = Board::default();
        app.input(
            Input::Wheel {
                rows: -3,
                columns: 0,
            },
            &mut board,
        );
        assert_eq!(app.current.view.y, y - 3 * pane.line);
        let now = app.current.view.selection.unwrap().focus;
        assert!(now < first, "{now:?} {first:?}");
        app.mouse(PointerPhase::Release, (40, pane.rect.y + 1), false);
    }

    /// A pane shorter than a line does not scroll by a drag.
    #[test]
    fn a_pane_shorter_than_a_line_does_not_drag_scroll() {
        let mut app = app(site().page("https://example.org/long", "text/html", &numbered(50)));
        typed(&mut app, "example.org/long");
        key(&mut app, "PageDown");
        let height = 2 * td_ui::chrome::ROW + 8;
        let mut board = Board::default();
        app.input(
            Input::Resize(Surface::new(800, height, Scale::new(1).unwrap()).unwrap()),
            &mut board,
        );
        relaid(&mut app);
        let pane = app.pane();
        assert!(pane.height() < pane.line);
        let y = app.current.view.y;
        assert!(y > 0);
        app.mouse(PointerPhase::Press, (40, pane.rect.y + 1), true);
        app.mouse(PointerPhase::Move, (40, pane.rect.y + 40), false);
        assert_eq!(app.wait_ms(0), IDLE_WAIT_MS);
        app.poll(1000);
        assert_eq!(app.current.view.y, y);
        app.mouse(PointerPhase::Release, (40, pane.rect.y + 40), false);
        assert!(app.current.view.selection.is_some());
    }

    #[test]
    fn a_selection_survives_scrolling_a_resize_and_f8() {
        // One paragraph of some 400 lines, read 30 lines in.
        let words: Vec<String> = (0..10_000).map(|n| format!("w{n}")).collect();
        let page = format!("<div>{}</div>", words.join(" "));
        let mut app = app(site().page("https://example.org/p", "text/html", &page));
        typed(&mut app, "example.org/p");
        for _ in 0..30 {
            key(&mut app, "Down");
        }
        let line = top_line(&app) + 1;
        app.drag_from(point(&app, line, 0), point(&app, line + 2, 3));
        let selection = app.current.view.selection;
        let text = copied(&mut app);
        assert!(text[0].len() > 100, "{text:?}");
        let words: String = text[0].split(' ').collect();
        assert_eq!(painted_selection(&mut app), words);
        key(&mut app, "End");
        assert_eq!(painted_selection(&mut app), "");
        for change in [Some(300), None, Some(800), None] {
            match change {
                Some(width) => resize(&mut app, width),
                None => {
                    key(&mut app, "F8");
                    relaid(&mut app);
                }
            }
            assert_eq!(app.current.view.selection, selection);
            assert_eq!(copied(&mut app), text);
        }
        key(&mut app, "Home");
        for _ in 0..30 {
            key(&mut app, "Down");
        }
        assert_eq!(painted_selection(&mut app), words);
    }

    type SearchState = (
        i64,
        Option<usize>,
        usize,
        Option<Selection>,
        Vec<td_page::search::Hit>,
    );

    fn search_state(app: &App) -> SearchState {
        let view = &app.current.view;
        (
            view.y,
            view.focus,
            view.at,
            view.selection,
            view.hits().to_vec(),
        )
    }

    #[test]
    fn a_refused_query_keeps_old_results_and_enter_retries_the_new_query() {
        let mut app = app(site().page(
            "https://example.org/search",
            "text/html",
            "<p>alpha beta beta a-long-target</p>",
        ));
        typed(&mut app, "example.org/search");
        app.focus = Focus::Find;
        app.query.set_text("alpha").unwrap();
        app.refind();
        let before = search_state(&app);
        app.query.set_text("beta").unwrap();
        with_page_admission(&mut app, 0, App::refind);
        assert!(app.current.find_refused);
        assert_eq!(search_state(&app), before);
        // Unrelated navigation cannot dismiss the failed-query indication.
        app.scroll(0);
        assert!(app.current.find_refused);
        key(&mut app, "Return");
        assert!(!app.current.find_refused);
        assert_eq!(app.current.view.hits().len(), 2);
        assert_eq!(
            app.current.view.at, 0,
            "retry does not skip the first match"
        );
        assert_eq!(app.selected_text().unwrap().unwrap(), "beta");
        app.query.set_text("a-long-target").unwrap();
        with_page_admission(&mut app, 0, App::refind);
        assert!(app.current.find_refused);
        key(&mut app, "Escape");
        key(&mut app, "n");
        assert!(!app.current.find_refused);
        assert_eq!(app.current.view.hits().len(), 1);
        key(&mut app, "Escape");
        assert!(app.current.view.hits.is_none(), "clear releases storage");
    }

    #[test]
    fn reflow_keeps_a_refused_query_pending_until_find_and_reveal_succeed() {
        for change in ["resize", "font", "refused-resize"] {
            for retry in ["Return", "n"] {
                let mut app = app(site().page(
                    "https://example.org/search",
                    "text/html",
                    "<p>alpha beta beta</p>",
                ));
                typed(&mut app, "example.org/search");
                app.focus = Focus::Find;
                app.query.set_text("alpha").unwrap();
                app.refind();
                let old = app.current.view.hits().to_vec();
                let selected = app.current.view.selection;
                app.query.set_text("beta").unwrap();
                with_page_admission(&mut app, 0, App::refind);
                assert!(app.current.find_refused);
                match change {
                    "font" => key(&mut app, "F8"),
                    "refused-resize" => with_window_admission(&mut app, 0, |app| {
                        app.input(Input::Resize(surface(300)), &mut Board::default());
                    }),
                    _ => {
                        app.input(Input::Resize(surface(300)), &mut Board::default());
                    }
                }
                relaid(&mut app);
                assert_eq!(laid(&app).want, app.want(), "{change}");
                assert!(
                    app.current.find_refused,
                    "{change}: pending query was dismissed"
                );
                assert_eq!(app.current.view.hits(), old);
                assert_eq!(app.current.view.selection, selected);
                if retry == "n" {
                    key(&mut app, "Escape");
                }
                key(&mut app, retry);
                assert!(!app.current.find_refused, "{change}/{retry}");
                assert_eq!(
                    app.current.view.at, 0,
                    "{change}/{retry}: first result was skipped"
                );
                assert_eq!(app.current.view.hits().len(), 2);
                assert_eq!(app.selected_text().unwrap().unwrap(), "beta");
            }
        }
    }

    /// However few reservations a resize is allowed, the page is laid for
    /// the new width once the window polls again, find's matches, its
    /// current one and the selection as an unrefused resize leaves them.
    #[test]
    fn every_refused_resize_preserves_search_results_until_reflow_commits() {
        let text = format!("<pre>needle {} needle</pre>", "x".repeat(50)).repeat(10);
        let prepared = || {
            let mut app = app(site().page("https://example.org/search", "text/html", &text));
            typed(&mut app, "example.org/search");
            app.focus = Focus::Find;
            app.query.set_text("needle").unwrap();
            app.refind();
            assert_eq!(app.current.view.hits().len(), 20);
            key(&mut app, "S-Return");
            app
        };
        let mut expected = prepared();
        resize(&mut expected, 300);
        assert_eq!(expected.current.view.at, 19);
        let wanted = search_state(&expected);
        for n in 0..32 {
            let mut app = prepared();
            let before = search_state(&app);
            with_window_admission(&mut app, n, |app| {
                app.input(Input::Resize(surface(300)), &mut Board::default());
            });
            assert_eq!(search_state(&app), before, "allowance {n}");
            relaid(&mut app);
            assert_eq!(laid(&app).want, app.want(), "allowance {n}");
            assert_eq!(search_state(&app), wanted, "allowance {n}");
        }
    }

    /// Extending the selection by a key takes no reservation: with none
    /// allowed it moves as it does with any, from the top's place or from
    /// the selection, showing where its end went.
    #[test]
    fn keyboard_extension_takes_no_reservation() {
        let text = "alpha beta gamma delta ".repeat(2000);
        let mut app = app(site().page("https://example.org/p", "text/plain", &text));
        typed(&mut app, "example.org/p");
        let (start, end) = text::page_bounds(laid(&app));
        with_page_admission(&mut app, 0, |app| key(app, "S-Right"));
        let first = Place {
            offset: start.offset + 1,
            ..start
        };
        assert_eq!(
            app.current.view.selection,
            Some(Selection {
                anchor: start,
                focus: first
            })
        );
        with_page_admission(&mut app, 0, |app| key(app, "S-Down"));
        let selection = app.current.view.selection.unwrap();
        assert_eq!((selection.anchor, selection.focus), (start, end));
        assert!(app.current.view.y > 0, "its end shown");
    }

    /// A resize refused keeps the page, the view and what a copy takes,
    /// and is asked again until it is laid.
    #[test]
    fn refused_resize_keeps_the_page_view_and_copy_then_retries() {
        let text = "alpha beta gamma delta ".repeat(2000);
        let mut app = app(site().page("https://example.org/p", "text/plain", &text));
        typed(&mut app, "example.org/p");
        for _ in 0..20 {
            key(&mut app, "Down");
        }
        let line = top_line(&app) + 1;
        app.drag_from(point(&app, line, 0), point(&app, line + 1, 3));
        let before = (app.current.view.y, app.current.view.selection);
        let text = copied(&mut app);
        assert!(!text.is_empty());
        for allowance in [0, 1, 3, 8] {
            with_window_admission(&mut app, allowance, |app| {
                app.input(Input::Resize(surface(300)), &mut Board::default());
            });
            assert_eq!((app.current.view.y, app.current.view.selection), before);
            assert_eq!(copied(&mut app), text);
            relaid(&mut app);
            assert_eq!(laid(&app).want, app.want(), "allowance {allowance}");
            assert_eq!(app.current.view.selection, before.1);
            assert_eq!(copied(&mut app), text);
            resize(&mut app, 800);
            assert_eq!((app.current.view.y, app.current.view.selection), before);
        }
    }

    #[test]
    fn ctrl_c_copies_a_rows_then_the_pages_selection_then_the_link_then_the_address() {
        let mut app = app(site());
        typed(&mut app, "example.org");
        key(&mut app, "Tab");
        assert_eq!(copied(&mut app), ["https://example.org/a"]);
        app.drag_from(point(&app, 0, 0), point(&app, 0, 2));
        assert_eq!(app.current.view.focus, None, "the selection replaces it");
        assert_eq!(copied(&mut app), ["to"]);
        key(&mut app, "C-l");
        assert_eq!(copied(&mut app), ["https://example.org/"], "the row's");
        key(&mut app, "Escape");
        assert_eq!(copied(&mut app), ["to"]);
        key(&mut app, "Tab");
        assert_eq!(app.current.view.selection, None, "the link replaces it");
        assert_eq!(copied(&mut app), ["https://example.org/a"]);
        key(&mut app, "C-a");
        assert_eq!(copied(&mut app), ["to a mail"]);
        key(&mut app, "Escape");
        assert_eq!(app.current.view.selection, None);
        assert_eq!(copied(&mut app), ["https://example.org/"], "the page's");
    }

    #[test]
    fn navigation_clears_the_selection_and_a_press_held_over_it() {
        let mut app = two_paragraphs();
        key(&mut app, "C-a");
        assert!(app.current.view.selection.is_some());
        typed(&mut app, "example.org/a");
        assert_eq!(app.current.view.selection, None);
        key(&mut app, "M-Left");
        settle(&mut app);
        assert_eq!(app.title(), "https://example.org/t - td-web");
        assert_eq!(app.current.view.selection, None, "not kept in the history");
        // A page arriving under a held press is not dragged over.
        app.mouse(PointerPhase::Press, point(&app, 0, 0), false);
        key(&mut app, "C-r");
        settle(&mut app);
        app.mouse(PointerPhase::Move, point(&app, 2, 3), false);
        app.mouse(PointerPhase::Release, point(&app, 2, 3), false);
        assert_eq!(app.current.view.selection, None);
        assert!(app.loading.is_none());
    }

    #[test]
    fn a_selection_past_the_copy_bound_is_not_copied() {
        let line = "x".repeat(99);
        let lines = MAX_COPY / 100 + 1;
        let body = format!("{line}\n").repeat(lines);
        let mut app = app(site().page("https://example.org/big", "text/plain", &body));
        typed(&mut app, "example.org/big");
        key(&mut app, "C-a");
        assert_eq!(copied(&mut app), Vec::<String>::new());
        assert_eq!(
            app.status_text(),
            format!("not copied: the selection is past {} MiB", MAX_COPY >> 20)
        );
        // Up to the last line's start, it is within the bound. (The newline
        // before that start is not copied: see
        // `shift_keys_step_by_scalar_word_and_paragraph`.)
        key(&mut app, "S-Up");
        let copy = copied(&mut app);
        let within = (lines - 1) * 100;
        assert!(copy[0].len() <= MAX_COPY);
        assert_eq!(copy[0].trim_end_matches('\n'), &body[..within - 1]);
    }

    #[test]
    fn find_selects_its_match_and_shift_keys_extend_it() {
        let page = "<p>alpha beta gamma</p><p>delta</p>";
        let mut app = app(site().page("https://example.org/f", "text/html", page));
        typed(&mut app, "example.org/f");
        key(&mut app, "/");
        for c in "beta".chars() {
            key(&mut app, &c.to_string());
        }
        assert_eq!(copied(&mut app), ["beta"], "from the find row");
        key(&mut app, "Escape");
        for (chord, copy) in [
            ("S-Right", "beta "),
            ("S-Left", "beta"),
            ("S-Up", "alpha "),
            ("S-Up", "alpha "),
            ("S-Right", "lpha "),
        ] {
            key(&mut app, chord);
            assert_eq!(copied(&mut app), [copy], "{chord}");
        }
        // With nothing selected, from the first line shown, or from the
        // focused link.
        key(&mut app, "Escape");
        key(&mut app, "S-Right");
        assert_eq!(copied(&mut app), ["a"]);
        let mut app = app_over(Arc::new(site()));
        typed(&mut app, "example.org");
        key(&mut app, "Tab");
        key(&mut app, "Tab");
        key(&mut app, "C-S-Right");
        assert_eq!(copied(&mut app), ["mail"]);
    }

    /// The keys move the selection's end by DESIGN.md §8: a scalar, from
    /// a paragraph's end to the next one's start a step; to the end of
    /// the word after or the start of the one before, within the
    /// paragraph; to the paragraph's end, then the next one's; and a
    /// selection to a paragraph's start copies the newline before it.
    #[test]
    fn shift_keys_step_by_scalar_word_and_paragraph() {
        let page = "<p>alpha beta gamma</p><p>delta</p>";
        let mut app = app(site().page("https://example.org/f", "text/html", page));
        typed(&mut app, "example.org/f");
        app.drag_from(point(&app, 0, 6), point(&app, 0, 10));
        assert_eq!(copied(&mut app), ["beta"]);
        for (chord, copy) in [
            ("S-Right", "beta "),
            ("C-S-Right", "beta gamma"),
            ("S-Right", "beta gamma\n"),
            ("S-Left", "beta gamma"),
            ("S-Down", "beta gamma\ndelta"),
            ("S-Up", "beta gamma\n"),
            ("S-Left", "beta gamma"),
            ("C-S-Left", "beta "),
        ] {
            key(&mut app, chord);
            assert_eq!(copied(&mut app), [copy], "{chord}");
        }
    }

    /// A line that is not wrapped is laid whole, past the pane's edge, and
    /// a triple click copies it whole.
    #[test]
    fn a_line_not_wrapped_copies_its_kept_text_past_the_panes_edge() {
        let page = format!("<pre>{}END</pre><p>after</p>", "x".repeat(300));
        let mut app = app(site().page("https://example.org/pre", "text/html", &page));
        typed(&mut app, "example.org/pre");
        let (left, right) = text::horizontal(&laid(&app).lines()[0]);
        assert_eq!(right - left, (303 * CELL_WIDTH) as f64);
        let at = point(&app, 0, 5);
        for ms in [1000, 1100, 1200] {
            app.click_at(at, ms);
        }
        let whole = format!("{}END", "x".repeat(300));
        assert_eq!(copied(&mut app), std::slice::from_ref(&whole));
        // A drag to the pane's right edge selects to the scalar there;
        // scrolled across, the rest.
        let pane = app.pane();
        let right = pane.rect.x + i64::from(pane.rect.width) - 1;
        app.drag_from(point(&app, 0, 0), (right, at.1));
        let partly = copied(&mut app);
        assert!(partly[0].len() < 300 && partly[0].len() > 50, "{partly:?}");
        key(&mut app, "End");
        for _ in 0..100 {
            key(&mut app, "Right");
        }
        app.shift_click(point(&app, 0, 303));
        assert_eq!(copied(&mut app), [whole]);
    }

    /// The pinned faces' directories for `family`: the image's and the
    /// XDG data home's, never a host's packaged faces.
    fn pinned(family: td_ui::face_file::Family) -> Vec<td_ui::face_file::Place> {
        family
            .host_places()
            .into_iter()
            .filter(|place| place.depth == 0)
            .collect()
    }

    /// The shapes `measure_window` lays beside the corpus: td-layout's
    /// 2 MiB shapes, td-html's hostile ones, hostile sheets and many faces
    /// and sizes on one page.
    fn shapes() -> Vec<(&'static str, String)> {
        const MOST: usize = 2 << 20;
        let filled = |head: &str, unit: &str| {
            let mut out = String::from(head);
            while out.len() + unit.len() <= MOST {
                out.push_str(unit);
            }
            while out.len() < MOST {
                out.push('x');
            }
            out
        };
        let paragraphs = "<p>text".repeat(5000);
        let mut not = String::from("<style>");
        for n in 0..5000 {
            not.push_str(&format!(":not(.c{n}) {{ margin: 0 }}"));
        }
        not.push_str("</style>");
        not.push_str(&paragraphs);
        let var = format!(
            "<style>:root {{ --v: {} }} * {{ margin-left: var(--v) }}</style>{paragraphs}",
            "a ".repeat(30_000)
        );
        let custom = |bytes: usize| {
            let mut custom = String::from("<style>:root {");
            let mut n = 0;
            while custom.len() < bytes {
                custom.push_str(&format!("--p{n}: {};", "y".repeat(200)));
                n += 1;
            }
            custom.push_str("}</style>");
            custom.push_str(&paragraphs);
            custom
        };
        let mut faces = String::new();
        for family in ["serif", "sans-serif", "monospace"] {
            for style in ["normal", "italic"] {
                for weight in ["normal", "bold"] {
                    for size in (6..=200).step_by(2) {
                        faces.push_str(&format!(
                            "<span style=\"font: {style} {weight} {size}px {family}\">\
                             Quick brown fox {size} </span>"
                        ));
                    }
                }
            }
        }
        vec![
            ("2 MiB prose", filled("<p>", "words here ")),
            ("2 MiB word", filled("<p>", "x")),
            ("2 MiB blocks", filled("<body>", "<p>abcdefghijklmnop</p>")),
            (
                "one-letter paragraphs in 62 quotes",
                filled(&"<blockquote>".repeat(62), "<p>a"),
            ),
            ("list items in 62", filled(&"<ul><li>".repeat(62), "<li>a")),
            ("5,000 universal :not() rules", not),
            ("a var() of 30,000 tokens on every element", var),
            ("1.5 MiB of custom properties", custom(3 << 19)),
            ("0.9 MiB of custom properties", custom(900 << 10)),
            ("many families and sizes", faces),
            (
                "30 lines of 60,000 scalars at 6px",
                format!(
                    "<pre style=\"font-size:6px\">{}</pre>",
                    format!("{}\n", "a".repeat(60_000)).repeat(30)
                ),
            ),
            (
                "500,000 lines of no height",
                format!("<pre style=line-height:0>{}</pre>", "a\n".repeat(500_000)),
            ),
            (
                "2,000 stacked boxes",
                format!(
                    "<style>div{{height:3000px;margin-bottom:-3000px;background:#123456}}</style>{}",
                    "<div></div>".repeat(2000)
                ),
            ),
        ]
    }

    /// The process's resident peak, VmHWM, in MiB.
    fn resident_peak() -> f64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        let kib: f64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        kib / 1024.0
    }

    /// Waits as long as `done` takes, polling.
    fn wait(app: &mut App, mut done: impl FnMut(&App) -> bool) {
        for _ in 0..600_000 {
            app.poll(0);
            if done(app) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        panic!("waited a minute");
    }

    /// The window over the pinned faces at 1920x1200 at scale one and
    /// 3840x2160 at two: each page of `TD_WEB_CORPUS` (captured to
    /// scratch, never committed) and each of `shapes` made, painted whole
    /// twice, laid out again two thirds as wide and painted; then, with
    /// the last page shown, the largest made beside it. `TD_WEB_ONLY`
    /// names one page or shape and `TD_WEB_SCALE` one scale, so a process
    /// of its own reports its resident peak. A corpus with a `pages.tsv`
    /// (`fetch::tests::Corpus`) is asked for at its pages' own URLs, its
    /// sheets with them, each answer taking its captured time under
    /// `TD_WEB_REPLAY`, and `TD_WEB_STYLE_WAIT` milliseconds in place of
    /// `STYLE_WAIT`; the URLs asked for and not captured are written to
    /// its `missing.txt`. Release build: `XDG_DATA_HOME=<install> cargo
    /// test --release measure_window -- --ignored --nocapture`.
    #[test]
    #[ignore = "host measurement: the pinned faces, TD_WEB_CORPUS, release build"]
    fn measure_window() {
        use std::time::Instant;
        use td_ui::face_file::Family;
        let mono = td_ui::pinned_face::load_in(&pinned(Family::MONO)).unwrap();
        let faces = td_ui::pinned_face::prose_in(&pinned(Family::SANS))
            .unwrap()
            .with_mono(&mono)
            .unwrap();
        let font = td_ui::font::pinned().unwrap();
        let mut pages: Vec<(String, String)> = Vec::new();
        let dir = std::env::var_os("TD_WEB_CORPUS").map(PathBuf::from);
        let corpus = dir
            .as_deref()
            .and_then(crate::fetch::tests::Corpus::read)
            .map(Arc::new);
        if let Some(corpus) = &corpus {
            pages.extend(corpus.pages.iter().cloned());
        } else if let Some(dir) = &dir {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|e| e == "html"))
                .collect();
            names.sort();
            for path in names {
                let bytes = std::fs::read(&path).unwrap();
                let name = path.file_stem().unwrap().to_string_lossy().into_owned();
                pages.push((name, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
        if corpus.is_none() {
            pages.extend(shapes().into_iter().map(|(n, t)| (n.to_string(), t)));
        }
        let only = std::env::var("TD_WEB_ONLY").ok();
        pages.retain(|(name, _)| only.as_ref().is_none_or(|only| name == only));
        let scales: Vec<(usize, usize, u8)> = match std::env::var("TD_WEB_SCALE").as_deref() {
            Ok("1") => vec![(1920, 1200, 1)],
            Ok("2") => vec![(3840, 2160, 2)],
            _ => vec![(1920, 1200, 1), (3840, 2160, 2)],
        };
        // A shape's address is its index; a corpus page's its URL.
        let mut table = Table::default();
        let mut addresses = Vec::new();
        for (n, (_, text)) in pages.iter().enumerate() {
            let url = corpus
                .as_ref()
                .filter(|c| c.pages.iter().any(|(_, url)| url == text));
            if url.is_some() {
                addresses.push(text.clone());
                continue;
            }
            addresses.push(format!("example.org/{n}"));
            table = table.page(&format!("https://example.org/{n}"), "text/html", text);
        }
        let table: crate::fetch::Shared = match &corpus {
            Some(corpus) => corpus.clone(),
            None => Arc::new(table),
        };
        let style_wait = std::env::var("TD_WEB_STYLE_WAIT")
            .ok()
            .map(|ms| std::time::Duration::from_millis(ms.parse().unwrap()));
        for (width, height, scale) in scales {
            let surface = Surface::new(width, height, Scale::new(scale).unwrap()).unwrap();
            let mut pixels = vec![0u8; width * height * 4];
            for (n, (name, _)) in pages.iter().enumerate() {
                let mut app = App::new(table.clone(), surface, Some(faces.data().clone())).unwrap();
                if let Some(style_wait) = style_wait {
                    app.style_wait = style_wait;
                }
                if let Ok(slots) = std::env::var("TD_WEB_PICTURE_SLOTS") {
                    app.picture_slots = slots.parse().unwrap();
                }
                if let Ok(term) = std::env::var("TD_WEB_PICTURES_TERM") {
                    app.pictures_term = term.parse::<usize>().unwrap() << 20;
                }
                let alone = app.renderer.budget().used();
                type_address(&mut app, &addresses[n]);
                let started = Instant::now();
                let mut styles = None;
                wait(&mut app, |app| {
                    if styles.is_none() && app.status_text().starts_with("loading styles") {
                        styles = Some(Instant::now());
                    }
                    app.loading.is_none()
                });
                let made = started.elapsed();
                let waited = styles.map(|styles| styles.elapsed());
                // Its pictures, as they come: how many settles laid them
                // and when the last was laid.
                let shown = Instant::now();
                let (mut settles, mut settled) = (0, 0);
                let (mut relaying, mut relaid) = (None, std::time::Duration::ZERO);
                wait(&mut app, |app| {
                    let pictures = app.current.pictures.as_ref();
                    let now = pictures.map_or(0, Pictures::settled);
                    if now != settled {
                        settled = now;
                        settles += 1;
                    }
                    match (relaying, app.current.relayout.is_some()) {
                        (None, true) => relaying = Some(Instant::now()),
                        (Some(since), false) => {
                            relaid += since.elapsed();
                            relaying = None;
                        }
                        _ => {}
                    }
                    !pictures.is_some_and(Pictures::busy)
                        && app.current.relayout.is_none()
                        && !app.current.again
                });
                if let Some(pictures) = app.current.pictures.as_ref() {
                    let why: Vec<_> = (0..td_page::inline::MAX_PICTURES)
                        .filter_map(|at| pictures.refused(at))
                        .collect();
                    println!(
                        "{name} at {scale}: pictures {:?}, refused {why:?}, laid by {settles} \
                         settles taking {relaid:.1?}, the last {:.1?} after the page, the term \
                         holding {:.2} MiB",
                        pictures.count(|node| drawn_in(app.current.laid(), node)),
                        shown.elapsed(),
                        pictures.term().used() as f64 / 1048576.0,
                    );
                }
                let held = app.renderer.budget().used() - alone;
                if let Some(sheets) = app.current.doc.page().and_then(|p| p.sheets.as_ref()) {
                    println!(
                        "{name}: {} sheets linked and imported, {:?}, {:.1} KiB held, \
                         waited for them {waited:.1?}",
                        sheets.taken(),
                        sheets.tally(),
                        sheets.bytes() as f64 / 1024.0,
                    );
                }
                let Some(laid) = app.current.laid().and_then(|l| l.try_clone().ok()) else {
                    println!("{name} at {scale}: no page ({})", app.status_text());
                    continue;
                };
                let rung = app.current.doc.page().map(|page| page.rung);
                let mut paint = |app: &mut App, faces: &mut Faces| {
                    let started = Instant::now();
                    let mut raster =
                        Raster::new(&mut pixels, &font, app.surface, app.surface.width * 4)
                            .unwrap()
                            .with_prose(Some(faces));
                    app.paint(&mut raster, app.surface).unwrap();
                    started.elapsed()
                };
                let mut faces = faces.clone();
                let cold = paint(&mut app, &mut faces);
                let warm = paint(&mut app, &mut faces);
                let narrower =
                    Surface::new(width * 2 / 3, height, Scale::new(scale).unwrap()).unwrap();
                let started = Instant::now();
                app.input(Input::Resize(narrower), &mut Board::default());
                wait(&mut app, |app| {
                    app.current.relayout.is_none() && !app.current.again
                });
                let relaid = started.elapsed();
                let narrow = paint(&mut app, &mut faces);
                println!(
                    "{name} at {width}x{height}: {rung:?}, {} lines, made {made:.1?}, \
                     painted {cold:.1?} cold / {warm:.1?} warm, relaid {relaid:.1?} \
                     ({}), painted {narrow:.1?}, held {:.1} MiB, page_bytes {:.1} MiB, \
                     status \"{}\", resident peak {:.1} MiB",
                    laid.layout.line_count,
                    if app.current.kept { "old kept" } else { "ok" },
                    held as f64 / 1048576.0,
                    laid.layout.page_bytes as f64 / 1048576.0,
                    app.status_text(),
                    resident_peak(),
                );
                drop(laid);
                // The largest made beside it, when asked for.
                if let Ok(beside) = std::env::var("TD_WEB_BESIDE") {
                    let other = pages.iter().position(|(name, _)| *name == beside);
                    if let Some(other) = other {
                        type_address(&mut app, &addresses[other]);
                        wait(&mut app, |app| app.loading.is_none());
                        let _ = paint(&mut app, &mut faces);
                        println!(
                            "  then {beside} made beside it: status \"{}\", resident peak {:.1} MiB",
                            app.status_text(),
                            resident_peak()
                        );
                    }
                }
            }
        }
        if let (Some(corpus), Some(dir)) = (&corpus, &dir) {
            println!("{} URLs asked for and not captured", corpus.missing(dir));
        }
    }

    // Over the pinned faces, read only where ./install-fonts and the
    // image put them; it fails without them and is ignored unless asked
    // for: `XDG_DATA_HOME=<an install> cargo test -- --ignored`.
    #[test]
    #[ignore = "needs the pinned faces: ./install-fonts, or XDG_DATA_HOME at an install"]
    fn over_the_pinned_faces_a_page_is_laid_hit_found_and_drawn_by_pixel() {
        use td_ui::face_file::Family;
        let mono = td_ui::pinned_face::load_in(&pinned(Family::MONO))
            .unwrap_or_else(|why| panic!("the pinned monospace face is not installed: {why}"));
        let faces = td_ui::pinned_face::prose_in(&pinned(Family::SANS))
            .unwrap_or_else(|why| panic!("the pinned prose faces are not installed: {why}"))
            .with_mono(&mono)
            .unwrap();
        let table = site().page(
            "https://example.org/p",
            "text/html",
            "<p>iiii mmmm <a href=\"/a\">a link</a> after</p><pre>i  m\nmm i</pre>",
        );
        let mut app = App::new(Arc::new(table), surface(800), Some(faces.data().clone())).unwrap();
        typed(&mut app, "example.org/p");
        assert!(app.metrics.proportional());
        assert_eq!(app.metrics.line().height, 22);
        assert_eq!(line_text(&app, 0), "iiii mmmm a link after");
        // Each scalar's extent on a line, replayed through the layout's
        // metrics, in the window's pixels.
        let extents = |app: &mut App, at: usize| {
            let pane = app.pane();
            let frame = app.current.view.frame(&pane);
            let (laid, measure) =
                measure_of(&app.current.doc, &mut app.current.measure, &app.renderer).unwrap();
            let line = &laid.lines()[at];
            let mut out = Vec::new();
            for f in line.fragments.iter() {
                text::extents(&laid, measure, line, f, |e| {
                    let x = frame.x + (e.x * pane.density()).round() as i64;
                    let end = frame.x + ((e.x + e.width) * pane.density()).round() as i64;
                    out.push((x, end, e.shown));
                });
            }
            out
        };
        let first = extents(&mut app, 0);
        let shown: String = first.iter().map(|&(_, _, c)| c).collect();
        assert_eq!(shown, "iiii mmmm a link after");
        let advance = |at: usize| first[at].1 - first[at].0;
        assert!(
            advance(0) * 2 < advance(5),
            "i {} m {}",
            advance(0),
            advance(5)
        );
        // The pointer over the link names it; past it, nothing.
        let y = point(&app, 0, 0).1;
        let (start, end) = (first[10].0, first[15].1);
        app.motion(Some(((start + end) / 2, y)));
        assert_eq!(app.status_text(), "https://example.org/a");
        app.motion(Some((end + 2, y)));
        assert_eq!(app.hover, None);
        // A drag selects by the glyphs' pixels: from the left half of the
        // first 'm' to the left half of the space after the last; and a
        // double click on an 'i' selects its word.
        let pen = |at: usize| first[at].0 + 1;
        app.drag_from((pen(5), y), (pen(9), y));
        assert_eq!(copied(&mut app), ["mmmm"]);
        app.click_at((pen(2), y), 1000);
        app.click_at((pen(2), y), 1100);
        assert_eq!(copied(&mut app), ["iiii"]);
        // A match is painted over its glyphs' pixels.
        key(&mut app, "/");
        for c in "after".chars() {
            key(&mut app, &c.to_string());
        }
        assert_eq!(app.current.view.hits().len(), 1);
        let marked: Vec<(i64, char)> = painted(&mut app)
            .into_iter()
            .filter(|&(_, _, selected)| selected)
            .map(|(x, c, _)| (x, c))
            .collect();
        let after: String = marked.iter().map(|&(_, scalar)| scalar).collect();
        assert_eq!(after, "after");
        assert_eq!(marked[0].0, first[17].0);
        key(&mut app, "Escape");
        // A preformatted line is in the monospace face, one advance a
        // glyph.
        let pre = extents(&mut app, 1);
        let steps: Vec<i64> = pre.iter().map(|&(x, end, _)| end - x).collect();
        let (low, high) = (steps.iter().min().unwrap(), steps.iter().max().unwrap());
        assert!(high - low <= 1, "{steps:?}");
        // Serif measures otherwise than Sans.
        let sans = text::horizontal(&laid(&app).lines()[0]);
        key(&mut app, "F8");
        relaid(&mut app);
        assert_eq!(laid(&app).want.body, TextFamily::Serif);
        assert_ne!(text::horizontal(&laid(&app).lines()[0]), sans);
        // And the window's raster, lent the same faces, draws it.
        let mut faces = faces;
        let font = td_ui::font::pinned().unwrap();
        let surface = app.surface;
        let page = app.page_rect();
        let left = page.x + app.pane().inset;
        let mut pixels = vec![0u8; surface.width * surface.height * 4];
        {
            let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4)
                .unwrap()
                .with_prose(Some(&mut faces));
            app.paint(&mut raster, surface).unwrap();
        }
        let row = |y: i64| {
            let start = (y as usize * surface.width + left as usize) * 4;
            pixels[start..start + 200 * 4].to_vec()
        };
        let top = point(&app, 0, 0).1 - 1;
        let ink = (top..top + 22).any(|y| {
            let row = row(y);
            row.chunks(4).any(|pixel| pixel != &row[..4])
        });
        assert!(ink, "the first line is drawn");
    }

    /// Scale four represents quarter-pixel font sizes exactly. Keep the
    /// CSS width fixed so a changed break cannot be caused by a resize.
    #[test]
    #[ignore = "needs the pinned faces in XDG_DATA_HOME"]
    fn measure_fractional_font_wraps_at_4k() {
        use td_ui::face_file::Family;
        let mut faces = td_ui::pinned_face::prose_in(&pinned(Family::SANS)).unwrap();
        let font = td_ui::font::pinned().unwrap();
        let mut runs = Vec::new();
        for scale in [2, 4] {
            let surface = Surface::new(3840, 2160, Scale::new(scale).unwrap()).unwrap();
            let mut markup = String::from("<style>p{margin:0;line-height:20px}</style>");
            for width in (280..=600).step_by(8) {
                markup.push_str(&format!(
                    "<p style='width:{width}px;font-size:15.25px'>Read the changes carefully and check the tests before merging.</p>"
                ));
            }
            let table = Table::default().page("https://example.org/rounding", "text/html", &markup);
            let mut app = App::new(Arc::new(table), surface, Some(faces.data().clone())).unwrap();
            typed(&mut app, "example.org/rounding");
            assert!(app.metrics.proportional());
            assert_eq!(laid(&app).want.scale, scale);
            let mut pixels = vec![0; surface.width * surface.height * 4];
            let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4)
                .unwrap()
                .with_prose(Some(&mut faces));
            app.paint(&mut raster, surface).unwrap();
            let lines: Vec<_> = (0..laid(&app).lines().len())
                .map(|line| line_text(&app, line))
                .filter(|line| line.starts_with("Read "))
                .collect();
            assert_eq!(lines.len(), 41);
            runs.push(lines);
        }
        let changed = runs[0].iter().zip(&runs[1]).filter(|(a, b)| a != b).count();
        eprintln!("4K 15.25px: first line changed at {changed} of 41 widths");
        assert!(changed <= 3, "more widths changed than the pinned baseline");
    }

    fn layout_matches_window(mut faces: Option<Faces>) {
        let table = site().page(
            "https://example.org/geometry",
            "text/html",
            "<p style='font-size:19px;line-height:normal'>Wide words with iiii and mmmm wrap across the narrower page at scale two.</p>",
        );
        let proportional = faces.is_some();
        let mut app = App::new(
            Arc::new(table),
            surface(800),
            faces.as_ref().map(Faces::data).cloned(),
        )
        .unwrap();
        typed(&mut app, "example.org/geometry");
        let font = td_ui::font::pinned().unwrap();
        for zoom in [1, 2] {
            let surface = Surface::new(
                if zoom == 1 { 800 } else { 420 },
                600,
                Scale::new(zoom).unwrap(),
            )
            .unwrap();
            if zoom == 2 {
                app.input(Input::Resize(surface), &mut Board::default());
                relaid(&mut app);
            }
            let mut pixels = vec![0; surface.width * surface.height * 4];
            let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4)
                .unwrap()
                .with_prose(faces.as_mut());
            let (laid, replay) =
                measure_of(&app.current.doc, &mut app.current.measure, &app.renderer).unwrap();
            assert_eq!(laid.want.scale, zoom);
            if zoom == 1 {
                assert_eq!(laid.lines().len(), 1);
            } else {
                assert!(laid.lines().len() > 1);
            }
            let size = td_page::fonts::size(19.0, surface.scale);
            let scale = surface.scale.value() as f64;
            let metrics = raster.metrics();
            assert_eq!(metrics.proportional(), proportional);
            assert_eq!(app.metrics.proportional(), proportional);
            let ink_line = metrics.line_at(size);
            for line in laid.lines() {
                assert_eq!(line.height * scale, f64::from(ink_line.height));
                assert_eq!(line.baseline * scale, f64::from(ink_line.baseline));
                for fragment in line.fragments.iter() {
                    let mut pen = fragment.x;
                    assert!(text::extents(&laid, replay, line, fragment, |e| {
                        assert_eq!(e.x, pen);
                        let device = metrics.advance_at(
                            size,
                            TextFamily::Sans,
                            td_ui::atlas::Style::Regular,
                            e.shown,
                        );
                        let width = (f64::from(device) / scale).round() / 64.0;
                        assert_eq!(e.width, width);
                        pen += width;
                    }));
                    assert_eq!(pen, fragment.x + fragment.width);
                }
            }
            app.paint(&mut raster, surface).unwrap();
        }
    }

    #[test]
    fn bitmap_layout_and_relayout_match_window_geometry() {
        layout_matches_window(None);
    }

    #[test]
    #[ignore = "needs the pinned faces: ./install-fonts, or XDG_DATA_HOME at an install"]
    fn pinned_layout_and_relayout_match_window_geometry() {
        use td_ui::face_file::Family;
        let faces = td_ui::pinned_face::prose_in(&pinned(Family::SANS)).unwrap();
        layout_matches_window(Some(faces));
    }

    // Stylesheets (DESIGN.md §10, "Subresources"), through the injected
    // fetcher.

    /// Answers from a table, recording each request as it starts and
    /// holding those to `held` URLs until the test releases one.
    struct Gate {
        table: Table,
        held: Vec<String>,
        started: Mutex<Vec<String>>,
        release: Mutex<mpsc::Receiver<()>>,
        /// URLs held apart, each released by its own sender.
        apart: Vec<(String, Mutex<mpsc::Receiver<()>>)>,
    }

    impl Fetcher for Gate {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            self.started.lock().unwrap().push(url.into());
            if let Some((_, release)) = self.apart.iter().find(|(apart, _)| apart == url) {
                let _ = release.lock().unwrap().recv();
            } else if self.held.iter().any(|held| held == url) {
                let _ = self.release.lock().unwrap().recv();
            }
            self.table.get(url, ask, cookie)
        }
    }

    fn gate(table: Table, held: &[&str]) -> (Arc<Gate>, mpsc::Sender<()>) {
        let (gate, release, _) = gate_apart(table, held, &[]);
        (gate, release)
    }

    /// How many requests `gate` has seen start.
    fn out(gate: &Gate) -> usize {
        gate.started.lock().unwrap().len()
    }

    /// `gate`, with each of `apart` held until its own sender releases
    /// it.
    fn gate_apart(
        table: Table,
        held: &[&str],
        apart: &[&str],
    ) -> (Arc<Gate>, mpsc::Sender<()>, Vec<mpsc::Sender<()>>) {
        let (release, released) = mpsc::channel();
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        for url in apart {
            let (send, receive) = mpsc::channel();
            senders.push(send);
            receivers.push((url.to_string(), Mutex::new(receive)));
        }
        let gate = Arc::new(Gate {
            table,
            held: held.iter().map(|url| url.to_string()).collect(),
            started: Mutex::new(Vec::new()),
            release: Mutex::new(released),
            apart: receivers,
        });
        (gate, release, senders)
    }

    fn started(gate: &Gate) -> Vec<String> {
        gate.started.lock().unwrap().clone()
    }

    /// The page's status row with no message over it.
    fn notes(app: &mut App) -> String {
        app.message = None;
        app.status_text().into_owned()
    }

    /// Waits for every subresource fetch to end.
    fn slots_free(app: &App) {
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline {
            if app.slots.out() == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("a subresource fetch did not end");
    }

    #[test]
    fn linked_and_imported_sheets_apply_in_cascade_order() {
        let table = Table::default()
            .page(
                "https://example.org/",
                "text/html",
                "<link rel=stylesheet href=/a.css>\
                 <style>@import 'b.css'; .two{display:inline} .three{display:none}</style>\
                 <link rel=stylesheet href=c.css>\
                 <span class=one>1</span><span class=two>2</span><span class=three>3</span>",
            )
            .sheet(
                "https://example.org/a.css",
                "@import 'i.css'; .one{display:none}",
            )
            .sheet(
                "https://example.org/i.css",
                ".one{display:inline} .two{display:none}",
            )
            .sheet("https://example.org/b.css", ".three{display:inline}")
            .sheet("https://example.org/c.css", ".three{display:inline}");
        let table = Arc::new(table);
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        // i.css comes before a.css, which hides one; the style element
        // shows two after i.css hid it, and c.css shows three again.
        assert_eq!(page_text(&app), "23");
        let asked = table.asked.lock().unwrap().clone();
        let sheets: Vec<_> = asked
            .iter()
            .filter(|(url, _)| url.ends_with(".css"))
            .collect();
        assert_eq!(sheets.len(), 4, "{asked:?}");
        for (_, ask) in sheets {
            assert_eq!(
                *ask,
                Ask {
                    public: true,
                    accept: "text/css,*/*;q=0.1",
                    limit: 1 << 20,
                    deadline: ask.deadline,
                }
            );
            // Within the page's STYLE_WAIT.
            assert!(ask.deadline.is_some());
        }
        assert_eq!(notes(&mut app), "");
        // Kept for a new environment: a resize compiles them again.
        resize(&mut app, 600);
        assert_eq!(page_text(&app), "23");
        // And F9 leaves them out, then takes them again.
        key(&mut app, "F9");
        relaid(&mut app);
        assert_eq!(page_text(&app), "123");
        key(&mut app, "F9");
        relaid(&mut app);
        assert_eq!(page_text(&app), "23");
    }

    #[test]
    fn every_sheet_is_fetched_and_applied_only_where_its_chains_media_match() {
        let table = Table::default()
            .page(
                "https://example.org/",
                "text/html",
                "<link rel=stylesheet href=p.css media=print>\
                 <link rel=stylesheet href=m.css media='screen'>\
                 <span class=x>x</span><span class=y>y</span><span class=z>z</span>",
            )
            .sheet("https://example.org/p.css", ".x{display:none}")
            .sheet(
                "https://example.org/m.css",
                "@import 'n.css' print; @import url(o.css) screen and (min-width: 1px);",
            )
            .sheet("https://example.org/n.css", ".y{display:none}")
            .sheet("https://example.org/o.css", ".z{display:none}");
        let table = Arc::new(table);
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        assert_eq!(page_text(&app), "xy");
        let urls = table.urls();
        for sheet in ["p.css", "m.css", "n.css", "o.css"] {
            assert!(urls.iter().any(|url| url.ends_with(sheet)), "{urls:?}");
        }
    }

    #[test]
    fn imports_nest_four_deep_and_the_count_is_bounded() {
        let mut table = Table::default().page(
            "https://example.org/",
            "text/html",
            "<link rel=stylesheet href=/0.css>\
             <b class=c0>0</b><b class=c1>1</b><b class=c2>2</b><b class=c3>3</b>\
             <b class=c4>4</b><b class=c5>5</b>",
        );
        for n in 0..6 {
            table = table.sheet(
                &format!("https://example.org/{n}.css"),
                &format!("@import '/{}.css'; .c{n}{{display:none}}", n + 1),
            );
        }
        let table = Arc::new(table);
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        // 0.css links, 1.css to 4.css import four deep; 5.css is past.
        assert_eq!(page_text(&app), "5");
        assert!(!table.urls().iter().any(|url| url.ends_with("/5.css")));
        assert_eq!(
            notes(&mut app),
            "1 of the page's style sheets was not applied"
        );
        // MAX_SHEET_FETCHES linked; one more is not fetched.
        let mut markup = String::new();
        let mut table = Table::default();
        for n in 0..=td_page::gather::MAX_SHEET_FETCHES {
            markup.push_str(&format!("<link rel=stylesheet href=/s{n}.css>"));
            table = table.sheet(&format!("https://example.org/s{n}.css"), "");
        }
        markup.push_str("<p>shown");
        let table = Arc::new(table.page("https://example.org/", "text/html", &markup));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        assert_eq!(page_text(&app), "shown");
        let fetched = table.urls().iter().filter(|u| u.ends_with(".css")).count();
        assert_eq!(fetched, td_page::gather::MAX_SHEET_FETCHES);
        assert_eq!(
            notes(&mut app),
            "1 of the page's style sheets was not applied"
        );
    }

    #[test]
    fn sheets_past_the_byte_bounds_are_left_out() {
        let big = format!(".a{{display:none}}{}", " ".repeat(1 << 20));
        // A byte of windows-1252 decodes to two of UTF-8 here: within the
        // service's limit, past td-css's once decoded.
        let mut wide = b".b{display:none}".to_vec();
        wide.extend(std::iter::repeat_n(0xe9u8, (1 << 20) - wide.len()));
        let near = format!(".c{{display:none}}/*{}*/", "x".repeat(900 << 10));
        let mut table = Table::default()
            .sheet("https://example.org/big.css", &big)
            .reply(
                "https://example.org/wide.css",
                200,
                &[("content-type", "text/css; charset=windows-1252")],
                &wide,
            );
        let mut markup =
            String::from("<link rel=stylesheet href=big.css><link rel=stylesheet href=wide.css>");
        // Five of 0.9 MiB pass the 4 MiB a page's sheets hold together.
        for n in 0..5 {
            markup.push_str(&format!("<link rel=stylesheet href=n{n}.css>"));
            table = table.sheet(&format!("https://example.org/n{n}.css"), &near);
        }
        markup.push_str("<b class=a>a</b><b class=b>b</b><b class=c>c</b>");
        let table = table.page("https://example.org/", "text/html", &markup);
        let mut app = app(table);
        typed(&mut app, "example.org");
        assert_eq!(page_text(&app), "ab");
        assert_eq!(
            notes(&mut app),
            "3 of the page's style sheets were not applied"
        );
    }

    #[test]
    fn mixed_content_404s_and_wrong_types_are_noted_and_data_sheets_applied() {
        let table = Table::default()
            .page(
                "https://example.org/",
                "text/html",
                "<link rel=stylesheet href=/r.css><link rel=stylesheet href=/missing.css>\
                 <link rel=stylesheet href=/plain.css><link rel=stylesheet href=http://example.org/h.css>\
                 <link rel=stylesheet href='data:text/css,.d%7Bdisplay:none%7D'>\
                 <b class=r>r</b><b class=m>m</b><b class=p>p</b><b class=h>h</b><b class=d>d</b>",
            )
            .redirect("https://example.org/r.css", "http://example.org/r.css")
            .sheet("http://example.org/r.css", ".r{display:none}")
            .reply(
                "https://example.org/missing.css",
                404,
                &[("content-type", "text/css")],
                b".m{display:none}",
            )
            .page("https://example.org/plain.css", "text/plain", ".p{display:none}")
            .sheet("http://example.org/h.css", ".h{display:none}");
        let table = Arc::new(table);
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        assert_eq!(page_text(&app), "rmph");
        let urls = table.urls();
        assert!(
            !urls.iter().any(|url| url.starts_with("http://")),
            "no http hop is asked: {urls:?}"
        );
        assert!(!urls.iter().any(|url| url.starts_with("data:")));
        assert_eq!(
            notes(&mut app),
            "4 of the page's style sheets were not applied"
        );
    }

    #[test]
    fn a_sheet_past_style_wait_is_late_and_a_reload_asks_for_it_again() {
        let table = Table::default()
            .page(
                "https://example.org/",
                "text/html",
                "<link rel=stylesheet href=slow.css><b class=s>slow</b>",
            )
            .sheet("https://example.org/slow.css", ".s{display:none}");
        let (gate, release) = gate(table, &["https://example.org/slow.css"]);
        let mut app = app_over(gate.clone());
        // The gate, not the wait, makes the sheet late or in time: the
        // wait is long enough for a loaded host's debug build to see the
        // status row within it and to fetch the reload's sheet within it.
        app.style_wait = std::time::Duration::from_secs(3);
        type_address(&mut app, "example.org");
        // The page shown meanwhile is the one before, the status row
        // saying the styles are loading.
        let mut said = false;
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline && app.loading.is_some() {
            app.poll(0);
            if app.status_text() == "loading styles of https://example.org/" {
                said = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(said, "{}", app.status_text());
        assert!(app.current.doc.url.is_none(), "the blank page stays");
        settle(&mut app);
        assert_eq!(page_text(&app), "slow");
        assert_eq!(
            notes(&mut app),
            "1 style sheet did not come in time; Ctrl+R asks again"
        );
        // Let go, the late one ends and frees its slot.
        release.send(()).unwrap();
        slots_free(&app);
        // A reload asks for it again; answered in time, it applies.
        release.send(()).unwrap();
        key(&mut app, "C-r");
        settle(&mut app);
        assert_eq!(page_text(&app), "");
        assert_eq!(notes(&mut app), "");
        let asked = started(&gate);
        assert_eq!(
            asked.iter().filter(|url| url.ends_with("slow.css")).count(),
            2
        );
    }

    #[test]
    fn stopped_fetches_hold_their_slots_until_the_service_answers() {
        let mut table = Table::default()
            .page(
                "https://example.org/b",
                "text/html",
                "<link rel=stylesheet href=/b.css><i class=b>b</i>",
            )
            .sheet("https://example.org/b.css", ".b{display:none}")
            .page("https://example.org/", "text/html", "<p>home");
        let mut markup = String::new();
        let mut held = Vec::new();
        for n in 0..subresource::MAX_SUBRESOURCES + 1 {
            let url = format!("https://example.org/a{n}.css");
            markup.push_str(&format!("<link rel=stylesheet href=/a{n}.css>"));
            table = table.sheet(&url, "");
            held.push(url);
        }
        let table = table.page("https://example.org/a", "text/html", &markup);
        let held: Vec<&str> = held.iter().map(String::as_str).collect();
        let (gate, release) = gate(table, &held);
        let mut app = app_over(gate.clone());
        typed(&mut app, "example.org");
        let used = app.renderer.budget().used();
        type_address(&mut app, "example.org/a");
        // Each slot's fetch asked of the service: one stopped before its
        // first hop would ask nothing and give its slot back.
        for n in 0..subresource::MAX_SUBRESOURCES {
            asked(&mut app, &gate, &format!("https://example.org/a{n}.css"));
        }
        assert_eq!(app.slots.out(), subresource::MAX_SUBRESOURCES);
        // Escape stops the page, which never shows; the page shown stays.
        key(&mut app, "Escape");
        assert_eq!(app.status_text(), "stopped");
        assert_eq!(page_text(&app), "home");
        idle(&app);
        // The one past the slots was never asked; those stopped hold them.
        let past = format!("a{}.css", subresource::MAX_SUBRESOURCES);
        assert!(!started(&gate).iter().any(|url| url.ends_with(&past)));
        assert_eq!(app.slots.out(), subresource::MAX_SUBRESOURCES);
        // So the next page's sheet waits for a slot, past STYLE_WAIT.
        app.style_wait = std::time::Duration::from_millis(200);
        typed(&mut app, "example.org/b");
        assert_eq!(page_text(&app), "b");
        assert!(!started(&gate).iter().any(|url| url.ends_with("b.css")));
        assert_eq!(
            notes(&mut app),
            "1 style sheet did not come in time; Ctrl+R asks again"
        );
        // Once the service answers them, the slots free and the page
        // stopped has let everything go on the render thread.
        for _ in 0..subresource::MAX_SUBRESOURCES {
            release.send(()).unwrap();
        }
        slots_free(&app);
        key(&mut app, "C-r");
        settle(&mut app);
        assert_eq!(page_text(&app), "");
        // Back to the first page's charges: nothing of the stopped one
        // nor of the replaced ones is held.
        key(&mut app, "M-Left");
        settle(&mut app);
        drained(&app.renderer);
        assert_eq!(page_text(&app), "home");
        assert_eq!(app.renderer.budget().used(), used);
    }

    /// td-web's fetch service as its `[web-fetch]` unit runs it:
    /// `SERVICE_WORKERS` requests served at once, the rest waiting for a
    /// worker; an origin that never answers a `tarpit` URL, given up at
    /// the request's deadline, as the service gives it up, or never.
    struct Service {
        table: Table,
        tarpit: Vec<String>,
        workers: Mutex<usize>,
        free: std::sync::Condvar,
        /// Each request as it was served, and how long it waited for a
        /// worker.
        served: Mutex<Vec<(String, std::time::Duration)>>,
    }

    impl Fetcher for Service {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            let came = std::time::Instant::now();
            let mut workers = self.workers.lock().unwrap();
            while *workers >= subresource::SERVICE_WORKERS {
                workers = self.free.wait(workers).unwrap();
            }
            *workers += 1;
            drop(workers);
            self.served
                .lock()
                .unwrap()
                .push((url.into(), came.elapsed()));
            let answer = if self.tarpit.iter().any(|tarpit| tarpit == url) {
                // A worker held to the deadline asked for, or for good.
                let until = ask
                    .deadline
                    .unwrap_or(came + std::time::Duration::from_secs(600));
                std::thread::sleep(until.saturating_duration_since(std::time::Instant::now()));
                Err("transport: the origin timed out".into())
            } else {
                self.table.get(url, ask, cookie)
            };
            *self.workers.lock().unwrap() -= 1;
            self.free.notify_one();
            answer
        }
    }

    #[test]
    fn a_page_of_tarpit_sheets_never_holds_a_navigation_back() {
        let mut markup = String::new();
        let mut tarpit = Vec::new();
        for n in 0..subresource::MAX_SUBRESOURCES + 2 {
            markup.push_str(&format!("<link rel=stylesheet href=/t{n}.css>"));
            tarpit.push(format!("https://example.org/t{n}.css"));
        }
        markup.push_str("<p>tarpit");
        let table = Table::default()
            .page("https://example.org/t", "text/html", &markup)
            .page("https://example.org/n", "text/html", "<p>next")
            .page(
                "https://example.org/s",
                "text/html",
                "<link rel=stylesheet href=/s.css><i class=s>styled</i>",
            )
            .sheet("https://example.org/s.css", ".s{display:none}");
        let service = Arc::new(Service {
            table,
            tarpit,
            workers: Mutex::new(0),
            free: std::sync::Condvar::new(),
            served: Mutex::new(Vec::new()),
        });
        let mut app = app_over(service.clone());
        app.style_wait = std::time::Duration::from_millis(1500);
        type_address(&mut app, "example.org/t");
        let deadline = std::time::Instant::now() + WAIT;
        let tarpits = |service: &Service| {
            let served = service.served.lock().unwrap();
            served
                .iter()
                .filter(|(url, _)| url.contains("/t") && url.ends_with(".css"))
                .count()
        };
        while tarpits(&service) < subresource::MAX_SUBRESOURCES {
            assert!(
                std::time::Instant::now() < deadline,
                "the sheets were not asked"
            );
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // Every subresource slot held by the tarpit: a navigation is
        // served at once, a worker its own.
        let started = std::time::Instant::now();
        typed(&mut app, "example.org/n");
        assert_eq!(page_text(&app), "next");
        let waited = service
            .served
            .lock()
            .unwrap()
            .iter()
            .find(|(url, _)| url.ends_with("/n"))
            .map(|(_, waited)| *waited)
            .unwrap();
        assert!(waited < std::time::Duration::from_millis(200), "{waited:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        // The tarpit's fetches end at its STYLE_WAIT, given up by the
        // service, and so free their slots and workers; the two it never
        // asked are never asked.
        slots_free(&app);
        let served = service.served.lock().unwrap().clone();
        let asked = served.iter().filter(|(url, _)| url.contains("/t")).count();
        assert_eq!(asked, 1 + subresource::MAX_SUBRESOURCES, "{served:?}");
        // So a page after it is styled within its own wait.
        typed(&mut app, "example.org/s");
        assert_eq!(page_text(&app), "");
        assert_eq!(notes(&mut app), "");
    }

    #[test]
    fn a_stopped_pages_sheet_asks_no_hop_after_the_one_out() {
        let page = "https://next-hop.example/r";
        let table = Table::default()
            .page(page, "text/html", "<link rel=stylesheet href=/r0.css><p>r")
            .redirect("https://next-hop.example/r0.css", "/r1.css")
            .sheet("https://next-hop.example/r1.css", "p{}")
            .page("https://next-hop.example/", "text/html", "<p>home");
        let (gate, release) = gate(table, &["https://next-hop.example/r0.css"]);
        let dropped = crate::document::tests::watch(page);
        let mut app = app_over(gate.clone());
        typed(&mut app, "next-hop.example");
        type_address(&mut app, "next-hop.example/r");
        asked(&mut app, &gate, "https://next-hop.example/r0.css");
        key(&mut app, "Escape");
        // Within a tick the page is let go and its fetch told.
        dropped_by(&mut app, &dropped);
        // The service answers the hop out with a redirect: not followed.
        release.send(()).unwrap();
        slots_free(&app);
        assert!(!started(&gate).iter().any(|url| url.ends_with("r1.css")));
        assert_eq!(page_text(&app), "home");
    }

    /// Waits for `gate` to have started `url`, polling the window.
    fn asked(app: &mut App, gate: &Gate, url: &str) {
        let deadline = std::time::Instant::now() + WAIT;
        while !started(gate).iter().any(|started| started == url) {
            assert!(std::time::Instant::now() < deadline, "{url} not asked");
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn a_page_stopped_waiting_for_its_sheets_is_dropped_on_the_render_thread() {
        // Stopped while its one sheet is out: let go within a tick, not
        // when the sheet is answered.
        let page = "https://drop-waiting.example/";
        let table = Table::default()
            .page(page, "text/html", "<link rel=stylesheet href=/w.css><p>w")
            .sheet("https://drop-waiting.example/w.css", "p{}");
        let (gate, release) = gate(table, &["https://drop-waiting.example/w.css"]);
        let dropped = crate::document::tests::watch(page);
        let mut app = app_over(gate.clone());
        type_address(&mut app, "drop-waiting.example");
        asked(&mut app, &gate, "https://drop-waiting.example/w.css");
        let stopped = std::time::Instant::now();
        key(&mut app, "Escape");
        let name = dropped_by(&mut app, &dropped);
        assert_eq!(name.as_deref(), Some("td-web render"));
        assert!(
            stopped.elapsed() < subresource::TICK * 25,
            "{:?}",
            stopped.elapsed()
        );
        release.send(()).unwrap();
        slots_free(&app);
        // Stopped between its jobs: one sheet decoded into it, the other
        // still out.
        let page = "https://drop-between.example/";
        let table = Table::default()
            .page(
                page,
                "text/html",
                "<link rel=stylesheet href=/a.css><link rel=stylesheet href=/b.css><p>v",
            )
            .sheet("https://drop-between.example/a.css", "a{}")
            .sheet("https://drop-between.example/b.css", "b{}");
        let (gate, release) = super::tests::gate(table, &["https://drop-between.example/b.css"]);
        let dropped = crate::document::tests::watch(page);
        let mut app = app_over(gate.clone());
        type_address(&mut app, "drop-between.example");
        asked(&mut app, &gate, "https://drop-between.example/b.css");
        // a's slot is given back once the render thread has taken it.
        let deadline = std::time::Instant::now() + WAIT;
        while app.slots.out() > 1 {
            assert!(std::time::Instant::now() < deadline);
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        key(&mut app, "Escape");
        let name = dropped_by(&mut app, &dropped);
        assert_eq!(name.as_deref(), Some("td-web render"));
        release.send(()).unwrap();
        slots_free(&app);
    }

    /// Sheets refused at once, as a page on a LAN device's are, faster
    /// than the page takes their answers: none is lost, so the page is
    /// styled as soon as they settle, never at its wait's end, and a good
    /// sheet among them is applied.
    #[test]
    fn sheets_refused_at_once_are_each_answered() {
        let mut table = Table::default();
        let mut links = String::new();
        for n in 0..td_page::gather::MAX_SHEET_FETCHES {
            links.push_str(&format!("<link rel=stylesheet href=/f{n}.css>"));
        }
        for n in 0..10 {
            table = table.page(&format!("https://example.org/p{n}"), "text/html", &links);
        }
        let mut around = String::new();
        for n in 0..10 {
            around.push_str(&format!("<link rel=stylesheet href=/g{n}.css>"));
        }
        let good = format!(
            "{around}<link rel=stylesheet href=/good.css>{}<i class=x>hidden</i>",
            around.replace("/g", "/h")
        );
        for n in 0..10 {
            table = table.page(&format!("https://example.org/q{n}"), "text/html", &good);
        }
        let table = table.sheet("https://example.org/good.css", ".x{display:none}");
        // `settle` gives up long before the minute's wait would end.
        let mut app = app_over(Arc::new(table));
        for n in 0..10 {
            typed(&mut app, &format!("example.org/p{n}"));
            assert_eq!(
                notes(&mut app),
                "32 of the page's style sheets were not applied",
                "page {n}"
            );
        }
        for n in 0..10 {
            typed(&mut app, &format!("example.org/q{n}"));
            assert_eq!(page_text(&app), "", "page {n}");
            assert_eq!(
                notes(&mut app),
                "20 of the page's style sheets were not applied",
                "page {n}"
            );
        }
    }

    /// A PNG of `width` by `height` pixels, each `rgb`.
    pub(super) fn png(width: usize, height: usize, rgb: [u8; 3]) -> Vec<u8> {
        td_png::encode_rgb8(width, height, &rgb.repeat(width * height)).unwrap()
    }

    /// Polls until `done`, within a long wait: none of these is about
    /// lateness.
    fn until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let deadline = std::time::Instant::now() + WAIT;
        while !done(app) {
            assert!(std::time::Instant::now() < deadline, "{what}");
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// Waits for the page's pictures to come and be laid.
    pub(super) fn pictured(app: &mut App) {
        until(app, "the pictures did not come", |app| {
            !app.current.pictures.as_ref().is_some_and(Pictures::busy)
                && app.current.relayout.is_none()
                && !app.current.again
        });
    }

    /// The pictures the layout shown lays: each node's index and size.
    fn fits(app: &App) -> Vec<(usize, usize, usize)> {
        laid(app).fits().collect()
    }

    /// The node index of each picture the page names, in tree order.
    fn picture_nodes(app: &App) -> Vec<usize> {
        laid(app)
            .tree()
            .pictures()
            .iter()
            .map(|node| node.index())
            .collect()
    }

    fn refused(app: &App, at: usize) -> Option<pictures::Why> {
        app.current.pictures.as_ref().unwrap().refused(at)
    }

    /// The glyphs a paint of the page draws that ink, in order, spaces
    /// passed over.
    fn glyph_text(app: &mut App) -> String {
        painted(app)
            .iter()
            .map(|&(_, c, _)| c)
            .filter(|&c| c != ' ')
            .collect()
    }

    /// The pictures a paint of the page draws: each one's id and box.
    fn images(app: &mut App) -> Vec<(u64, Rect)> {
        let pane = app.pane();
        let frame = app.current.view.frame(&pane);
        let marks = Marks {
            hits: &[],
            selection: None,
            link: None,
            focus: None,
            controls: None,
        };
        let mut scratch = Scratch::new_empty();
        paint::reserve(&mut scratch, app.renderer.budget()).unwrap();
        let (laid, measure) =
            measure_of(&app.current.doc, &mut app.current.measure, &app.renderer).unwrap();
        let mut out = Vec::new();
        paint::paint(
            &laid,
            measure,
            &frame,
            app.surface.bounds(),
            &marks,
            &mut scratch,
            &mut |draw| {
                if let Primitive::Image { id, rect } = draw.primitive {
                    out.push((id, rect));
                }
            },
        );
        out
    }

    /// The middle of the box the node of index `node` is laid in, in the
    /// window.
    fn picture_point(app: &App, node: usize) -> (i64, i64) {
        let pane = app.pane();
        let frame = app.current.view.frame(&pane);
        let scale = frame.density();
        let laid = laid(app);
        let inline = laid
            .lines()
            .iter()
            .flat_map(|line| line.replaced.iter())
            .find(|r| r.node.index() == node)
            .map(|r| (r.x, r.y, r.width, r.height));
        // Else a block-level one, its content box.
        let (x, y, width, height) = inline.unwrap_or_else(|| {
            let id = laid
                .tree()
                .pictures()
                .iter()
                .find(|id| id.index() == node)
                .copied()
                .unwrap();
            let g = laid.geometry(laid.geometry_of(id).unwrap()).unwrap();
            assert!(g.replaced);
            (g.content.x, g.content.y, g.content.width, g.content.height)
        });
        (
            frame.x + ((x + width / 2.0) * scale) as i64,
            frame.y + ((y + height / 2.0) * scale) as i64,
        )
    }

    /// The window painted: its pixels, BGRA.
    fn window_pixels(app: &mut App) -> Vec<u8> {
        let font = td_ui::font::pinned().unwrap();
        let surface = app.surface;
        let mut pixels = vec![0u8; surface.width * surface.height * 4];
        let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4).unwrap();
        app.paint(&mut raster, surface).unwrap();
        drop(raster);
        pixels
    }

    fn pixel(app: &App, pixels: &[u8], (x, y): (i64, i64)) -> [u8; 4] {
        let at = (y as usize * app.surface.width + x as usize) * 4;
        pixels[at..at + 4].try_into().unwrap()
    }

    /// The URLs asked for that end in `tail`, and what each asked.
    fn asks(table: &Table, tail: &str) -> Vec<(String, Ask)> {
        let asked = table.asked.lock().unwrap();
        asked
            .iter()
            .filter(|(url, _)| url.ends_with(tail))
            .cloned()
            .collect()
    }

    #[test]
    fn a_pages_pictures_come_in_place_of_their_placeholders() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/p",
                    "text/html",
                    "<body style=margin:0><p>top<p><img src=/a.png alt=qqq> \
                     <img src=' b.png ' alt=zzz> <img src=a.png width=15 alt=w>",
                )
                .picture("https://example.org/a.png", &png(30, 20, [255, 0, 0]))
                .picture("https://example.org/b.png", &png(10, 40, [0, 0, 255])),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/p");
        // Shown first, before any has come, with its placeholders.
        assert!(fits(&app).is_empty());
        let glyphs = glyph_text(&mut app);
        assert!(
            glyphs.contains("qqq") && glyphs.contains("zzz") && glyphs.ends_with("w"),
            "{glyphs}"
        );
        assert!(images(&mut app).is_empty());
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(
            fits(&app),
            vec![(nodes[0], 30, 20), (nodes[1], 10, 40), (nodes[2], 15, 10)]
        );
        // At their own size drawn with no copy; one the page sizes, a
        // copy fitted to its box.
        assert_eq!(laid(&app).factor(nodes[0]), Some(1));
        assert_eq!(laid(&app).factor(nodes[2]), None);
        // Each drawn in its box in place of its alt text.
        assert_eq!(glyph_text(&mut app), "top");
        assert_eq!(images(&mut app).len(), 3);
        let pixels = window_pixels(&mut app);
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[0])),
            [0, 0, 255, 255]
        );
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[1])),
            [255, 0, 0, 255]
        );
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[2])),
            [0, 0, 255, 255]
        );
        assert_eq!(notes(&mut app), "");
        // Each asked public, as a picture asks, within its wait.
        let asked = asks(&table, ".png");
        let mut urls: Vec<_> = asked.iter().map(|(url, _)| url.as_str()).collect();
        urls.sort_unstable();
        // Each `img` its own fetch: td-web keeps no cache.
        assert_eq!(
            urls,
            [
                "https://example.org/a.png",
                "https://example.org/a.png",
                "https://example.org/b.png"
            ]
        );
        for (_, ask) in &asked {
            assert!(ask.public);
            assert_eq!(ask.accept, pictures::ACCEPT);
            assert_eq!(ask.limit, pictures::MAX_PICTURE_BODY);
            let left = ask.deadline.unwrap() - std::time::Instant::now();
            assert!(left <= pictures::PICTURE_WAIT, "{left:?}");
        }
        slots_free(&app);
    }

    /// Background pictures are asked once each, a sheet's URL joined
    /// against the sheet's, a `style` attribute's against the page's;
    /// laid, painted and counted as pictures; one only a box laid with
    /// `display: none` names is not asked, nor one a page with no `img`
    /// and no URL in its styles could name.
    #[test]
    fn background_pictures_are_asked_laid_and_painted() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/p",
                    "text/html",
                    "<link rel=stylesheet href=/css/s.css><body style=margin:0>\
                     <div class=a></div>\
                     <div style='width:20px;height:20px;background:url(/b.png)'></div>\
                     <div style='width:20px;height:20px;background:url(b.png) red'></div>\
                     <div style='display:none;background:url(/c.png)'></div>",
                )
                .sheet(
                    "https://example.org/css/s.css",
                    ".a{width:40px;height:20px;background:url(i/a.png) no-repeat}",
                )
                .picture("https://example.org/css/i/a.png", &png(40, 20, [255, 0, 0]))
                .picture("https://example.org/b.png", &png(20, 20, [0, 0, 255]))
                .picture("https://example.org/c.png", &png(20, 20, [0, 255, 0])),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/p");
        pictured(&mut app);
        let mut urls: Vec<_> = asks(&table, ".png").into_iter().map(|(u, _)| u).collect();
        urls.sort_unstable();
        assert_eq!(
            urls,
            [
                "https://example.org/b.png",
                "https://example.org/css/i/a.png"
            ]
        );
        assert_eq!(images(&mut app).len(), 3);
        let pixels = window_pixels(&mut app);
        let frame = app.current.view.frame(&app.pane());
        let at = |x: i64, y: i64| (frame.x + x, frame.y + y);
        assert_eq!(pixel(&app, &pixels, at(20, 10)), [0, 0, 255, 255]);
        assert_eq!(pixel(&app, &pixels, at(10, 30)), [255, 0, 0, 255]);
        assert_eq!(pixel(&app, &pixels, at(10, 50)), [255, 0, 0, 255]);
        let count = app.current.pictures.as_ref().unwrap().count(|_| true);
        assert_eq!((count.shown, count.of, count.out), (2, 2, false));
        slots_free(&app);
        // A page naming no URL in its styles makes no pictures to ask.
        let table = Arc::new(Table::default().page(
            "https://example.org/q",
            "text/html",
            "<body style='background:red'>x",
        ));
        let mut app = app_over(table);
        typed(&mut app, "example.org/q");
        assert!(app.current.pictures.is_none());
    }

    /// A `data:` background picture is decoded with no request, from a
    /// `style` attribute and a sheet alike, once for both, and painted.
    #[test]
    fn data_background_pictures_are_decoded_with_no_request() {
        assert_eq!(pictures::MAX_DATA_URL, td_css::MAX_TOKEN_BYTES);
        let src = format!("data:image/png;base64,{}", base64(&png(4, 4, [0, 255, 0])));
        let markup = format!(
            "<style>.s{{width:4px;height:4px;background:url({src})}}</style>\
             <body style=margin:0><div class=s></div>\
             <div style=\"width:4px;height:4px;background:url('{src}')\"></div>"
        );
        let table = Arc::new(Table::default().page("https://example.org/d", "text/html", &markup));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        assert!(asks(&table, ".png").is_empty());
        assert_eq!(tiles_painted(&mut app), 2);
        let count = app.current.pictures.as_ref().unwrap().count(|_| true);
        assert_eq!((count.shown, count.of), (1, 1));
        let pixels = window_pixels(&mut app);
        let frame = app.current.view.frame(&app.pane());
        for y in [1, 5] {
            assert_eq!(
                pixel(&app, &pixels, (frame.x + 1, frame.y + y)),
                [0, 255, 0, 255]
            );
        }
        // Three asked anew with the render thread held: one on the lane,
        // the others waiting for it holding back no fetched one after
        // them.
        let mut markup = (1..=3)
            .map(|n| {
                let src = format!("data:image/png;base64,{}", base64(&png(n, 1, [0, 0, 9])));
                format!("<div style=\"height:1px;background:url('{src}')\"></div>")
            })
            .collect::<String>();
        markup.push_str("<div style='height:1px;background:url(/h.png)'></div>");
        let table = Arc::new(
            Table::default()
                .page("https://example.org/d3", "text/html", &markup)
                .picture("https://example.org/h.png", &png(2, 1, [0, 0, 9])),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/d3");
        pictured(&mut app);
        assert_eq!(tiles_painted(&mut app), 4);
        app.let_go_pictures();
        table.asked.lock().unwrap().clear();
        let held = hold_render(&app);
        app.start_pictures();
        for _ in 0..1000 {
            app.poll(0);
            if !asks(&table, "/h.png").is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(asks(&table, "/h.png").len(), 1);
        let pictures = app.current.pictures.as_ref().unwrap();
        let data = |b: &str| b.starts_with("data:");
        assert_eq!(pictures::tests::backdrops_asked_where(pictures, data), 1);
        drop(held);
        pictured(&mut app);
        assert_eq!(tiles_painted(&mut app), 4);
    }

    /// How many background tiles a paint of the page draws from: the
    /// distinct pictures its image draws name past the inline ones'.
    fn tiles_painted(app: &mut App) -> usize {
        let inline = fits(app).len() as u64;
        let ids: std::collections::BTreeSet<u64> = images(app)
            .into_iter()
            .map(|(id, _)| id)
            .filter(|&id| id >= inline)
            .collect();
        ids.len()
    }

    /// At scale two a picture laid at its size fills a box twice its
    /// pixels each way, drawn scaled with no copy made.
    #[test]
    fn a_picture_at_scale_two_fills_its_box_with_no_copy() {
        let table = Table::default()
            .page(
                "https://example.org/two",
                "text/html",
                "<body style=margin:0><img src=/a.png>",
            )
            .picture("https://example.org/a.png", &png(3, 2, [255, 0, 0]));
        let surface = Surface::new(800, 600, Scale::new(2).unwrap()).unwrap();
        let mut app = App::new(Arc::new(table), surface, None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        typed(&mut app, "example.org/two");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 6, 4)]);
        assert_eq!(laid(&app).factor(nodes[0]), Some(2));
        let pixels = window_pixels(&mut app);
        // The box's top left, from its middle.
        let (x, y) = picture_point(&app, nodes[0]);
        let (left, top) = (x - 3, y - 2);
        for (x, y) in [(0, 0), (5, 3), (2, 1)] {
            assert_eq!(
                pixel(&app, &pixels, (left + x, top + y)),
                [0, 0, 255, 255],
                "at {x}, {y}"
            );
        }
        assert_ne!(pixel(&app, &pixels, (left + 6, top)), [0, 0, 255, 255]);
        assert_ne!(pixel(&app, &pixels, (left, top + 4)), [0, 0, 255, 255]);
        slots_free(&app);
    }

    /// An app at `scale` over `table`, its sheets waited for.
    fn app_at(table: Arc<Table>, scale: u8) -> App {
        let surface = Surface::new(800, 600, Scale::new(scale).unwrap()).unwrap();
        let mut app = App::new(table, surface, None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        app
    }

    /// A `srcset` names a picture for each density: only the one chosen
    /// for the window's scale is asked for, and it is laid at its
    /// density, the same CSS size at each.
    #[test]
    fn a_srcset_picture_asks_only_its_chosen_candidate() {
        for (scale, want, size) in [
            (1, "https://example.org/one.png", (4, 2)),
            (2, "https://example.org/two.png", (8, 4)),
            (3, "https://example.org/three.png", (12, 6)),
            // None at 4x: the densest.
            (4, "https://example.org/three.png", (16, 8)),
        ] {
            let table = Arc::new(
                Table::default()
                    .page(
                        "https://example.org/s",
                        "text/html",
                        "<body style=margin:0><img src=/one.png alt=q \
                         srcset='/two.png 2x, /three.png 3x'>",
                    )
                    .picture("https://example.org/one.png", &png(4, 2, [255, 0, 0]))
                    .picture("https://example.org/two.png", &png(8, 4, [0, 255, 0]))
                    .picture("https://example.org/three.png", &png(12, 6, [0, 0, 255])),
            );
            let mut app = app_at(table.clone(), scale);
            typed(&mut app, "example.org/s");
            pictured(&mut app);
            let nodes = picture_nodes(&app);
            let urls: Vec<_> = asks(&table, ".png")
                .into_iter()
                .map(|(url, _)| url)
                .collect();
            assert_eq!(urls, [want], "at {scale}");
            assert_eq!(fits(&app), vec![(nodes[0], size.0, size.1)], "at {scale}");
            // Opened, or shown in the status row, at its candidate.
            let img = laid(&app).tree().pictures()[0];
            assert_eq!(
                app.src_shown(img).map(|src| src.to_string()).as_deref(),
                Some(want)
            );
            assert_eq!(notes(&mut app), "");
            slots_free(&app);
        }
    }

    /// An `img` with a `srcset` and no `src` is a picture, shown in place
    /// of its alt text.
    #[test]
    fn a_srcset_without_src_shows_a_picture() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/n",
                    "text/html",
                    "<body style=margin:0><p>top<p><img srcset='/a.png' alt=qqq>",
                )
                .picture("https://example.org/a.png", &png(30, 20, [255, 0, 0])),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/n");
        assert!(glyph_text(&mut app).contains("qqq"));
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 30, 20)]);
        assert_eq!(glyph_text(&mut app), "top");
        assert_eq!(images(&mut app).len(), 1);
        let pixels = window_pixels(&mut app);
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[0])),
            [0, 0, 255, 255]
        );
        assert_eq!(asks(&table, ".png").len(), 1);
        let img = laid(&app).tree().pictures()[0];
        assert_eq!(
            app.src_shown(img).map(|src| src.to_string()).as_deref(),
            Some("https://example.org/a.png")
        );
        slots_free(&app);
    }

    /// At scale two a 2x candidate is laid at half its pixels each way,
    /// so its box is its own size in device pixels: drawn with no copy.
    #[test]
    fn a_2x_candidate_at_scale_two_draws_with_no_copy() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/d",
                    "text/html",
                    "<body style=margin:0><img src=/a.png srcset='/b.png 2x'>",
                )
                .picture("https://example.org/a.png", &png(3, 2, [255, 0, 0]))
                .picture("https://example.org/b.png", &png(6, 4, [0, 255, 0])),
        );
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 6, 4)]);
        assert_eq!(laid(&app).factor(nodes[0]), Some(1));
        let pixels = window_pixels(&mut app);
        let (x, y) = picture_point(&app, nodes[0]);
        let (left, top) = (x - 3, y - 2);
        for (x, y) in [(0, 0), (5, 3), (2, 1)] {
            assert_eq!(
                pixel(&app, &pixels, (left + x, top + y)),
                [0, 255, 0, 255],
                "at {x}, {y}"
            );
        }
        assert_ne!(pixel(&app, &pixels, (left + 6, top)), [0, 255, 0, 255]);
        let img = laid(&app).tree().pictures()[0];
        assert_eq!(
            app.src_shown(img).map(|src| src.to_string()).as_deref(),
            Some("https://example.org/b.png")
        );
        slots_free(&app);
        // With no pictures kept, its `src`.
        app.current.pictures = None;
        assert_eq!(
            app.src_shown(img).map(|src| src.to_string()).as_deref(),
            Some("https://example.org/a.png")
        );
    }

    /// A `w` candidate is laid at its width over its density, its width
    /// over `sizes`: 60 pixels at 30px is 2x, laid 30 CSS px wide.
    #[test]
    fn a_w_candidate_lays_at_its_density_corrected_size() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/w",
                    "text/html",
                    "<body style=margin:0><img sizes='(min-width: 1px) 30px, 100vw' \
                     srcset='/small.png 60w, /large.png 600w' src=/src.png>",
                )
                .picture("https://example.org/small.png", &png(60, 40, [255, 0, 0]))
                .picture("https://example.org/large.png", &png(600, 400, [0, 255, 0]))
                .picture("https://example.org/src.png", &png(5, 5, [0, 0, 255])),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/w");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        let urls: Vec<_> = asks(&table, ".png")
            .into_iter()
            .map(|(url, _)| url)
            .collect();
        assert_eq!(urls, ["https://example.org/small.png"]);
        assert_eq!(fits(&app), vec![(nodes[0], 30, 20)]);
        // Half its pixels each way: a copy fitted to its box.
        assert_eq!(laid(&app).factor(nodes[0]), None);
        // Laid in its line 30 by 20 CSS px.
        let replaced = laid(&app)
            .lines()
            .iter()
            .flat_map(|line| line.replaced.iter())
            .find(|r| r.node.index() == nodes[0])
            .map(|r| (r.width, r.height));
        assert_eq!(replaced, Some((30.0, 20.0)));
        slots_free(&app);
    }

    /// A `w` candidate of `sizes=0` is infinitely dense: its natural size
    /// 0x0 with no ratio, so a width the page gives it keeps no height.
    #[test]
    fn an_infinitely_dense_candidate_has_no_ratio() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/z",
                    "text/html",
                    "<body style=margin:0><img sizes=0 srcset='/b.png 60w' style=width:30px>\
                     <img sizes=0 srcset='/b.png 60w'>",
                )
                .picture("https://example.org/b.png", &png(60, 40, [255, 0, 0])),
        );
        let mut app = app_over(table);
        typed(&mut app, "example.org/z");
        pictured(&mut app);
        let replaced: Vec<_> = laid(&app)
            .lines()
            .iter()
            .flat_map(|line| line.replaced.iter())
            .map(|r| (r.width, r.height))
            .collect();
        assert_eq!(replaced, [(30.0, 0.0), (0.0, 0.0)]);
        slots_free(&app);
    }

    /// A `picture`'s first source of a type td-web decodes whole is asked
    /// for: not its AVIF, nor its JPEG after it, nor its `img`'s `src`.
    #[test]
    fn a_pictures_webp_source_is_asked_not_its_jpeg() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/t",
                    "text/html",
                    "<body style=margin:0><picture>\
                     <source srcset=/a.avif type=image/avif>\
                     <source srcset=/w.webp type='image/webp; codecs=vp8'>\
                     <source srcset=/j.jpg type=image/jpeg>\
                     <img src=/i.png alt=qqq></picture>",
                )
                // Sniffed by its signature: a PNG's bytes at each URL.
                .picture("https://example.org/w.webp", &png(8, 6, [0, 255, 0]))
                .picture("https://example.org/j.jpg", &png(4, 4, [255, 0, 0]))
                .picture("https://example.org/i.png", &png(4, 4, [255, 0, 0])),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/t");
        pictured(&mut app);
        let asked: Vec<_> = table
            .asked
            .lock()
            .unwrap()
            .iter()
            .map(|(url, _)| url.clone())
            .filter(|url| !url.ends_with("/t"))
            .collect();
        assert_eq!(asked, ["https://example.org/w.webp"]);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 8, 6)]);
        let img = laid(&app).tree().pictures()[0];
        assert_eq!(
            app.src_shown(img).map(|src| src.to_string()).as_deref(),
            Some("https://example.org/w.webp")
        );
        slots_free(&app);
    }

    // Choosing again (DESIGN.md §10, "Choosing again").

    /// The `.png` URLs asked for, in order.
    fn png_asks(table: &Table) -> Vec<String> {
        asks(table, ".png")
            .into_iter()
            .map(|(url, _)| url)
            .collect()
    }

    /// `asked` with each of its runs of `runs` lengths sorted: pictures
    /// asked together are asked on concurrent fetch slots, and reach the
    /// fetcher in either order. The runs keep their order, as one asked
    /// after another came does.
    fn in_runs(mut asked: Vec<String>, runs: &[usize]) -> Vec<String> {
        assert_eq!(runs.iter().sum::<usize>(), asked.len(), "{asked:?}");
        let mut start = 0;
        for run in runs {
            asked[start..start + run].sort();
            start += run;
        }
        asked
    }

    #[test]
    fn runs_cover_the_asks_exactly() {
        let asked = |urls: &[&str]| urls.iter().map(|url| url.to_string()).collect::<Vec<_>>();
        assert_eq!(in_runs(asked(&["s", "b", "a"]), &[2, 1]), ["b", "s", "a"]);
        for runs in [&[5][..], &[2, 2], &[1], &[]] {
            let over = std::panic::catch_unwind(|| in_runs(asked(&["c", "b", "a"]), runs));
            assert!(over.is_err(), "{runs:?}");
        }
    }

    /// The address the first picture shows.
    fn first_shown(app: &App) -> Option<String> {
        let img = laid(app).tree().pictures()[0];
        app.src_shown(img).map(|src| src.to_string())
    }

    /// The width the layout shown lays the first picture at, in CSS px,
    /// and the width the page is laid for.
    fn first_width(app: &App) -> (f64, f64) {
        let node = picture_nodes(app)[0];
        let width = laid(app)
            .lines()
            .iter()
            .flat_map(|line| line.replaced.iter())
            .find(|r| r.node.index() == node)
            .map(|r| r.width)
            .unwrap();
        (width, laid(app).want.width)
    }

    /// The window resized to `surface` and its pictures come and laid.
    fn resized(app: &mut App, surface: Surface) {
        app.input(Input::Resize(surface), &mut Board::default());
        pictured(app);
    }

    /// A `w` set at 100vw, each candidate a tenth its width in pixels.
    const SWING: &str =
        "<body style=margin:0><img srcset='/s.png 400w, /m.png 800w, /l.png 1600w'>";

    fn swing(table: Table) -> Table {
        table
            .picture("https://example.org/s.png", &png(40, 10, [255, 0, 0]))
            .picture("https://example.org/m.png", &png(80, 20, [0, 255, 0]))
            .picture("https://example.org/l.png", &png(160, 40, [0, 0, 255]))
    }

    fn app_of(table: Arc<dyn Fetcher>, width: usize) -> App {
        let mut app = App::new(table, surface(width), None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        app
    }

    /// A wider window chooses a denser candidate of the set shown, asked
    /// for once the relayout for it has come and shown in place of the
    /// one it replaces; its laid size follows `sizes`.
    #[test]
    fn a_wider_window_asks_a_denser_candidate() {
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/w",
            "text/html",
            SWING,
        )));
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/w");
        pictured(&mut app);
        assert_eq!(png_asks(&table), ["https://example.org/s.png"]);
        let (laid_at, width) = first_width(&app);
        assert!((laid_at - width / 10.0).abs() < 0.1, "{laid_at} at {width}");
        resized(&mut app, surface(700));
        assert_eq!(
            png_asks(&table),
            ["https://example.org/s.png", "https://example.org/m.png"]
        );
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/m.png")
        );
        let (laid_at, width) = first_width(&app);
        assert!((laid_at - width / 10.0).abs() < 0.1, "{laid_at} at {width}");
        let nodes = picture_nodes(&app);
        assert_eq!(
            fits(&app),
            vec![(
                nodes[0],
                laid_at.round() as usize,
                (laid_at / 4.0).round() as usize
            )]
        );
        slots_free(&app);
    }

    /// A narrower window asks for nothing: the denser picture shown
    /// stays, laid at its density for the new `sizes`.
    #[test]
    fn a_narrower_window_keeps_the_denser_picture() {
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/n",
            "text/html",
            SWING,
        )));
        let mut app = app_of(table.clone(), 700);
        typed(&mut app, "example.org/n");
        pictured(&mut app);
        assert_eq!(png_asks(&table), ["https://example.org/m.png"]);
        resized(&mut app, surface(300));
        assert_eq!(png_asks(&table), ["https://example.org/m.png"]);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/m.png")
        );
        let (laid_at, width) = first_width(&app);
        assert!(width < 300.0);
        assert!((laid_at - width / 10.0).abs() < 0.1, "{laid_at} at {width}");
        slots_free(&app);
    }

    /// A set's only candidate, shown, is asked for once however the
    /// window is resized; its laid size follows its `sizes`.
    #[test]
    fn the_same_candidate_is_laid_again_not_asked_again() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/one",
                    "text/html",
                    "<body style=margin:0><img sizes=50vw srcset='/a.png 400w'>",
                )
                .picture("https://example.org/a.png", &png(40, 10, [255, 0, 0])),
        );
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/one");
        pictured(&mut app);
        for width in [700, 400, 900] {
            resized(&mut app, surface(width));
            let (laid_at, want) = first_width(&app);
            assert!((laid_at - want / 20.0).abs() < 0.1, "{laid_at} at {want}");
        }
        assert_eq!(png_asks(&table), ["https://example.org/a.png"]);
        slots_free(&app);
    }

    /// A scale of two asks for the 2x candidate; back at one, the denser
    /// picture stays.
    #[test]
    fn a_greater_scale_asks_a_denser_candidate() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/x",
                    "text/html",
                    "<body style=margin:0><img src=/a.png srcset='/b.png 2x'>",
                )
                .picture("https://example.org/a.png", &png(3, 2, [255, 0, 0]))
                .picture("https://example.org/b.png", &png(6, 4, [0, 255, 0])),
        );
        // The same width in CSS px at each scale: the scale alone changes.
        let at = |scale: usize| {
            let width = 400 * scale + 2 * td_ui::CELL_WIDTH * scale;
            Surface::new(width, 600, Scale::new(scale as u8).unwrap()).unwrap()
        };
        let mut app = App::new(table.clone(), at(1), None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        typed(&mut app, "example.org/x");
        pictured(&mut app);
        assert_eq!(laid(&app).want.width, 400.0);
        resized(&mut app, at(2));
        assert_eq!(laid(&app).want.width, 400.0);
        assert_eq!(
            png_asks(&table),
            ["https://example.org/a.png", "https://example.org/b.png"]
        );
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 6, 4)]);
        resized(&mut app, at(1));
        assert_eq!(png_asks(&table).len(), 2);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/b.png")
        );
        slots_free(&app);
    }

    /// A source whose `media` stops matching gives way to the `img`'s
    /// `src`, though it is less dense: another holder is always asked.
    #[test]
    fn a_source_whose_media_stops_matching_is_switched() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/m",
                    "text/html",
                    "<body style=margin:0><picture>\
                     <source media='(min-width: 600px)' srcset='/wide.png 2x'>\
                     <img src=/narrow.png></picture>",
                )
                .picture("https://example.org/wide.png", &png(12, 4, [0, 255, 0]))
                .picture("https://example.org/narrow.png", &png(4, 4, [255, 0, 0])),
        );
        let mut app = app_of(table.clone(), 1200);
        typed(&mut app, "example.org/m");
        pictured(&mut app);
        resized(&mut app, surface(400));
        assert_eq!(
            png_asks(&table),
            [
                "https://example.org/wide.png",
                "https://example.org/narrow.png"
            ]
        );
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/narrow.png")
        );
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 4, 4)]);
        slots_free(&app);
    }

    /// A picture switched in a box its style fixes is drawn from a copy
    /// of its own pixels, not the copy the one before it had there.
    #[test]
    fn a_switched_picture_in_a_fixed_box_shows_its_own_pixels() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/m",
                    "text/html",
                    "<body style=margin:0><picture>\
                     <source media='(min-width: 600px)' srcset='/wide.png'>\
                     <img src=/narrow.png style=width:30px;height:9px></picture>",
                )
                .picture("https://example.org/wide.png", &png(12, 4, [0, 255, 0]))
                .picture("https://example.org/narrow.png", &png(4, 4, [255, 0, 0])),
        );
        let (green, red) = ([0, 255, 0, 255], [0, 0, 255, 255]);
        let mut app = app_of(table.clone(), 1200);
        typed(&mut app, "example.org/m");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 30, 9)]);
        assert_eq!(at(drawn(&app).0, 15, 4), green);
        resized(&mut app, surface(400));
        pictured(&mut app);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/narrow.png")
        );
        assert_eq!(fits(&app), vec![(nodes[0], 30, 9)]);
        let (fitted, factor) = drawn(&app);
        assert_eq!((fitted.width, fitted.height, factor), (30, 9, 1));
        for (x, y) in [(0, 0), (29, 0), (15, 4), (0, 8), (29, 8)] {
            assert_eq!(at(fitted, x, y), red, "{x},{y}");
        }
        slots_free(&app);
    }

    /// Leave the finished answer pending. Polling the window here could
    /// install it and start a fetch before the next resize.
    fn answered_resize(app: &mut App, width: usize) {
        app.renderer.idle();
        app.input(Input::Resize(surface(width)), &mut Board::default());
        app.renderer.idle();
        let running = app.current.relayout.as_ref().unwrap();
        assert!(
            matches!(*running.answer.lock().unwrap(), Some(Ok(_))),
            "missing successful relayout for {width}"
        );
    }

    /// Choosing waits for the newest relayout asked: one for a width
    /// another overtook, though it came, chooses nothing.
    #[test]
    fn choosing_again_waits_for_the_newest_relayout() {
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/d",
            "text/html",
            SWING,
        )));
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        answered_resize(&mut app, 700);
        app.input(Input::Resize(surface(1700)), &mut Board::default());
        pictured(&mut app);
        assert_eq!(
            png_asks(&table),
            ["https://example.org/s.png", "https://example.org/l.png"]
        );
        slots_free(&app);
    }

    /// A picture still out when it is chosen again is chosen again once
    /// it comes: shown, and counted shown while its replacement is out.
    #[test]
    fn a_picture_out_is_chosen_again_once_it_comes() {
        let table = swing(Table::default().page("https://example.org/o", "text/html", SWING));
        let s = "https://example.org/s.png";
        let m = "https://example.org/m.png";
        let (gate, _, mut apart) = gate_apart(table, &[], &[s, m]);
        let mut app = app_of(gate.clone(), 300);
        typed(&mut app, "example.org/o");
        asked(&mut app, &gate, s);
        app.input(Input::Resize(surface(700)), &mut Board::default());
        relaid(&mut app);
        assert_eq!(
            started(&gate)
                .iter()
                .filter(|url| url.ends_with(".png"))
                .count(),
            1
        );
        apart.remove(0).send(()).unwrap();
        asked(&mut app, &gate, m);
        until(&mut app, "s was not laid", |app| fits(app).len() == 1);
        assert_eq!(first_shown(&app).as_deref(), Some(s));
        let count = app.current.pictures.as_ref().unwrap().count(|_| true);
        assert_eq!((count.shown, count.of, count.not), (1, 1, 0));
        apart.remove(0).send(()).unwrap();
        pictured(&mut app);
        assert_eq!(first_shown(&app).as_deref(), Some(m));
        let pngs: Vec<_> = started(&gate)
            .into_iter()
            .filter(|url| url.ends_with(".png"))
            .collect();
        assert_eq!(pngs, [s, m]);
        slots_free(&app);
    }

    /// The picture a replacement takes the place of goes on the render
    /// thread, its charge with it: the term holds what a window opened
    /// at the new width holds.
    #[test]
    fn a_replaced_picture_goes_on_the_render_thread_with_its_charge() {
        // Its own host: a watch is the page's, whatever test opens it.
        let table = Arc::new(
            Table::default()
                .page("https://replaced.example/r", "text/html", SWING)
                .page("https://replaced.example/f", "text/html", SWING)
                .picture("https://replaced.example/s.png", &png(40, 10, [255, 0, 0]))
                .picture("https://replaced.example/m.png", &png(80, 20, [0, 255, 0]))
                .picture("https://replaced.example/l.png", &png(160, 40, [0, 0, 255])),
        );
        let told = pictures::tests::watch("https://replaced.example/r");
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "replaced.example/r");
        pictured(&mut app);
        assert!(told.try_iter().all(|(what, _)| what != "inline"));
        resized(&mut app, surface(700));
        let inline = heard(&mut app, &told, |(what, _)| *what == "inline");
        assert_eq!(inline, ("inline", true));
        let mut fresh = app_of(table.clone(), 700);
        typed(&mut fresh, "replaced.example/f");
        pictured(&mut fresh);
        let held = |app: &App| app.current.pictures.as_ref().unwrap().term().used();
        let want = held(&fresh);
        let deadline = std::time::Instant::now() + WAIT;
        while held(&app) != want {
            assert!(
                std::time::Instant::now() < deadline,
                "{} held, {want} wanted",
                held(&app)
            );
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        slots_free(&app);
        slots_free(&fresh);
    }

    /// The window at `surface`, its relayout come, and nothing more
    /// taken: a replacement come is not laid before `PICTURE_SETTLE`
    /// with the clock held.
    fn resized_held(app: &mut App, surface: Surface) {
        app.input(Input::Resize(surface), &mut Board::default());
        relaid(app);
    }

    /// `pictured`, the held clock moved on `PICTURE_SETTLE` each poll.
    fn pictured_ticking(app: &mut App) {
        let deadline = std::time::Instant::now() + WAIT;
        while app.current.pictures.as_ref().is_some_and(Pictures::busy)
            || app.current.relayout.is_some()
            || app.current.again
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the pictures did not come"
            );
            let now = app.clock.fixed.unwrap_or(0) + pictures::PICTURE_SETTLE;
            app.clock.fixed = Some(now);
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// Waits for `n` pictures to have come, laid or not.
    fn come(app: &mut App, n: u32) {
        until(app, "the pictures did not come", |app| {
            pictures::tests::came(app.current.pictures.as_ref().unwrap()) == n
        });
    }

    /// A replacement come but not yet laid is chosen again against: a
    /// wider window still asks the densest, which is shown and laid at
    /// its density; a narrower one keeps it, shown and laid at its own.
    #[test]
    fn a_replacement_come_and_not_laid_is_chosen_again_against() {
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/c",
            "text/html",
            SWING,
        )));
        let mut app = app_of(table.clone(), 300);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/c");
        pictured(&mut app);
        resized_held(&mut app, surface(700));
        come(&mut app, 2);
        resized_held(&mut app, surface(1700));
        pictured_ticking(&mut app);
        assert_eq!(
            png_asks(&table),
            [
                "https://example.org/s.png",
                "https://example.org/m.png",
                "https://example.org/l.png"
            ]
        );
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/l.png")
        );
        let (laid_at, width) = first_width(&app);
        assert!((laid_at - width / 10.0).abs() < 0.1, "{laid_at} at {width}");
        slots_free(&app);

        let table = Arc::new(swing(Table::default().page(
            "https://example.org/b",
            "text/html",
            SWING,
        )));
        let mut app = app_of(table.clone(), 300);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/b");
        pictured(&mut app);
        resized_held(&mut app, surface(700));
        come(&mut app, 2);
        resized_held(&mut app, surface(300));
        pictured_ticking(&mut app);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/m.png")
        );
        let (laid_at, width) = first_width(&app);
        assert!((laid_at - width / 10.0).abs() < 0.1, "{laid_at} at {width}");
        app.input(Input::Resize(surface(320)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(
            png_asks(&table),
            ["https://example.org/s.png", "https://example.org/m.png"]
        );
        let (laid_at, width) = first_width(&app);
        assert!((laid_at - width / 10.0).abs() < 0.1, "{laid_at} at {width}");
        slots_free(&app);
    }

    /// A relayout taken with another asked after it, that one wanting
    /// what the first laid, chooses again: no relayout follows it.
    #[test]
    fn a_relayout_with_nothing_after_it_to_redo_chooses_again() {
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/r",
            "text/html",
            SWING,
        )));
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/r");
        pictured(&mut app);
        answered_resize(&mut app, 1700);
        app.input(Input::Resize(surface(700)), &mut Board::default());
        app.input(Input::Resize(surface(1700)), &mut Board::default());
        pictured(&mut app);
        assert_eq!(
            png_asks(&table),
            ["https://example.org/s.png", "https://example.org/l.png"]
        );
        let (laid_at, width) = first_width(&app);
        assert!((laid_at - width / 10.0).abs() < 0.1, "{laid_at} at {width}");
        slots_free(&app);
    }

    /// A replacement whose ask the term refuses leaves the picture shown,
    /// and puts no answer for it.
    #[test]
    fn a_replacement_refused_before_it_is_asked_leaves_the_picture_shown() {
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/f",
            "text/html",
            SWING,
        )));
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/f");
        pictured(&mut app);
        app.input(Input::Resize(surface(700)), &mut Board::default());
        until(&mut app, "no replacement was chosen", |app| {
            app.current.pictures.as_ref().unwrap().wanted()
        });
        let term = app
            .current
            .pictures
            .as_ref()
            .unwrap()
            .term()
            .try_clone()
            .unwrap();
        let hold = term.charge(term.limit() - term.used()).unwrap();
        pictures::tests::PUTS.with(|puts| puts.set(0));
        for _ in 0..20 {
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(pictures::tests::PUTS.with(std::cell::Cell::get), 0);
        assert_eq!(refused(&app, 0), None);
        let count = app.current.pictures.as_ref().unwrap().count(|_| true);
        assert_eq!((count.shown, count.of, count.not), (1, 1, 0));
        assert_eq!(png_asks(&table), ["https://example.org/s.png"]);
        drop(hold);
        relaid(&mut app);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/s.png")
        );
        slots_free(&app);
    }

    /// A `sizes` the pictures term has not the room to answer keeps the
    /// density its picture was chosen at, and its choice: no 100vw.
    #[test]
    fn a_sizes_refused_for_memory_keeps_the_choice_and_its_density() {
        let markup = "<body style=margin:0><img sizes='(min-width: 5000px) calc(10vw + 3px),                       (min-width: 4000px) and (max-width: 4500px) 20vw,                       (orientation: portrait) and (min-width: 9000px) 30vw, 50vw'                       srcset='/s.png 400w, /m.png 800w, /l.png 1600w, /x.png 4000w'>";
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/z",
            "text/html",
            markup,
        )));
        let mut app = app_of(table.clone(), 700);
        typed(&mut app, "example.org/z");
        pictured(&mut app);
        assert_eq!(png_asks(&table), ["https://example.org/s.png"]);
        let (was, width) = first_width(&app);
        assert!((was - width / 20.0).abs() < 0.1, "{was} at {width}");
        let term = app
            .current
            .pictures
            .as_ref()
            .unwrap()
            .term()
            .try_clone()
            .unwrap();
        let hold = term.charge(term.limit() - term.used() - 1024).unwrap();
        resized(&mut app, surface(1700));
        let (laid_at, width) = first_width(&app);
        assert!(width > 1600.0);
        assert!(
            (laid_at - was).abs() < 0.1,
            "{laid_at} at {width}, was {was}"
        );
        let pictures = app.current.pictures.as_ref().unwrap();
        assert_eq!(pictures::tests::replacement(pictures, 0), None);
        assert_eq!(png_asks(&table), ["https://example.org/s.png"]);
        drop(hold);
        slots_free(&app);
    }

    /// A replacement refused gives way to a choice made while it was out
    /// only if that is worth asking over the picture shown: not the one
    /// shown itself.
    #[test]
    fn a_refused_replacement_asks_nothing_already_shown() {
        let wide = "https://example.org/wide.png";
        let narrow = "https://example.org/narrow.png";
        let table = Table::default()
            .page(
                "https://example.org/m",
                "text/html",
                "<body style=margin:0><picture>\
                 <source media='(min-width: 600px)' srcset='/wide.png 2x'>\
                 <img src=/narrow.png></picture>",
            )
            .picture(wide, &png(12, 4, [0, 255, 0]));
        let (gate, _, mut apart) = gate_apart(table, &[], &[narrow]);
        let mut app = app_of(gate.clone(), 1200);
        typed(&mut app, "example.org/m");
        pictured(&mut app);
        app.input(Input::Resize(surface(400)), &mut Board::default());
        relaid(&mut app);
        asked(&mut app, &gate, narrow);
        app.input(Input::Resize(surface(1200)), &mut Board::default());
        relaid(&mut app);
        // narrow is no picture the table has: refused.
        apart.remove(0).send(()).unwrap();
        pictured(&mut app);
        let pngs: Vec<_> = started(&gate)
            .into_iter()
            .filter(|url| url.ends_with(".png"))
            .collect();
        assert_eq!(pngs, [wide, narrow]);
        assert_eq!(first_shown(&app).as_deref(), Some(wide));
        slots_free(&app);
    }

    /// A choice kept for a replacement's refusal goes once that
    /// replacement has come: a later refusal asks nothing it held.
    #[test]
    fn a_choice_kept_for_a_refusal_goes_once_the_replacement_has_come() {
        let s = "https://example.org/s.png";
        let m = "https://example.org/m.png";
        let l = "https://example.org/l.png";
        // No l.png: asked for, refused.
        let short_of_l = |page: &str| {
            Arc::new(
                Table::default()
                    .page(page, "text/html", SWING)
                    .picture(s, &png(40, 10, [255, 0, 0]))
                    .picture(m, &png(80, 20, [0, 255, 0])),
            )
        };
        let table = short_of_l("https://example.org/a");
        let mut app = app_of(table.clone(), 300);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/a");
        pictured(&mut app);
        resized_held(&mut app, surface(700));
        come(&mut app, 2);
        resized_held(&mut app, surface(1700));
        pictured_ticking(&mut app);
        assert_eq!(png_asks(&table), [s, m, l]);
        assert_eq!(first_shown(&app).as_deref(), Some(m));
        slots_free(&app);

        let table = short_of_l("https://example.org/b");
        let mut app = app_of(table.clone(), 300);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/b");
        pictured(&mut app);
        resized_held(&mut app, surface(700));
        come(&mut app, 2);
        resized_held(&mut app, surface(710));
        pictured_ticking(&mut app);
        app.input(Input::Resize(surface(1700)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(png_asks(&table), [s, m, l]);
        assert_eq!(first_shown(&app).as_deref(), Some(m));
        slots_free(&app);
    }

    /// A picture short of memory for its `sizes` keeps its choice; one
    /// after it whose set needs none is chosen again.
    #[test]
    fn a_picture_short_of_memory_holds_back_no_other() {
        let markup = "<body style=margin:0><img sizes='(min-width: 5000px) calc(10vw + 3px), \
                      (min-width: 4000px) and (max-width: 4500px) 20vw, \
                      (orientation: portrait) and (min-width: 9000px) 30vw, 50vw' \
                      srcset='/s.png 400w, /m.png 800w, /l.png 1600w'>\
                      <img src=/a.png srcset='/b.png 2x'>";
        let table = Arc::new(swing(
            Table::default()
                .page("https://example.org/q", "text/html", markup)
                .picture("https://example.org/a.png", &png(3, 2, [255, 0, 0]))
                .picture("https://example.org/b.png", &png(6, 4, [0, 255, 0])),
        ));
        let at = |scale: usize| {
            let width = 400 * scale + 2 * td_ui::CELL_WIDTH * scale;
            Surface::new(width, 600, Scale::new(scale as u8).unwrap()).unwrap()
        };
        let mut app = App::new(table.clone(), at(1), None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        typed(&mut app, "example.org/q");
        pictured(&mut app);
        assert_eq!(
            in_runs(png_asks(&table), &[2]),
            ["https://example.org/a.png", "https://example.org/s.png"]
        );
        let term = app
            .current
            .pictures
            .as_ref()
            .unwrap()
            .term()
            .try_clone()
            .unwrap();
        let hold = term.charge(term.limit() - term.used() - 1024).unwrap();
        resized(&mut app, at(2));
        // The replacement after both came.
        assert_eq!(
            in_runs(png_asks(&table), &[2, 1]),
            [
                "https://example.org/a.png",
                "https://example.org/s.png",
                "https://example.org/b.png"
            ]
        );
        drop(hold);
        slots_free(&app);
    }

    /// A `source` whose `media` is short of memory holds every `img` of
    /// its picture to its choice: a later one is not chosen past it.
    #[test]
    fn a_source_short_of_memory_holds_its_pictures_imgs() {
        let markup = "<body style=margin:0><picture>\
                      <source media='(min-width: 5000px) and (max-width: 6000px), \
                      (min-width: 4000px) and (max-width: 4500px), \
                      (orientation: portrait) and (min-width: 9000px), (min-width: 1px)' \
                      srcset=/wide.png><img src=/a.png><img src=/c.png></picture>";
        let table = Arc::new(
            Table::default()
                .page("https://example.org/k", "text/html", markup)
                .picture("https://example.org/wide.png", &png(4, 4, [0, 255, 0]))
                .picture("https://example.org/a.png", &png(4, 4, [255, 0, 0]))
                .picture("https://example.org/c.png", &png(4, 4, [0, 0, 255])),
        );
        let mut app = app_of(table.clone(), 700);
        typed(&mut app, "example.org/k");
        pictured(&mut app);
        let wide = "https://example.org/wide.png";
        assert_eq!(png_asks(&table), [wide, wide]);
        let term = app
            .current
            .pictures
            .as_ref()
            .unwrap()
            .term()
            .try_clone()
            .unwrap();
        let hold = term.charge(term.limit() - term.used() - 512).unwrap();
        resized(&mut app, surface(900));
        assert_eq!(png_asks(&table), [wide, wide]);
        drop(hold);
        slots_free(&app);
    }

    // Falling back (DESIGN.md §10, "Choosing again").

    /// A picture of 1100 by 1000 pixels, 4.2 MiB decoded: past a 4 MiB
    /// pictures term, refused for room.
    fn roomy() -> Vec<u8> {
        png(1100, 1000, [5, 5, 5])
    }

    /// A window at `scale` over `table`, its pictures term 4 MiB.
    fn tight(table: Arc<dyn Fetcher>, scale: u8) -> App {
        let surface = Surface::new(800, 600, Scale::new(scale).unwrap()).unwrap();
        let mut app = App::new(table, surface, None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        app.pictures_term = 4 << 20;
        app
    }

    /// The `.png`s `gate` was asked for, in order.
    fn gate_pngs(gate: &Gate) -> Vec<String> {
        started(gate)
            .into_iter()
            .filter(|url| url.ends_with(".png"))
            .collect()
    }

    /// A PNG whose header names `width` by `height` pixels, interlaced so
    /// it has no smaller size, its body one pixel's: refused by its size
    /// before any is decoded.
    fn png_claiming(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = png(1, 1, [0, 0, 0]);
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        bytes[28] = 1;
        let mut crc = 0xffff_ffffu32;
        for &byte in &bytes[12..29] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        bytes[29..33].copy_from_slice(&(!crc).to_be_bytes());
        bytes
    }

    /// A candidate the term has not the room to decode gives way to the
    /// one just below it, shown; one the screen's density no lower
    /// candidate is asked for after it.
    #[test]
    fn a_candidate_refused_for_room_falls_to_the_one_below() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/f",
                    "text/html",
                    "<body style=margin:0><img src=/src.png srcset='/one.png 1x, /big.png 2x'>",
                )
                .picture("https://example.org/one.png", &png(4, 4, [0, 255, 0]))
                .picture("https://example.org/big.png", &roomy())
                .picture("https://example.org/src.png", &png(2, 2, [255, 0, 0])),
        );
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/f");
        pictured(&mut app);
        assert_eq!(
            png_asks(&table),
            ["https://example.org/big.png", "https://example.org/one.png"]
        );
        assert_eq!(refused(&app, 0), None);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/one.png")
        );
        let nodes = picture_nodes(&app);
        // At 1x, on a screen of 2.
        assert_eq!(fits(&app), vec![(nodes[0], 8, 8)]);
        // A wider window chooses nothing at or above it again.
        resized(
            &mut app,
            Surface::new(1200, 600, Scale::new(2).unwrap()).unwrap(),
        );
        assert_eq!(png_asks(&table).len(), 2);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/one.png")
        );
        slots_free(&app);
    }

    /// A `w` set whose only candidate is refused for room falls to the
    /// `img`'s `src`; a `source`'s set refused falls to nothing.
    #[test]
    fn a_set_refused_whole_falls_to_its_src_and_a_sources_to_none() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/w",
                    "text/html",
                    "<body style=margin:0><img src=/src.png sizes=100vw srcset='/big.png 1100w'>",
                )
                .page(
                    "https://example.org/s",
                    "text/html",
                    "<body style=margin:0><picture><source srcset='/big.png 2x'>\
                     <img src=/src.png></picture>",
                )
                .picture("https://example.org/big.png", &roomy())
                .picture("https://example.org/src.png", &png(2, 2, [255, 0, 0])),
        );
        let mut app = tight(table.clone(), 1);
        typed(&mut app, "example.org/w");
        pictured(&mut app);
        assert_eq!(
            png_asks(&table),
            ["https://example.org/big.png", "https://example.org/src.png"]
        );
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/src.png")
        );
        table.asked.lock().unwrap().clear();
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/s");
        pictured(&mut app);
        assert_eq!(png_asks(&table), ["https://example.org/big.png"]);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        slots_free(&app);
    }

    /// A candidate refused for any but td's own bounds, a fetch that
    /// failed or a body that does not decode, asks nothing lower.
    #[test]
    fn a_failed_candidate_falls_to_nothing() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/n",
                    "text/html",
                    "<body style=margin:0><img src=/src.png srcset='/one.png 1x, /gone.png 2x'>\
                     <img src=/src.png srcset='/one.png 1x, /junk.png 2x'>",
                )
                .picture("https://example.org/one.png", &png(4, 4, [0, 255, 0]))
                .picture("https://example.org/junk.png", b"no picture at all")
                .picture("https://example.org/src.png", &png(2, 2, [255, 0, 0])),
        );
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/n");
        pictured(&mut app);
        let mut asked = png_asks(&table);
        asked.sort();
        assert_eq!(
            asked,
            [
                "https://example.org/gone.png",
                "https://example.org/junk.png"
            ]
        );
        assert_eq!(refused(&app, 0), Some(pictures::Why::Failed));
        assert_eq!(refused(&app, 1), Some(pictures::Why::Failed));
        slots_free(&app);
    }

    /// A replacement refused for room leaves the picture shown, asks
    /// nothing lower, and is not chosen again.
    #[test]
    fn a_replacement_refused_for_room_is_not_chosen_again() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/p",
                    "text/html",
                    "<body style=margin:0><img srcset='/s.png 400w, /m.png 800w'>",
                )
                .picture("https://example.org/s.png", &png(40, 10, [255, 0, 0]))
                .picture("https://example.org/m.png", &roomy()),
        );
        let mut app = app_of(table.clone(), 300);
        app.pictures_term = 4 << 20;
        typed(&mut app, "example.org/p");
        pictured(&mut app);
        resized(&mut app, surface(700));
        assert_eq!(
            png_asks(&table),
            ["https://example.org/s.png", "https://example.org/m.png"]
        );
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/s.png")
        );
        assert_eq!(refused(&app, 0), None);
        resized(&mut app, surface(900));
        assert_eq!(png_asks(&table).len(), 2);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/s.png")
        );
        slots_free(&app);
    }

    /// A replacement refused for room, out as the window changed, gives
    /// way to the one below its ceiling in the environment now, chosen
    /// as it is asked: another holder's, or a lower one of its set, worth
    /// asking over the picture shown.
    #[test]
    fn a_replacement_refused_for_room_gives_way_to_the_choice_below_it() {
        // Another holder chosen while it was out.
        let m = "https://example.org/m.png";
        let table = Table::default()
            .page(
                "https://example.org/p",
                "text/html",
                "<body style=margin:0><picture>\
                 <source media='(min-width: 1000px)' srcset=/wide.png>\
                 <img srcset='/s.png 400w, /m.png 800w'></picture>",
            )
            .picture("https://example.org/s.png", &png(40, 10, [255, 0, 0]))
            .picture(m, &roomy())
            .picture("https://example.org/wide.png", &png(100, 10, [0, 0, 255]));
        let (gate, _, mut apart) = gate_apart(table, &[], &[m]);
        let mut app = app_of(gate.clone(), 300);
        app.pictures_term = 4 << 20;
        typed(&mut app, "example.org/p");
        pictured(&mut app);
        app.input(Input::Resize(surface(700)), &mut Board::default());
        relaid(&mut app);
        asked(&mut app, &gate, m);
        app.input(Input::Resize(surface(1100)), &mut Board::default());
        relaid(&mut app);
        apart.remove(0).send(()).unwrap();
        pictured(&mut app);
        let wide = "https://example.org/wide.png";
        assert_eq!(gate_pngs(&gate), ["https://example.org/s.png", m, wide]);
        assert_eq!(first_shown(&app).as_deref(), Some(wide));
        slots_free(&app);
        // A lower one of its set chosen while it was out.
        let l = "https://example.org/l.png";
        let table = Table::default()
            .page("https://example.org/q", "text/html", SWING)
            .picture("https://example.org/s.png", &png(40, 10, [255, 0, 0]))
            .picture("https://example.org/m.png", &png(80, 20, [0, 255, 0]))
            .picture(l, &roomy());
        let (gate, _, mut apart) = gate_apart(table, &[], &[l]);
        let mut app = app_of(gate.clone(), 300);
        app.pictures_term = 4 << 20;
        typed(&mut app, "example.org/q");
        pictured(&mut app);
        app.input(Input::Resize(surface(1500)), &mut Board::default());
        relaid(&mut app);
        asked(&mut app, &gate, l);
        app.input(Input::Resize(surface(700)), &mut Board::default());
        relaid(&mut app);
        apart.remove(0).send(()).unwrap();
        pictured(&mut app);
        let m = "https://example.org/m.png";
        assert_eq!(gate_pngs(&gate), ["https://example.org/s.png", l, m]);
        assert_eq!(first_shown(&app).as_deref(), Some(m));
        slots_free(&app);
    }

    /// A replacement refused for room with the window unchanged asks the
    /// one below it worth asking, as a window a pixel wider would: the
    /// choice is the environment's, not the order the refusals came in.
    #[test]
    fn a_replacement_refused_for_room_asks_what_a_pixel_more_would() {
        let l = "https://example.org/l.png";
        let table = Arc::new(
            Table::default()
                .page("https://example.org/q", "text/html", SWING)
                .picture("https://example.org/s.png", &png(40, 10, [255, 0, 0]))
                .picture("https://example.org/m.png", &png(80, 20, [0, 255, 0]))
                .picture(l, &roomy()),
        );
        let mut app = app_of(table.clone(), 300);
        app.pictures_term = 4 << 20;
        typed(&mut app, "example.org/q");
        pictured(&mut app);
        resized(&mut app, surface(1500));
        let m = "https://example.org/m.png";
        assert_eq!(png_asks(&table), ["https://example.org/s.png", l, m]);
        assert_eq!(first_shown(&app).as_deref(), Some(m));
        resized(&mut app, surface(1501));
        assert_eq!(png_asks(&table).len(), 3);
        slots_free(&app);
    }

    /// A choice the term refuses at the ask, nothing fetched and nothing
    /// learned of it, is refused for room and falls to nothing; a later
    /// choice worth asking over it asks once there is room.
    #[test]
    fn a_candidate_refused_at_the_ask_is_asked_again_once_room_frees() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/q",
                    "text/html",
                    "<body style=margin:0><img src=/i.png \
                     srcset='/s.png 400w, /m.png 800w, /l.png 1600w'>",
                )
                .picture("https://example.org/m.png", &png(80, 20, [0, 255, 0]))
                .picture("https://example.org/l.png", &png(160, 40, [0, 0, 255])),
        );
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/q");
        pictured(&mut app);
        // No s.png: failed, chosen again over at another width.
        assert_eq!(refused(&app, 0), Some(pictures::Why::Failed));
        app.input(Input::Resize(surface(700)), &mut Board::default());
        until(&mut app, "nothing was chosen again", |app| {
            app.current.pictures.as_ref().unwrap().wanted()
        });
        let term = app
            .current
            .pictures
            .as_ref()
            .unwrap()
            .term()
            .try_clone()
            .unwrap();
        let hold = term.charge(term.limit() - term.used()).unwrap();
        for _ in 0..20 {
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(png_asks(&table), ["https://example.org/s.png"]);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        let pictures = app.current.pictures.as_ref().unwrap();
        assert_eq!(pictures::tests::refusals(pictures, 0), 0);
        drop(hold);
        resized(&mut app, surface(1700));
        let l = "https://example.org/l.png";
        assert_eq!(png_asks(&table), ["https://example.org/s.png", l]);
        assert_eq!(first_shown(&app).as_deref(), Some(l));
        slots_free(&app);
    }

    /// A replacement the term refuses at the ask sets no ceiling: a
    /// wider window, once there is room, asks the one it chooses.
    #[test]
    fn a_replacement_refused_at_the_ask_is_chosen_again() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/k",
                    "text/html",
                    "<body style=margin:0><img srcset='/s.png 400w, /m.png 800w, /l.png 1600w'>",
                )
                .picture("https://example.org/s.png", &png(40, 10, [255, 0, 0]))
                .picture("https://example.org/m.png", &png(80, 20, [0, 255, 0]))
                .picture("https://example.org/l.png", &png(160, 40, [0, 0, 255])),
        );
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/k");
        pictured(&mut app);
        app.input(Input::Resize(surface(700)), &mut Board::default());
        until(&mut app, "nothing was chosen again", |app| {
            app.current.pictures.as_ref().unwrap().wanted()
        });
        let term = app
            .current
            .pictures
            .as_ref()
            .unwrap()
            .term()
            .try_clone()
            .unwrap();
        let hold = term.charge(term.limit() - term.used()).unwrap();
        for _ in 0..20 {
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(png_asks(&table), ["https://example.org/s.png"]);
        drop(hold);
        resized(&mut app, surface(900));
        let l = "https://example.org/l.png";
        assert_eq!(png_asks(&table), ["https://example.org/s.png", l]);
        assert_eq!(first_shown(&app).as_deref(), Some(l));
        slots_free(&app);
    }

    /// A picture falls at most `MAX_FALLBACKS` times: each candidate of
    /// its set refused, it is asked for once and four times below, then
    /// refused.
    #[test]
    fn a_picture_falls_at_most_max_fallbacks_times() {
        let mut srcset = String::new();
        let mut table = Table::default();
        for n in 1..=6 {
            srcset.push_str(&format!("/b{n}.png 0.{n}x, "));
            table = table.picture(&format!("https://example.org/b{n}.png"), &roomy());
        }
        let table = Arc::new(table.page(
            "https://example.org/c",
            "text/html",
            &format!(
                "<body style=margin:0><picture>\
                 <source media='(max-width: 500px)' srcset=/narrow.png>\
                 <img srcset='{srcset}'></picture>"
            ),
        ));
        let mut app = tight(table.clone(), 1);
        typed(&mut app, "example.org/c");
        pictured(&mut app);
        assert_eq!(
            png_asks(&table),
            [
                "https://example.org/b6.png",
                "https://example.org/b5.png",
                "https://example.org/b4.png",
                "https://example.org/b3.png",
                "https://example.org/b2.png"
            ]
        );
        assert_eq!(1 + usize::from(pictures::MAX_FALLBACKS), 5);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        // Refused for good: another width, its `source` now chosen, asks
        // nothing.
        resized(&mut app, surface(400));
        assert_eq!(png_asks(&table).len(), 5);
        slots_free(&app);
    }

    /// A choice made again while the last a picture may fall to was out
    /// is not asked once that is refused: the cap holds through it.
    #[test]
    fn the_fallback_cap_holds_through_a_choice_made_while_out() {
        // Another holder chosen while its last was out.
        let mut srcset = String::new();
        let mut table = Table::default();
        for n in 1..=6 {
            srcset.push_str(&format!("/b{n}.png 0.{n}x, "));
            table = table.picture(&format!("https://example.org/b{n}.png"), &roomy());
        }
        let table = table.page(
            "https://example.org/c",
            "text/html",
            &format!(
                "<body style=margin:0><picture>\
                 <source media='(max-width: 500px)' srcset=/narrow.png>\
                 <img srcset='{srcset}'></picture>"
            ),
        );
        let b2 = "https://example.org/b2.png";
        let (gate, _, mut apart) = gate_apart(table, &[], &[b2]);
        let mut app = app_of(gate.clone(), 800);
        app.pictures_term = 4 << 20;
        typed(&mut app, "example.org/c");
        asked(&mut app, &gate, b2);
        app.input(Input::Resize(surface(400)), &mut Board::default());
        relaid(&mut app);
        apart.remove(0).send(()).unwrap();
        pictured(&mut app);
        let b = |n: usize| format!("https://example.org/b{n}.png");
        assert_eq!(gate_pngs(&gate), [b(6), b(5), b(4), b(3), b(2)]);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        slots_free(&app);
        // A denser one of its set chosen while its last was out.
        let mut srcset = String::new();
        let mut table = Table::default();
        for n in 1..=7 {
            srcset.push_str(&format!("/c{n}.png {}w, ", 310 * n));
            table = table.picture(&format!("https://example.org/c{n}.png"), &roomy());
        }
        let table = table.page(
            "https://example.org/d",
            "text/html",
            &format!("<body style=margin:0><img srcset='{srcset}'>"),
        );
        let c = |n: usize| format!("https://example.org/c{n}.png");
        let (gate, _, mut apart) = gate_apart(table, &[], &[&c(4), &c(1)]);
        let mut app = app_of(gate.clone(), 2400);
        app.pictures_term = 4 << 20;
        typed(&mut app, "example.org/d");
        asked(&mut app, &gate, &c(4));
        app.input(Input::Resize(surface(300)), &mut Board::default());
        relaid(&mut app);
        apart.remove(0).send(()).unwrap();
        asked(&mut app, &gate, &c(1));
        app.input(Input::Resize(surface(2400)), &mut Board::default());
        relaid(&mut app);
        apart.remove(0).send(()).unwrap();
        pictured(&mut app);
        assert_eq!(gate_pngs(&gate), [c(7), c(6), c(5), c(4), c(1)]);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        slots_free(&app);
    }

    /// Refusals of another holder's candidates count to the cap too: a
    /// window flipped across a `media` breakpoint, both holders' 2x past
    /// the term, asks for them five times in all, then nothing more.
    #[test]
    fn a_window_flipped_across_a_breakpoint_asks_at_most_five_refused() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/f",
                    "text/html",
                    "<body style=margin:0><picture>\
                     <source media='(min-width: 600px)' srcset='/w1.png 1x, /wb.png 2x'>\
                     <img srcset='/b1.png 1x, /b.png 2x'></picture>",
                )
                .picture("https://example.org/b1.png", &png(4, 4, [255, 0, 0]))
                .picture("https://example.org/w1.png", &png(8, 4, [0, 255, 0]))
                .picture("https://example.org/b.png", &roomy())
                .picture("https://example.org/wb.png", &roomy()),
        );
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/f");
        pictured(&mut app);
        let narrow = || Surface::new(800, 600, Scale::new(2).unwrap()).unwrap();
        let wide = || Surface::new(1600, 600, Scale::new(2).unwrap()).unwrap();
        let refused_asks = |table: &Table| {
            png_asks(table)
                .into_iter()
                .filter(|url| url.ends_with("/b.png") || url.ends_with("/wb.png"))
                .count()
        };
        for _ in 0..3 {
            resized(&mut app, wide());
            resized(&mut app, narrow());
        }
        assert_eq!(refused_asks(&table), 5);
        let asked = png_asks(&table).len();
        resized(&mut app, wide());
        resized(&mut app, narrow());
        assert_eq!(png_asks(&table).len(), asked);
        assert!(first_shown(&app).is_some());
        slots_free(&app);
    }

    /// A `src` naming a candidate of its set is not asked for again as
    /// the set's bottom.
    #[test]
    fn a_src_naming_a_candidate_is_not_asked_again() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/a",
                    "text/html",
                    "<body style=margin:0><img src=/a.png srcset='/a.png 1x, /a2.png 2x'>",
                )
                .picture("https://example.org/a.png", &roomy())
                .picture("https://example.org/a2.png", &roomy()),
        );
        let mut app = tight(table.clone(), 1);
        typed(&mut app, "example.org/a");
        pictured(&mut app);
        assert_eq!(png_asks(&table), ["https://example.org/a.png"]);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        slots_free(&app);
        // A `src` of the set at 1x naming the denser candidate refused.
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/r",
                    "text/html",
                    "<body style=margin:0><img src=/r.png srcset='/r.png 2x'>",
                )
                .picture("https://example.org/r.png", &roomy()),
        );
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/r");
        pictured(&mut app);
        assert_eq!(png_asks(&table), ["https://example.org/r.png"]);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        slots_free(&app);
    }

    /// Escape with a replacement's refusal by td's bounds put and not
    /// yet taken stops it too: nothing is chosen below it or asked
    /// after, and the pictures are not left busy.
    #[test]
    fn escape_stops_a_replacement_refused_and_not_yet_taken() {
        let l = "https://stopped.example/l.png";
        let table = Table::default()
            .page("https://stopped.example/x", "text/html", SWING)
            .picture("https://stopped.example/s.png", &png(40, 10, [255, 0, 0]))
            .picture("https://stopped.example/m.png", &png(80, 20, [0, 255, 0]))
            .picture(l, &roomy());
        let (gate, _, mut apart) = gate_apart(table, &[], &[l]);
        let mut app = app_of(gate.clone(), 300);
        app.pictures_term = 4 << 20;
        typed(&mut app, "stopped.example/x");
        pictured(&mut app);
        app.input(Input::Resize(surface(1500)), &mut Board::default());
        relaid(&mut app);
        asked(&mut app, &gate, l);
        apart.remove(0).send(()).unwrap();
        // Its refusal put, the window not polled.
        let deadline = std::time::Instant::now() + WAIT;
        while pictures::tests::ready(app.current.pictures.as_ref().unwrap()) == 0 {
            assert!(std::time::Instant::now() < deadline, "l was not answered");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        key(&mut app, "Escape");
        assert_eq!(app.status_text(), "pictures stopped");
        for _ in 0..20 {
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!app.current.pictures.as_ref().unwrap().busy());
        // Nothing asked after, a resize's choosing again included.
        resized(&mut app, surface(700));
        assert_eq!(gate_pngs(&gate), ["https://stopped.example/s.png", l]);
        slots_free(&app);
    }

    /// td-ui's pixel bound, one of td's own, falls as room does; with
    /// nothing lower the picture is refused as failed, as it was.
    #[test]
    fn a_candidate_past_the_pixel_bound_falls_to_the_one_below() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/h",
                    "text/html",
                    "<body style=margin:0><img src=/src.png srcset='/one.png 1x, /huge.png 2x'>",
                )
                .page(
                    "https://example.org/i",
                    "text/html",
                    "<body style=margin:0><img src=/huge.png>",
                )
                .picture("https://example.org/one.png", &png(4, 4, [0, 255, 0]))
                .picture("https://example.org/huge.png", &png_claiming(8192, 2049))
                .picture("https://example.org/src.png", &png(2, 2, [255, 0, 0])),
        );
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/h");
        pictured(&mut app);
        let one = "https://example.org/one.png";
        assert_eq!(png_asks(&table), ["https://example.org/huge.png", one]);
        assert_eq!(first_shown(&app).as_deref(), Some(one));
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/i");
        pictured(&mut app);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Failed));
        slots_free(&app);
    }

    /// A `data:` candidate the render thread has not the room to decode
    /// falls as a fetched one does; a `data:` `src` with no set is
    /// refused as it was.
    #[test]
    fn a_data_candidate_refused_for_room_falls_to_the_one_below() {
        let big = base64(&roomy());
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/d",
                    "text/html",
                    &format!(
                        "<body style=margin:0><img src=/src.png \
                         srcset=\"/one.png 1x, data:image/png;base64,{big} 2x\">"
                    ),
                )
                .page(
                    "https://example.org/e",
                    "text/html",
                    &format!("<body style=margin:0><img src=\"data:image/png;base64,{big}\">"),
                )
                .picture("https://example.org/one.png", &png(4, 4, [0, 255, 0]))
                .picture("https://example.org/src.png", &png(2, 2, [255, 0, 0])),
        );
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        assert_eq!(png_asks(&table), ["https://example.org/one.png"]);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/one.png")
        );
        assert_eq!(
            pictures::tests::refusals(app.current.pictures.as_ref().unwrap(), 0),
            1
        );
        let mut app = tight(table.clone(), 2);
        typed(&mut app, "example.org/e");
        pictured(&mut app);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        assert_eq!(png_asks(&table), ["https://example.org/one.png"]);
        slots_free(&app);
    }

    /// A page with no candidates refuses as it did: no fallback.
    #[test]
    fn a_page_with_no_candidates_falls_to_nothing() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/v",
                    "text/html",
                    "<body style=margin:0><img src=/big.png><img src=/small.png>",
                )
                .picture("https://example.org/big.png", &roomy())
                .picture("https://example.org/small.png", &png(4, 4, [0, 255, 0])),
        );
        let mut app = tight(table.clone(), 1);
        typed(&mut app, "example.org/v");
        pictured(&mut app);
        assert_eq!(
            in_runs(png_asks(&table), &[2]),
            [
                "https://example.org/big.png",
                "https://example.org/small.png"
            ]
        );
        assert_eq!(refused(&app, 0), Some(pictures::Why::Room));
        assert_eq!(
            pictures::tests::refusals(app.current.pictures.as_ref().unwrap(), 0),
            0
        );
        slots_free(&app);
    }

    /// A page whose `sizes` is in `vh` chooses again on a height alone.
    #[test]
    fn a_taller_window_chooses_again_by_a_height_sizes() {
        let markup = "<body style=margin:0><img sizes=50vh                       srcset='/s.png 400w, /m.png 800w, /l.png 1600w'>";
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/h",
            "text/html",
            markup,
        )));
        let mut app = app_of(table.clone(), 700);
        typed(&mut app, "example.org/h");
        pictured(&mut app);
        assert_eq!(png_asks(&table), ["https://example.org/s.png"]);
        resized(
            &mut app,
            Surface::new(700, 2400, Scale::new(1).unwrap()).unwrap(),
        );
        assert_eq!(
            png_asks(&table),
            ["https://example.org/s.png", "https://example.org/l.png"]
        );
        slots_free(&app);
    }

    /// One settle's replaced pictures go to the render thread together,
    /// though its lane is held full: none is dropped on the window's.
    #[test]
    fn a_settles_replaced_pictures_go_on_the_render_thread_together() {
        let page = "https://many.example/many";
        let mut markup = String::from("<body style=margin:0>");
        let mut table = Table::default();
        for n in 0..16 {
            // Laid at a width of its own, from a copy: the layout holds
            // the copy, the pictures the picture.
            markup.push_str(&format!(
                "<img width=7 src=/a{n}.png srcset='/b{n}.png 2x'>"
            ));
            table = table
                .picture(
                    &format!("https://many.example/a{n}.png"),
                    &png(3, 2, [255, 0, 0]),
                )
                .picture(
                    &format!("https://many.example/b{n}.png"),
                    &png(6, 4, [0, 255, 0]),
                );
        }
        let table = Arc::new(table.page(page, "text/html", &markup));
        let told = pictures::tests::watch(page);
        let at = |scale: usize| {
            let width = 400 * scale + 2 * td_ui::CELL_WIDTH * scale;
            Surface::new(width, 600, Scale::new(scale as u8).unwrap()).unwrap()
        };
        let mut app = App::new(table.clone(), at(1), None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "many.example/many");
        pictured_ticking(&mut app);
        resized_held(&mut app, at(2));
        come(&mut app, 32);
        let held = hold_render(&app);
        let now = app.clock.fixed.unwrap() + pictures::PICTURE_SETTLE;
        app.clock.fixed = Some(now);
        app.poll(0);
        drop(held);
        pictured_ticking(&mut app);
        slots_free(&app);
        drained(&app.renderer);
        let inlines: Vec<_> = told
            .try_iter()
            .filter(|(what, _)| *what == "inline")
            .collect();
        assert_eq!(inlines, vec![("inline", true); 16]);
    }

    /// A resize while a relayout runs makes no pictures set: only the
    /// relayout asked evaluates the pictures' `sizes`.
    #[test]
    fn a_resize_while_a_relayout_runs_evaluates_no_sizes() {
        let table = Arc::new(swing(Table::default().page(
            "https://example.org/e",
            "text/html",
            SWING,
        )));
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/e");
        pictured(&mut app);
        let _held = hold_render(&app);
        SETS.with(|sets| sets.set(0));
        for width in [500, 600, 700] {
            app.input(Input::Resize(surface(width)), &mut Board::default());
        }
        assert!(app.current.relayout.is_some());
        assert_eq!(SETS.with(std::cell::Cell::get), 1);
    }

    /// A `data:` replacement is not held back by a fetched one out for a
    /// picture that was a `data:` one.
    #[test]
    fn a_data_replacement_is_not_held_by_a_fetched_one() {
        let one = base64(&png(3, 2, [255, 0, 0]));
        let two = base64(&png(6, 4, [0, 255, 0]));
        let big = "https://example.org/big.png";
        let markup = format!(
            "<body style=margin:0><img src=\"data:image/png;base64,{one}\" srcset='/big.png 2x'>\
             <img src=/x.png srcset=\"data:image/png;base64,{two} 2x\">"
        );
        let table = Table::default()
            .page("https://example.org/d", "text/html", &markup)
            .picture(big, &png(6, 4, [0, 0, 255]))
            .picture("https://example.org/x.png", &png(3, 2, [0, 0, 255]));
        let (gate, _, mut apart) = gate_apart(table, &[], &[big]);
        let at = |scale: usize| {
            let width = 400 * scale + 2 * td_ui::CELL_WIDTH * scale;
            Surface::new(width, 600, Scale::new(scale as u8).unwrap()).unwrap()
        };
        let mut app = App::new(gate.clone(), at(1), None).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        app.input(Input::Resize(at(2)), &mut Board::default());
        relaid(&mut app);
        asked(&mut app, &gate, big);
        come(&mut app, 3);
        apart.remove(0).send(()).unwrap();
        pictured(&mut app);
        slots_free(&app);
    }

    /// A page with no `srcset` and no `picture` source asks for nothing
    /// again on a resize, and its pictures term holds what it held.
    #[test]
    fn a_resize_asks_a_page_with_no_candidates_for_nothing() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/p",
                    "text/html",
                    "<body style=margin:0><img src=/a.png>\
                     <picture><img src=/b.png></picture>",
                )
                .picture("https://example.org/a.png", &png(40, 10, [255, 0, 0]))
                .picture("https://example.org/b.png", &png(80, 20, [0, 255, 0])),
        );
        let mut app = app_of(table.clone(), 300);
        typed(&mut app, "example.org/p");
        pictured(&mut app);
        slots_free(&app);
        let held = |app: &App| app.current.pictures.as_ref().unwrap().term().used();
        let before = held(&app);
        for (width, scale) in [(700, 1), (700, 2), (400, 1)] {
            resized(
                &mut app,
                Surface::new(width, 600, Scale::new(scale).unwrap()).unwrap(),
            );
            assert_eq!(
                in_runs(png_asks(&table), &[2]),
                ["https://example.org/a.png", "https://example.org/b.png"]
            );
        }
        slots_free(&app);
        app.renderer.idle();
        assert_eq!(held(&app), before);
    }

    /// A source's `media` is answered for the width the page is laid at:
    /// a wide window takes it, a narrow one the `img`'s `src`.
    #[test]
    fn a_pictures_media_source_follows_the_width() {
        for (width, want, size) in [
            (1200, "https://example.org/wide.png", (12, 4)),
            (400, "https://example.org/narrow.png", (4, 4)),
        ] {
            let table = Arc::new(
                Table::default()
                    .page(
                        "https://example.org/m",
                        "text/html",
                        "<body style=margin:0><picture>\
                         <source media='(min-width: 600px)' srcset=/wide.png>\
                         <img src=/narrow.png></picture>",
                    )
                    .picture("https://example.org/wide.png", &png(12, 4, [0, 255, 0]))
                    .picture("https://example.org/narrow.png", &png(4, 4, [255, 0, 0])),
            );
            let surface = Surface::new(width, 600, Scale::new(1).unwrap()).unwrap();
            let mut app = App::new(table.clone(), surface, None).unwrap();
            app.style_wait = std::time::Duration::from_secs(60);
            typed(&mut app, "example.org/m");
            pictured(&mut app);
            let urls: Vec<_> = asks(&table, ".png")
                .into_iter()
                .map(|(url, _)| url)
                .collect();
            assert_eq!(urls, [want], "at {width}");
            let nodes = picture_nodes(&app);
            assert_eq!(fits(&app), vec![(nodes[0], size.0, size.1)], "at {width}");
            slots_free(&app);
        }
    }

    /// A `picture` with sources alone, its `img` with no `src`, is shown
    /// in place of the `img`'s alt text, and opens its source's address.
    #[test]
    fn a_picture_with_sources_only_shows_one() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/o",
                    "text/html",
                    "<body style=margin:0><p>top<p><picture>\
                     <source media=print srcset=/print.png>\
                     <source srcset='/one.png, /two.png 2x'><img alt=qqq></picture>",
                )
                .picture("https://example.org/one.png", &png(30, 20, [255, 0, 0]))
                .picture("https://example.org/two.png", &png(60, 40, [0, 255, 0])),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/o");
        assert!(glyph_text(&mut app).contains("qqq"));
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 30, 20)]);
        assert_eq!(glyph_text(&mut app), "top");
        let urls: Vec<_> = asks(&table, ".png")
            .into_iter()
            .map(|(url, _)| url)
            .collect();
        assert_eq!(urls, ["https://example.org/one.png"]);
        let img = laid(&app).tree().pictures()[0];
        assert_eq!(
            app.src_shown(img).map(|src| src.to_string()).as_deref(),
            Some("https://example.org/one.png")
        );
        assert_eq!(notes(&mut app), "");
        slots_free(&app);
    }

    #[test]
    fn a_refused_picture_keeps_its_placeholder_and_is_noted() {
        let good = png(4, 4, [0, 255, 0]);
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/r",
                    "text/html",
                    "<img src=/gone.png alt=a0><img src=/e404.png alt=a1>\
                     <img src=/x.png alt=a2><img src=/bad.png alt=a3>\
                     <img src=/s.svg alt=a4><img src=http://example.org/m.png alt=a5>\
                     <img src=/ok.gif alt=a6><img src=mailto:x@example.org alt=a7>\
                     <img src='  ' alt=a8>",
                )
                .reply(
                    "https://example.org/e404.png",
                    404,
                    &[("content-type", "image/png")],
                    &good,
                )
                .reply(
                    "https://example.org/x.png",
                    200,
                    &[("content-type", "image/svg+xml")],
                    &good,
                )
                .reply(
                    "https://example.org/bad.png",
                    200,
                    &[("content-type", "image/png")],
                    b"not a picture",
                )
                // Sniffed: what it is, whatever its type says.
                .reply(
                    "https://example.org/ok.gif",
                    200,
                    &[("content-type", "image/gif")],
                    &good,
                )
                // Markup that is not declared an SVG is no picture.
                .reply(
                    "https://example.org/s.svg",
                    200,
                    &[("content-type", "text/xml")],
                    b"<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'/>",
                )
                .picture("http://example.org/m.png", &good),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/r");
        pictured(&mut app);
        // The blank `src` names no picture.
        let nodes = picture_nodes(&app);
        assert_eq!(nodes.len(), 8);
        assert_eq!(fits(&app), vec![(nodes[6], 4, 4)]);
        use pictures::Why::{Failed, Skipped};
        let why: Vec<_> = (0..8).map(|at| refused(&app, at)).collect();
        assert_eq!(
            why,
            [
                Some(Failed),
                Some(Failed),
                Some(Failed),
                Some(Failed),
                Some(Failed),
                Some(Failed),
                None,
                Some(Skipped)
            ]
        );
        assert_eq!(notes(&mut app), "7 of the page's 8 pictures are not shown");
        // An SVG is asked; mixed content never is.
        let urls = table.urls();
        assert!(urls.iter().any(|url| url.ends_with("/s.svg")), "{urls:?}");
        assert!(!urls.iter().any(|url| url.starts_with("http:")), "{urls:?}");
        // Each refused keeps its placeholder and alt text.
        let glyphs = glyph_text(&mut app);
        assert_eq!(glyphs, "a0a1a2a3a4a5a7a8");
        slots_free(&app);
    }

    /// SVG pictures through a page: an `img`'s, a `data:` one's, a `2x`
    /// candidate's of each and a `picture`'s `img`'s, each painted at the
    /// window's scale and laid at its natural size over its density, at
    /// one drawn with no copy; an SVG with no viewBox scaled whole. A
    /// `source` of SVG's type is passed over, as AVIF's is: its `img`'s
    /// raster, or SVG, shown, the source never asked. Each asked with SVG
    /// in its Accept, after the rasters.
    #[test]
    fn svg_pictures_are_painted_at_the_windows_scale_and_laid() {
        let svg = |w: u32, h: u32, fill: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}'>\
                 <rect width='{w}' height='{h}' fill='{fill}'/></svg>"
            )
        };
        let data = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20\
                    width='5'%20height='3'%3E%3Crect%20width='5'%20height='3'%20\
                    fill='lime'/%3E%3C/svg%3E";
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/s",
                    "text/html",
                    &format!(
                        "<body style=margin:0><img src=/a.svg alt=qqq> \
                         <picture><source srcset=/p.svg type=image/svg+xml>\
                         <img src=/p.png alt=www></picture> <img src=\"{data}\" alt=eee> \
                         <img srcset='/a.svg 2x' alt=rrr> <img srcset=\"{data} 2x\" alt=ddd> \
                         <picture><source srcset=/only.svg type=image/svg+xml>\
                         <img src=/b.svg alt=ttt></picture>"
                    ),
                )
                .reply(
                    "https://example.org/a.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    svg(10, 6, "red").as_bytes(),
                )
                .reply(
                    "https://example.org/b.svg",
                    200,
                    &[("content-type", "image/svg+xml; charset=utf-8")],
                    svg(4, 4, "blue").as_bytes(),
                )
                .reply(
                    "https://example.org/p.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    svg(7, 7, "blue").as_bytes(),
                )
                .reply(
                    "https://example.org/only.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    svg(7, 7, "blue").as_bytes(),
                )
                .picture("https://example.org/p.png", &png(4, 4, [9, 9, 9])),
        );
        let mut app = app_at(table.clone(), 2);
        typed(&mut app, "example.org/s");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(
            fits(&app),
            vec![
                (nodes[0], 20, 12),
                (nodes[1], 8, 8),
                (nodes[2], 10, 6),
                (nodes[3], 10, 6),
                (nodes[4], 5, 3),
                (nodes[5], 8, 8)
            ]
        );
        for at in [0, 2, 5] {
            assert_eq!(laid(&app).factor(nodes[at]), Some(1), "{at}");
        }
        assert_eq!(laid(&app).factor(nodes[1]), Some(2));
        let pixels = window_pixels(&mut app);
        for (node, bgra) in [
            (nodes[0], [0, 0, 255, 255]),
            (nodes[1], [9, 9, 9, 255]),
            (nodes[2], [0, 255, 0, 255]),
            (nodes[3], [0, 0, 255, 255]),
            (nodes[4], [0, 255, 0, 255]),
            (nodes[5], [255, 0, 0, 255]),
        ] {
            assert_eq!(pixel(&app, &pixels, picture_point(&app, node)), bgra);
        }
        assert_eq!(notes(&mut app), "");
        let asked = asks(&table, ".svg");
        let mut urls: Vec<_> = asked.iter().map(|(url, _)| url.as_str()).collect();
        urls.sort_unstable();
        assert_eq!(
            urls,
            [
                "https://example.org/a.svg",
                "https://example.org/a.svg",
                "https://example.org/b.svg"
            ]
        );
        for (_, ask) in &asked {
            assert_eq!(
                ask.accept,
                "image/png,image/jpeg,image/gif,image/webp,image/svg+xml,*/*;q=0.1"
            );
        }
        assert!(table.urls().iter().any(|url| url.ends_with("/p.png")));
        slots_free(&app);
    }

    /// An SVG with a viewBox and no width or height has a natural ratio
    /// and no natural size: it is laid filling the width it has at that
    /// ratio, not in the default object size's 300 by 75; one sized by a
    /// side keeps its size.
    #[test]
    fn a_ratio_only_svg_fills_its_width_at_its_ratio() {
        let svg = |root: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' {root}>\
                 <rect width='100%' height='100%' fill='red'/></svg>"
            )
        };
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/r",
                    "text/html",
                    "<body style=margin:0><div style=width:400px><img src=/r.svg alt=r>\
                     <br><img src=/w.svg alt=w></div>",
                )
                .reply(
                    "https://example.org/r.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    svg("viewBox='0 0 4 1'").as_bytes(),
                )
                .reply(
                    "https://example.org/w.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    svg("width='40' viewBox='0 0 4 1'").as_bytes(),
                ),
        );
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/r");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 800, 200), (nodes[1], 80, 20)]);
        // Painted again at its full-width box; the one at its size not.
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((800, 200)));
        assert_eq!(shown(&app).shown_pixels(1), Some((80, 20)));
        assert_eq!(laid(&app).factor(nodes[0]), Some(1));
        assert_eq!(shown(&app).repaints(), 1);
        slots_free(&app);
    }

    fn shown(app: &App) -> &Pictures {
        app.current.pictures.as_ref().unwrap()
    }

    /// A 10 by 5 SVG, its left half red and its right half blue, served
    /// at `/h.svg` beside `html`.
    fn halves(html: &str) -> Arc<Table> {
        Arc::new(
            Table::default()
                .page("https://example.org/h", "text/html", html)
                .reply(
                    "https://example.org/h.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    HALVES.as_bytes(),
                ),
        )
    }

    const HALVES: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='5'>\
                          <rect width='5' height='5' fill='red'/>\
                          <rect x='5' width='5' height='5' fill='blue'/></svg>";

    /// An SVG `img` of no natural width is a clear pixel at any box,
    /// laid with no copy and never painted again: at 1 CSS px or 40, none
    /// of the page's repaint work or bytes is spent on it.
    #[test]
    fn an_empty_svg_image_is_not_painted_again() {
        for style in ["width:1px;height:1px", "width:40px;height:20px"] {
            let table = Arc::new(
                Table::default()
                    .page(
                        "https://example.org/e",
                        "text/html",
                        &format!("<body style=margin:0><img src=/e.svg alt=e style='{style}'>"),
                    )
                    .reply(
                        "https://example.org/e.svg",
                        200,
                        &[("content-type", "image/svg+xml")],
                        b"<svg xmlns='http://www.w3.org/2000/svg' width='0' height='10'>\
                          <rect width='10' height='10' fill='red'/></svg>",
                    ),
            );
            let mut app = app_at(table, 1);
            typed(&mut app, "example.org/e");
            pictured_ticking(&mut app);
            assert_eq!(shown(&app).repaints(), 0, "{style}");
            assert_eq!(
                shown(&app).paint_left().1,
                pictures::PAGE_REPAINT_WORK,
                "{style}"
            );
            let node = laid(&app).tree().pictures()[0];
            assert_eq!(
                laid(&app).blank(node),
                Some(td_page::inline::Blank::Empty),
                "{style}"
            );
            assert_eq!(notes(&mut app), "", "{style}");
            slots_free(&app);
        }
    }

    /// The picture drawn for the first fit of the layout shown, and the
    /// multiple of its size it is drawn at.
    fn drawn(app: &App) -> (&td_ui::picture::Fitted, usize) {
        laid(app).fitted_by(0).unwrap()
    }

    /// The pixel at `x`, `y` of `fitted`.
    fn at(fitted: &td_ui::picture::Fitted, x: usize, y: usize) -> [u8; 4] {
        let from = (y * fitted.width + x) * 4;
        fitted.bgra[from..from + 4].try_into().unwrap()
    }

    /// At scale 2, an SVG of a width and height laid larger by CSS is
    /// painted again at its box once the layout settles: its 40 by 20 CSS
    /// px box drawn with no copy from 80 by 40 pixels, its red and blue
    /// meeting sharp at the 42nd, where the 20 by 10 it was first painted
    /// in has a pixel of both, which a stretch would draw four wide.
    #[test]
    fn an_svg_laid_larger_is_painted_again_sharp_at_its_box() {
        let table = served(
            "<body style=margin:0><img src=/s.svg alt=s style=width:40px;height:20px>",
            "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='5'>\
             <rect width='5.25' height='5' fill='red'/>\
             <rect x='5.25' width='4.75' height='5' fill='blue'/></svg>",
        );
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 80, 40)]);
        assert_eq!(shown(&app).shown_pixels(0), Some((80, 40)));
        assert_eq!(laid(&app).factor(nodes[0]), Some(1));
        assert_eq!(laid(&app).copies(), 0);
        let (fitted, factor) = drawn(&app);
        assert_eq!(factor, 1);
        for x in [0, 40, 41] {
            assert_eq!(at(fitted, x, 20), [0, 0, 255, 255], "{x}");
        }
        for x in [42, 43, 79] {
            assert_eq!(at(fitted, x, 20), [255, 0, 0, 255], "{x}");
        }
        assert_eq!(shown(&app).repaints(), 1);
        slots_free(&app);
    }

    /// Until it is painted again, the picture is fitted to its box from
    /// the pixels it has, not left a placeholder: the layout settles
    /// `REPAINT_SETTLE` first.
    #[test]
    fn a_stretched_copy_shows_until_the_painting_again_comes() {
        let table =
            halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
        let mut app = app_at(table, 2);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/h");
        until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        // The layout just shown keeps the window polling for it.
        assert!(shown(&app).busy());
        // Polled again and again, the clock held: it waits.
        for _ in 0..20 {
            app.poll(0);
        }
        let nodes = picture_nodes(&app);
        assert_eq!(shown(&app).shown_pixels(0), Some((20, 10)));
        assert_eq!(shown(&app).repaints(), 0);
        assert!(shown(&app).busy());
        // To be painted into its 40 by 20 CSS px box at the window's
        // scale, its halvings no lower than 12 of its 40 rows.
        let tree = &app.current.doc.page().unwrap().tree;
        let job = shown(&app).next_repaint(laid(&app), tree);
        assert_eq!(job, Some(((40.0, 20.0), 2.0, 12.0 / 40.0)));
        // Drawn four times its size, not as a placeholder.
        assert_eq!(laid(&app).factor(nodes[0]), Some(4));
        assert!(!laid(&app).refused(laid(&app).tree().pictures()[0]));
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((80, 40)));
        assert_eq!(laid(&app).factor(nodes[0]), Some(1));
        slots_free(&app);
    }

    /// A box at most a pixel a side from the pixels painted, as rounding
    /// leaves it, is not painted again; two pixels is.
    #[test]
    fn a_box_a_pixel_off_is_not_painted_again() {
        for (style, pixels, repaints) in [
            ("width:10.5px;height:5px", (20, 10), 0),
            ("width:10px;height:5.5px", (20, 10), 0),
            ("width:11px;height:5px", (22, 10), 1),
            ("width:10px;height:6px", (20, 12), 1),
        ] {
            let table = halves(&format!(
                "<body style=margin:0><img src=/h.svg alt=h style={style}>"
            ));
            let mut app = app_at(table, 2);
            typed(&mut app, "example.org/h");
            pictured_ticking(&mut app);
            assert_eq!(shown(&app).shown_pixels(0), Some(pixels), "{style}");
            assert_eq!(shown(&app).repaints(), repaints, "{style}");
            slots_free(&app);
        }
    }

    /// A `data:` SVG keeps no body: it is painted again from its page's
    /// tree.
    #[test]
    fn a_data_svg_is_painted_again_from_its_tree() {
        let data = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20\
                    width='10'%20height='5'%3E%3Crect%20width='5'%20height='5'%20\
                    fill='red'/%3E%3Crect%20x='5'%20width='5'%20height='5'%20\
                    fill='blue'/%3E%3C/svg%3E";
        let table = Arc::new(Table::default().page(
            "https://example.org/d",
            "text/html",
            &format!(
                "<body style=margin:0><img src=\"{data}\" alt=d style=width:40px;height:20px>"
            ),
        ));
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/d");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((80, 40)));
        let (fitted, factor) = drawn(&app);
        assert_eq!(factor, 1);
        assert_eq!(at(fitted, 39, 20), [0, 0, 255, 255]);
        assert_eq!(at(fitted, 40, 20), [255, 0, 0, 255]);
        slots_free(&app);
    }

    /// The window's pixel at the top left of the box the node of index
    /// `node` is laid in, on a line.
    fn box_corner(app: &App, node: usize) -> (i64, i64) {
        let frame = app.current.view.frame(&app.pane());
        let r = laid(app)
            .lines()
            .iter()
            .flat_map(|line| line.replaced.iter())
            .find(|r| r.node.index() == node)
            .unwrap();
        let scale = frame.density();
        (
            frame.x + (r.x * scale) as i64,
            frame.y + (r.y * scale) as i64,
        )
    }

    /// An inline `<svg>` is painted on the render thread from the page's
    /// tree in its box's `color`, which its `currentColor` is, laid at its
    /// size: no fetch is made for it nor for what it names in another
    /// document, an `<image>`, a `<use>` or a paint's `url()`.
    #[test]
    fn an_inline_drawing_is_painted_in_its_boxs_color_fetching_nothing() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<body style=margin:0><p style='margin:0;color:#0000ff'>\
             <svg width=24 height=12 viewBox='0 0 24 12'>\
             <rect width=24 height=12 fill=currentColor />\
             <image href=https://example.org/i.png width=24 height=12 />\
             <use href=https://example.org/u.svg#a />\
             <rect width=24 height=12 fill='url(https://example.org/g.svg#g)' /></svg>",
        ));
        let mut app = app_at(table.clone(), 1);
        typed(&mut app, "example.org/s");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 24, 12)]);
        let pixels = window_pixels(&mut app);
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[0])),
            [255, 0, 0, 255]
        );
        assert_eq!(table.urls(), ["https://example.org/s"]);
        assert_eq!(notes(&mut app), "");
        slots_free(&app);
    }

    /// A drawing after more slow images than there are slots is painted
    /// while they are out: neither the slots nor the image waiting on one
    /// holds it back. The first wave's fetches start on threads of their
    /// own, in no order, so it is compared as a set; past it each image
    /// is asked as a slot frees, in tree order, every one with one slot.
    #[test]
    fn a_drawing_is_painted_while_images_wait_on_slots() {
        // One more than the slots, named in tree order as they sort.
        let names: Vec<String> = (0..=pictures::PICTURE_SLOTS)
            .map(|n| format!("https://example.org/{n}.png"))
            .collect();
        let slow: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut markup = String::from("<body style=margin:0>");
        for url in &slow {
            markup.push_str(&format!("<img src={url}>"));
        }
        markup.push_str("<svg width=4 height=4><rect width=4 height=4 /></svg>");
        let images = |gate: &Gate| {
            started(gate)
                .into_iter()
                .filter(|url| url.ends_with(".png"))
                .collect::<Vec<_>>()
        };
        for slots in [1, pictures::PICTURE_SLOTS] {
            let mut table = Table::default().page("https://example.org/s", "text/html", &markup);
            for &url in &slow {
                table = table.picture(url, &png(2, 2, [255, 0, 0]));
            }
            let (gate, release) = gate(table, &slow);
            let mut app = app_over(gate.clone());
            app.picture_slots = slots;
            typed(&mut app, "example.org/s");
            until(&mut app, "the drawing was not painted", |app| {
                shown(app).shown_pixels(slow.len()).is_some()
            });
            until(&mut app, "the first wave was not asked", |_| {
                images(&gate).len() == slots
            });
            let mut first = images(&gate);
            first.sort_unstable();
            assert_eq!(first, slow[..slots], "{slots} slots");
            for _ in &slow {
                release.send(()).unwrap();
            }
            pictured(&mut app);
            let all = images(&gate);
            assert_eq!(all.len(), slow.len());
            assert_eq!(all[slots..], slow[slots..], "{slots} slots");
            slots_free(&app);
        }
    }

    /// A drawing the page's rule shows, over its root's own `display:
    /// none`, is laid and drawn: td-svg does not hide the root again.
    #[test]
    fn a_drawing_the_page_shows_is_drawn_over_its_roots_display() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>svg { display: inline !important }</style>\
             <body style=margin:0><p style='margin:0;color:#0000ff'>\
             <svg width=4 height=4 style=display:none><rect width=4 height=4 \
             fill=currentColor /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(shown(&app).shown_pixels(0), Some((4, 4)));
        let pixels = window_pixels(&mut app);
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[0])),
            [255, 0, 0, 255]
        );
    }

    /// A drawing's `currentColor` is its box's color as the page's rules
    /// give it, though its root's `color` attribute says otherwise.
    #[test]
    fn a_drawings_color_is_the_pages_over_its_roots_attribute() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>svg{color:#0000ff}</style><body style=margin:0>\
             <svg width=4 height=4 color=red><rect width=4 height=4 fill=currentColor />\
             </svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[0])),
            [255, 0, 0, 255]
        );
    }

    /// The HTML a drawing holds in its `foreignObject`, `title` or `desc`
    /// is never fetched: an `img` and a sheet there are not asked, the
    /// `img` beside the drawing is, at the page's own base.
    #[test]
    fn a_drawings_html_fetches_nothing() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/s",
                    "text/html",
                    "<body style=margin:0><svg width=4 height=4><foreignObject>\
                     <img src=https://example.org/f.png><link rel=stylesheet href=f.css>\
                     <base href=https://evil.example/></foreignObject>\
                     <title><img src=t.png></title><desc><link rel=stylesheet href=d.css>\
                     </desc></svg><img src=o.png>",
                )
                .picture("https://example.org/o.png", &png(2, 2, [255, 0, 0])),
        );
        let mut app = app_at(table.clone(), 1);
        typed(&mut app, "example.org/s");
        pictured(&mut app);
        assert_eq!(
            table.urls(),
            ["https://example.org/s", "https://example.org/o.png"]
        );
        slots_free(&app);
    }

    /// An inline drawing with no box, `display: none` as a sprite sheet
    /// is, is refused unpainted, spending none of its page's reading or
    /// paint work, and the status row counts it as shown: it has
    /// nothing to miss.
    #[test]
    fn a_drawing_with_no_box_is_skipped_spending_nothing() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<body style=margin:0><svg style=display:none width=4 height=4>\
             <rect width=4 height=4 /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured(&mut app);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Skipped));
        assert_eq!(notes(&mut app), "");
        assert_eq!(shown(&app).paint_left().0, pictures::PAGE_PAINT_WORK);
        assert_eq!(
            shown(&app).reading_left(),
            (pictures::PAGE_SVG_READ, pictures::PAGE_SVG_WORK)
        );
        slots_free(&app);
    }

    /// An inline drawing laid larger by CSS is painted at its box from
    /// the page's tree, in its box's color, first time: its 40 by 20 CSS
    /// px at scale 2 drawn from 80 by 40 pixels, its halves meeting
    /// sharp, with no painting again.
    #[test]
    fn a_drawing_laid_larger_is_painted_at_its_box_in_its_color() {
        let table = Arc::new(Table::default().page(
            "https://example.org/d",
            "text/html",
            "<body style=margin:0><p style='margin:0;color:#00ff00'>\
             <svg width=10 height=5 viewBox='0 0 10 5' style=width:40px;height:20px>\
             <rect width=5 height=5 fill=currentColor />\
             <rect x=5 width=5 height=5 fill=blue /></svg>",
        ));
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/d");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((80, 40)));
        assert_eq!(shown(&app).repaints(), 0);
        let (fitted, factor) = drawn(&app);
        assert_eq!(factor, 1);
        assert_eq!(at(fitted, 39, 20), [0, 255, 0, 255]);
        assert_eq!(at(fitted, 40, 20), [255, 0, 0, 255]);
        slots_free(&app);
    }

    /// A drawing a media rule hides is skipped, and painted once a resize
    /// shows it, in its box's color, from the page's reading.
    #[test]
    fn a_drawing_hidden_by_a_media_rule_is_painted_once_a_resize_shows_it() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>@media (min-width: 700px) { svg { display: none } }</style>\
             <body style=margin:0><p style='margin:0;color:#0000ff'>\
             <svg width=4 height=4><rect width=4 height=4 fill=currentColor /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Skipped));
        app.input(Input::Resize(surface(500)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((4, 4)));
        assert!(shown(&app).reading_left().0 < pictures::PAGE_SVG_READ);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[0])),
            [255, 0, 0, 255]
        );
        slots_free(&app);
    }

    /// A drawing whose first painting is out as a resize crosses a
    /// breakpoint of its color is laid at its painting's size and then
    /// painted again in the new color, from the page's repaint work.
    #[test]
    fn a_drawing_first_painted_in_an_old_color_is_painted_again() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>@media (min-width: 700px) { svg { display: none } }\
             p { color: #0000ff } @media (max-width: 450px) { p { color: #ff0000 } }\
             </style><body style=margin:0><p style=margin:0>\
             <svg width=4 height=4><rect width=4 height=4 fill=currentColor /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Skipped));
        // Shown at 500 in blue: its painting asked, then 400 lays it red.
        app.input(Input::Resize(surface(500)), &mut Board::default());
        until(&mut app, "the drawing was not asked", |app| {
            refused(app, 0).is_none()
        });
        app.input(Input::Resize(surface(400)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((4, 4)));
        assert_eq!(shown(&app).repaints(), 1);
        assert!(shown(&app).paint_left().1 < pictures::PAGE_REPAINT_WORK);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [0, 0, 255, 255]);
        slots_free(&app);
    }

    /// A drawing with no viewBox laid 20 CSS px at scale 1, then 10 at
    /// scale 2, has a box of 20 device pixels both times, but another
    /// viewport: it is painted again, at the new scale, its 15 user
    /// units of red now past its box's 10 CSS px; and painted first at
    /// the layout's scale, a drawing a media rule showed needs no other.
    #[test]
    fn a_drawing_of_the_same_device_size_at_another_scale_is_painted_again() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>svg { width: 20px; height: 20px }\
             @media (max-width: 500px) { svg { width: 10px; height: 10px } }</style>\
             <body style=margin:0><p style=margin:0><svg>\
             <rect width=15 height=15 fill=#ff0000 /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((20, 20)));
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let (x, y) = box_corner(&app, nodes[0]);
        assert_ne!(pixel(&app, &pixels, (x + 17, y + 17)), [0, 0, 255, 255]);
        let before = shown(&app).repaints();
        let scaled = Surface::new(800, 600, Scale::new(2).unwrap()).unwrap();
        app.input(Input::Resize(scaled), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), before + 1);
        assert_eq!(shown(&app).shown_pixels(0), Some((20, 20)));
        let pixels = window_pixels(&mut app);
        let (x, y) = box_corner(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, (x + 17, y + 17)), [0, 0, 255, 255]);
        slots_free(&app);
    }

    /// A drawing a media rule hides until the window's scale changes is
    /// painted first at the layout's scale, needing no painting again.
    #[test]
    fn a_drawing_shown_at_a_new_scale_is_painted_first_at_it() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>@media (min-width: 600px) { svg { display: none } }</style>\
             <body style=margin:0><p style=margin:0><svg width=4 height=4>\
             <rect width=4 height=4 fill=#ff0000 /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        assert_eq!(refused(&app, 0), Some(pictures::Why::Skipped));
        let scaled = Surface::new(800, 600, Scale::new(2).unwrap()).unwrap();
        app.input(Input::Resize(scaled), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((8, 8)));
        assert_eq!(shown(&app).repaints(), 0);
        slots_free(&app);
    }

    /// A drawing is first painted at the box its layout gives it: its
    /// own media queries are of that box, so a rule for 20 px or less
    /// does not apply to it laid at 150, and no painting again is needed.
    #[test]
    fn a_drawing_is_first_painted_at_its_laid_box() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<body style=margin:0><svg viewBox='0 0 10 10' style=width:150px;height:150px>\
             <style media='(max-width: 20px)'>rect { fill: #ff0000 }</style>\
             <rect width=10 height=10 fill=#0000ff /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((150, 150)));
        assert_eq!(shown(&app).repaints(), 0);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [255, 0, 0, 255]);
        slots_free(&app);
    }

    /// A drawing given only a CSS width is laid with no height until its
    /// ratio comes: painted first at the box that ratio gives, 150 by
    /// 150, which the layout then lays it in, so it is not painted again
    /// and none of the page's repaint work is spent. Its media are of
    /// that box: a rule for 20 px or less does not apply.
    #[test]
    fn a_drawing_given_its_height_by_its_ratio_is_painted_for_that_box() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<body style=margin:0><svg viewBox='0 0 10 10' style=width:150px>\
             <style media='(max-width: 20px)'>rect { fill: #ff0000 }</style>\
             <rect width=10 height=10 fill=#0000ff /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((150, 150)));
        assert_eq!(shown(&app).repaints(), 0);
        assert_eq!(shown(&app).paint_left().1, pictures::PAGE_REPAINT_WORK);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [255, 0, 0, 255]);
        slots_free(&app);
    }

    /// Width-only icons, a viewBox's ratio giving their height, are
    /// whole with no repaint work at all: each painted first at the box
    /// its ratio gives, as its layout derives it, to the bit, at widths
    /// and ratios no binary fraction holds. Given the work, none is
    /// spent; given none, they are whole all the same.
    #[test]
    fn width_only_drawings_paint_with_no_repaint_work() {
        let icon = |width: &str, view: &str| {
            format!(
                "<svg viewBox='{view}' style='width:{width}'>\
                 <rect width=100% height=100% fill=#0000ff /></svg>"
            )
        };
        let table = Arc::new(Table::default().page(
            "https://example.org/w",
            "text/html",
            &format!(
                "<body style=margin:0;font-size:13.3333px><p style=margin:0>{}{}{}",
                icon("1em", "0 0 24 24"),
                icon("10.5px", "0 0 7 3"),
                icon("2.7em", "0 0 3 7"),
            ),
        ));
        for work in [pictures::PAGE_REPAINT_WORK, 0] {
            let mut app = app_at(table.clone(), 1);
            typed(&mut app, "example.org/w");
            app.current.pictures.as_mut().unwrap().give_repaint(work);
            pictured_ticking(&mut app);
            assert_eq!(shown(&app).repaints(), 0);
            assert_eq!(shown(&app).paint_left().1, work);
            let nodes = picture_nodes(&app);
            let pixels = window_pixels(&mut app);
            for node in nodes {
                let point = picture_point(&app, node);
                assert_eq!(pixel(&app, &pixels, point), [255, 0, 0, 255], "{node}");
            }
            slots_free(&app);
        }
    }

    /// A drawing laid at 20.25 CSS px and painted again for its color
    /// reads 20.25, as it was first painted at, not the 20 its device
    /// pixels round to: a rule for 20 px or less does not come to apply.
    #[test]
    fn a_drawing_recolored_reads_its_exact_css_size() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>p { color: #0000ff } @media (max-width: 600px) { p { color: #ff0000 } }\
             </style><body style=margin:0><p style=margin:0>\
             <svg style='width:20.25px;height:20.25px'>\
             <style media='(max-width: 20px)'>rect { fill: #00ff00 }</style>\
             <rect width=100% height=100% fill=currentColor /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [255, 0, 0, 255]);
        app.input(Input::Resize(surface(500)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 1);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [0, 0, 255, 255]);
        slots_free(&app);
    }

    /// A drawing laid in a box with no area is painted as such: a clear
    /// pixel and its intrinsic size, none of the page's paint work spent
    /// on it at its natural size, so three such, 2000 px on a side, leave
    /// the drawing after them its work.
    #[test]
    fn a_drawing_laid_with_no_area_spends_no_paint_work() {
        let zero = format!(
            "<svg width=2000 height=2000 style='width:0;height:0'>{}</svg>",
            "<rect width=2000 height=2000 fill=#ff0000 />".repeat(40)
        );
        let sibling = "<svg width=4 height=4><rect width=4 height=4 fill=#0000ff /></svg>";
        let painted = |body: &str| {
            let table = Arc::new(Table::default().page(
                "https://example.org/z",
                "text/html",
                &format!("<body style=margin:0>{body}"),
            ));
            let mut app = app_at(table, 1);
            typed(&mut app, "example.org/z");
            pictured_ticking(&mut app);
            app
        };
        let alone = painted(sibling);
        let mut app = painted(&format!("{zero}{zero}{zero}{sibling}"));
        for at in 0..3 {
            assert_eq!(shown(&app).shown_pixels(at), Some((1, 1)));
        }
        assert_eq!(shown(&app).paint_left().0, shown(&alone).paint_left().0);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[3]);
        assert_eq!(pixel(&app, &pixels, point), [255, 0, 0, 255]);
        slots_free(&app);
        slots_free(&alone);
    }

    /// A drawing whose first painting, at the box its ratio gives, was
    /// refused for the page's work is measured only; refused its painting
    /// again too, its box stays blank, and the status row says it is not
    /// shown, as it does of a copy refused.
    #[test]
    fn a_drawing_measured_only_and_not_painted_again_is_not_shown() {
        let table = Arc::new(Table::default().page(
            "https://example.org/m",
            "text/html",
            "<body style=margin:0><svg viewBox='0 0 2 1' style=width:40px>\
             <rect width=2 height=1 fill=#0000ff /></svg>",
        ));
        let mut app = app_at(table, 1);
        // None of the paint work from the start: the poll that makes its
        // pictures may post its drawing too.
        app.paint_work = Some(0);
        typed(&mut app, "example.org/m");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        // No repaint is posted until its painting comes and is laid.
        app.current.pictures.as_mut().unwrap().give_repaint(0);
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        let node = laid(&app).tree().pictures()[0];
        assert!(laid(&app).measured(node));
        assert_eq!(shown(&app).repaints(), 0);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_ne!(pixel(&app, &pixels, point), [255, 0, 0, 255]);
        assert_eq!(notes(&mut app), "the page's picture is not shown");
        slots_free(&app);
    }

    /// A drawing laid at 20.25 CSS px from 0, 20 device pixels, is first
    /// painted 21 across, its CSS size rounded up; with no work for a
    /// copy, it is painted again in its box's 20, which its layout draws
    /// with no copy, not in the 21 its CSS size rounds to, which would
    /// want a copy refused again and leave it blank.
    #[test]
    fn a_drawing_painted_again_at_a_fractional_size_takes_its_boxs_pixels() {
        let table = Arc::new(Table::default().page(
            "https://example.org/f",
            "text/html",
            "<body style=margin:0><svg style='width:20.25px;height:20.25px'>\
             <rect width=100% height=100% fill=#0000ff /></svg>",
        ));
        let mut app = app_at(table, 1);
        app.fit_work = 0;
        typed(&mut app, "example.org/f");
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(
            laid(&app).fit_box(laid(&app).tree().pictures()[0]),
            Some((20, 20))
        );
        assert_eq!(shown(&app).shown_pixels(0), Some((20, 20)));
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [255, 0, 0, 255]);
        slots_free(&app);
    }

    /// A drawing laid larger than its root's own `width` and `height`,
    /// with no viewBox, is painted for its box: a `100%` rect fills it.
    #[test]
    fn a_drawings_viewport_is_its_laid_box() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<body style=margin:0><svg width=10 height=10 style=width:20px;height:20px>\
             <rect width=100% height=100% fill=#0000ff /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let (x, y) = box_corner(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, (x + 15, y + 15)), [255, 0, 0, 255]);
        slots_free(&app);
    }

    /// A drawing a resize hides while its painting again at a larger box
    /// is out keeps the pixels it shows: the painting, for a box and a
    /// look the layout no longer gives it, is let go, not laid hidden.
    #[test]
    fn a_drawing_hidden_while_painted_again_keeps_its_pixels() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>@media (max-width: 700px) { svg { width: 40px; height: 40px } }\
             @media (max-width: 600px) { svg { display: none } }</style>\
             <body style=margin:0><svg width=10 height=10 viewBox='0 0 10 10'>\
             <rect width=10 height=10 fill=#ff0000 /></svg>",
        ));
        let mut app = app_at(table, 1);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((10, 10)));
        // Laid at 40 by 650, painted again: hidden at 500 while it is out.
        app.input(Input::Resize(surface(650)), &mut Board::default());
        relaid(&mut app);
        let deadline = std::time::Instant::now() + WAIT;
        while !shown(&app).repainting() {
            assert!(std::time::Instant::now() < deadline, "not painted again");
            tick(&mut app, LOADING_WAIT_MS);
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(shown(&app).shown_pixels(0), Some((10, 10)));
        app.input(Input::Resize(surface(500)), &mut Board::default());
        relaid(&mut app);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 1);
        assert_eq!(shown(&app).shown_pixels(0), Some((10, 10)));
        slots_free(&app);
    }

    /// A drawing a media rule hides, skipped when Escape stops the
    /// pictures, is stopped once a resize shows it: never asked of the
    /// closed inbox, so the window is not left polling for it.
    #[test]
    fn a_drawing_a_resize_shows_after_escape_is_stopped() {
        let h = "https://example.org/h.png";
        let table = Table::default()
            .page(
                "https://example.org/e",
                "text/html",
                "<style>@media (min-width: 700px) { svg { display: none } }</style>\
                 <img src=/h.png alt=h><svg width=4 height=4><rect width=4 height=4 /></svg>",
            )
            .picture(h, &png(6, 6, [3, 3, 3]));
        let (gate, release) = gate(table, &[h]);
        let mut app = app_over(gate.clone());
        typed(&mut app, "example.org/e");
        asked(&mut app, &gate, h);
        until(&mut app, "the drawing was not skipped", |app| {
            refused(app, 1) == Some(pictures::Why::Skipped)
        });
        key(&mut app, "Escape");
        resize(&mut app, 500);
        until(&mut app, "the pictures stayed busy", |app| {
            !shown(app).busy()
        });
        assert_eq!(refused(&app, 1), Some(pictures::Why::Stopped));
        assert_eq!(shown(&app).batches(), 0);
        release.send(()).unwrap();
        slots_free(&app);
    }

    /// A drawing of a fixed size whose color a breakpoint changes is
    /// painted again in its new color, from the page's repaint work.
    #[test]
    fn a_drawing_recolored_across_a_breakpoint_is_painted_again() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>p { color: #0000ff } @media (max-width: 600px) { p { color: #ff0000 } }\
             </style><body style=margin:0><p style=margin:0>\
             <svg width=4 height=4><rect width=4 height=4 fill=currentColor /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [255, 0, 0, 255]);
        app.input(Input::Resize(surface(500)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 1);
        assert!(shown(&app).paint_left().1 < pictures::PAGE_REPAINT_WORK);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [0, 0, 255, 255]);
        slots_free(&app);
    }

    /// A drawing recolored across a breakpoint once the page's repaint
    /// work is spent keeps its old color, as any picture refused its
    /// painting again keeps its pixels: asked once, refused for its work,
    /// and not asked again until the work is given again; nothing loops.
    #[test]
    fn a_drawing_recolored_past_the_repaint_work_keeps_its_color() {
        let table = Arc::new(Table::default().page(
            "https://example.org/s",
            "text/html",
            "<style>p { color: #0000ff } @media (max-width: 600px) { p { color: #ff0000 } }\
             </style><body style=margin:0><p style=margin:0>\
             <svg width=4 height=4><rect width=4 height=4 fill=currentColor /></svg>",
        ));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        app.current.pictures.as_mut().unwrap().give_repaint(0);
        app.input(Input::Resize(surface(500)), &mut Board::default());
        pictured_ticking(&mut app);
        for _ in 0..20 {
            tick(&mut app, pictures::REPAINT_SETTLE);
            app.poll(0);
        }
        assert!(!shown(&app).busy());
        assert_eq!(shown(&app).repaints(), 0);
        let nodes = picture_nodes(&app);
        let pixels = window_pixels(&mut app);
        let point = picture_point(&app, nodes[0]);
        assert_eq!(pixel(&app, &pixels, point), [255, 0, 0, 255]);
        slots_free(&app);
    }

    /// An inline drawing refused, here written past what td-svg reads, is
    /// blank and unframed, its box kept, as a browser draws a broken one;
    /// a raster beside it is shown, and none of the page's reading is
    /// spent on it.
    #[test]
    fn a_refused_drawing_is_blank_and_unframed_beside_a_raster() {
        let text = "x".repeat(td_picture::MAX_SVG_BODY);
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/s",
                    "text/html",
                    &format!(
                        "<body style=margin:0><p style=margin:0><img src=/r.png alt=r>\
                         <svg width=24 height=12><text>{text}</text></svg>"
                    ),
                )
                .picture("https://example.org/r.png", &png(4, 4, [9, 9, 9])),
        );
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(refused(&app, 1), Some(pictures::Why::Failed));
        assert_eq!(fits(&app), vec![(nodes[0], 4, 4)]);
        let pixels = window_pixels(&mut app);
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[0])),
            [9, 9, 9, 255]
        );
        // Its box, 24 by 12, drawn as the paper around it.
        let paper = pixel(&app, &pixels, (700, 500));
        let (x, y) = box_corner(&app, nodes[1]);
        for (dx, dy) in [(0, 0), (23, 11), (12, 6)] {
            assert_eq!(pixel(&app, &pixels, (x + dx, y + dy)), paper, "{dx},{dy}");
        }
        assert_eq!(
            shown(&app).reading_left(),
            (pictures::PAGE_SVG_READ, pictures::PAGE_SVG_WORK)
        );
        slots_free(&app);
    }

    /// Many resizes, each laid before the layout settles, paint a picture
    /// filling its width again once, at the width they end at.
    #[test]
    fn a_resize_in_steps_paints_again_once() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/w",
                    "text/html",
                    "<body style=margin:0><img src=/w.svg alt=w>",
                )
                .reply(
                    "https://example.org/w.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 4 1'>\
                      <rect width='4' height='1' fill='red'/></svg>",
                ),
        );
        let mut app = app_at(table, 1);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/w");
        pictured_ticking(&mut app);
        let (_, width, height) = fits(&app)[0];
        assert_eq!(shown(&app).shown_pixels(0), Some((width, height)));
        let before = shown(&app).repaints();
        for width in [700, 640, 610, 600, 520, 500] {
            let surface = Surface::new(width, 600, Scale::new(1).unwrap()).unwrap();
            app.input(Input::Resize(surface), &mut Board::default());
            relaid(&mut app);
            for _ in 0..5 {
                app.poll(0);
            }
        }
        assert_eq!(shown(&app).repaints(), before);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), before + 1);
        let (_, width, height) = fits(&app)[0];
        assert!(width < 500);
        assert_eq!(shown(&app).shown_pixels(0), Some((width, height)));
        slots_free(&app);
    }

    /// A layout settled with a picture to paint again, a resize begun
    /// before it is posted holds it: it is painted once, at the box the
    /// resize lays, not at the box it is leaving.
    #[test]
    fn a_relayout_running_holds_the_painting_again() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/w",
                    "text/html",
                    "<body style=margin:0><img src=/w.svg alt=w>",
                )
                .reply(
                    "https://example.org/w.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 4 1'>\
                      <rect width='4' height='1' fill='red'/></svg>",
                ),
        );
        let mut app = app_at(table, 1);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/w");
        until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        assert_eq!(shown(&app).repaints(), 0);
        app.clock.fixed = Some(1_000 + 2 * pictures::REPAINT_SETTLE);
        let surface = Surface::new(500, 600, Scale::new(1).unwrap()).unwrap();
        app.input(Input::Resize(surface), &mut Board::default());
        assert!(app.current.relayout.is_some());
        app.poll(0);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 1);
        let (_, width, height) = fits(&app)[0];
        assert!(width < 500);
        assert_eq!(shown(&app).shown_pixels(0), Some((width, height)));
        slots_free(&app);
    }

    /// An SVG served at `/s.svg` beside `html` at `/s`.
    fn served(html: &str, svg: &str) -> Arc<Table> {
        Arc::new(
            Table::default()
                .page("https://example.org/s", "text/html", html)
                .reply(
                    "https://example.org/s.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    svg.as_bytes(),
                ),
        )
    }

    /// Polls with the clock held until `done`, or panics naming `what`.
    fn held_until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let deadline = std::time::Instant::now() + WAIT;
        while !done(app) {
            assert!(std::time::Instant::now() < deadline, "{what}");
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// The clock moved on `ms`.
    fn tick(app: &mut App, ms: u64) {
        app.clock.fixed = Some(app.clock.fixed.unwrap_or(0) + ms);
    }

    /// A 600 by 400 SVG laid 1600 by 900 CSS px at scale 2 is first
    /// painted again at half its box: its old pixels, 1200 by 800, and
    /// their 3200 by 1800 copy leave the pictures term no room for its
    /// box's pixels and the painter's scratch. Short of room, its box is
    /// asked once more as soon as the relayout laying it lets the copy
    /// go, with no further wait, and comes whole.
    #[test]
    fn an_svg_painted_lower_for_its_room_is_asked_again_once() {
        let table = served(
            "<body style=margin:0><img src=/s.svg alt=s style=width:1600px;height:900px>",
            "<svg xmlns='http://www.w3.org/2000/svg' width='600' height='400'>\
             <rect width='600' height='400' fill='red'/></svg>",
        );
        let mut app = app_at(table, 2);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/s");
        held_until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        assert_eq!(shown(&app).shown_pixels(0), Some((1200, 800)));
        assert!(laid(&app).fit_copy(picture_nodes(&app)[0]).is_some());
        tick(&mut app, pictures::REPAINT_SETTLE);
        held_until(&mut app, "the first did not come", |app| {
            shown(app).shown_pixels(0) == Some((1600, 900)) && app.current.relayout.is_none()
        });
        assert_eq!(shown(&app).repaints(), 1);
        // Drawn at 2 with no copy; asked again with the clock held.
        assert_eq!(laid(&app).factor(picture_nodes(&app)[0]), Some(2));
        held_until(&mut app, "it was not asked again", |app| {
            shown(app).repaints() == 2 && !shown(app).repainting()
        });
        tick(&mut app, pictures::PICTURE_SETTLE);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((3200, 1800)));
        assert_eq!(laid(&app).factor(picture_nodes(&app)[0]), Some(1));
        assert_eq!(shown(&app).repaints(), 2);
        slots_free(&app);
    }

    /// Two SVGs, `/h.svg` red and `/wide.svg` blue, each 10 by 5, the
    /// second a `source` for a window 600 px wide or more.
    fn sourced(style: &str) -> Table {
        let svg = |fill: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='5'>\
                 <rect width='10' height='5' fill='{fill}'/></svg>"
            )
        };
        Table::default()
            .page(
                "https://example.org/p",
                "text/html",
                &format!(
                    "<body style=margin:0><picture>\
                     <source media='(min-width: 600px)' srcset='/wide.svg'>\
                     <img src=/h.svg alt=h style={style}></picture>"
                ),
            )
            .reply(
                "https://example.org/h.svg",
                200,
                &[("content-type", "image/svg+xml")],
                svg("red").as_bytes(),
            )
            .reply(
                "https://example.org/wide.svg",
                200,
                &[("content-type", "image/svg+xml")],
                svg("blue").as_bytes(),
            )
    }

    /// A picture painted again for its box and then replaced by another
    /// candidate in the same box: the replacement is painted again too,
    /// its entry's painting again starting anew.
    #[test]
    fn a_replacement_in_the_same_box_is_painted_again() {
        let table = Arc::new(sourced("width:40px;height:20px"));
        let mut app = app_of(table, 500);
        typed(&mut app, "example.org/p");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((40, 20)));
        assert_eq!(shown(&app).repaints(), 1);
        app.input(Input::Resize(surface(700)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/wide.svg")
        );
        assert_eq!(shown(&app).shown_pixels(0), Some((40, 20)));
        assert_eq!(shown(&app).repaints(), 2);
        slots_free(&app);
    }

    /// A picture whose body the page's reading again cannot hold is not
    /// posted to be painted again, its body read in vain.
    #[test]
    fn a_painting_again_past_its_reading_is_not_posted() {
        let table =
            halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/h");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        app.current.pictures.as_mut().unwrap().give_reread(0);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((10, 5)));
        assert_eq!(shown(&app).repaints(), 0);
        slots_free(&app);
    }

    /// An SVG's replacement the page's reading cannot hold is asked for
    /// and refused: the variant shown stays shown, not a placeholder.
    #[test]
    fn an_svg_replacement_past_the_reading_leaves_the_shown_variant() {
        let table = Arc::new(sourced("width:40px;height:20px"));
        let mut app = app_of(table.clone(), 500);
        typed(&mut app, "example.org/p");
        pictured_ticking(&mut app);
        let painted = shown(&app).shown_pixels(0);
        assert!(painted.is_some());
        shown(&app).spend_reading();
        app.input(Input::Resize(surface(700)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(asks(&table, "wide.svg").len(), 1);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/h.svg")
        );
        assert_eq!(shown(&app).shown_pixels(0), painted);
        slots_free(&app);
    }

    /// A replacement is asked for whatever the page's td-svg work reads
    /// while it is asked, as another picture's decode once held all of
    /// it, and is shown once it comes.
    #[test]
    fn an_svg_replacement_asked_while_the_work_is_held_is_shown() {
        let (gate, release) = gate(
            sourced("width:40px;height:20px"),
            &["https://example.org/wide.svg"],
        );
        let mut app = app_of(gate.clone(), 500);
        typed(&mut app, "example.org/p");
        pictured_ticking(&mut app);
        let held = shown(&app).set_svg_work(0);
        app.input(Input::Resize(surface(700)), &mut Board::default());
        relaid(&mut app);
        let asked = |gate: &Gate| {
            gate.started
                .lock()
                .unwrap()
                .iter()
                .any(|url| url.ends_with("wide.svg"))
        };
        let deadline = std::time::Instant::now() + WAIT;
        while !asked(&gate) {
            assert!(std::time::Instant::now() < deadline, "wide.svg not asked");
            tick(&mut app, pictures::REPAINT_SETTLE);
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        shown(&app).set_svg_work(held);
        release.send(()).unwrap();
        pictured_ticking(&mut app);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/wide.svg")
        );
        slots_free(&app);
    }

    /// A painting again whose reading runs out of the page's td-svg work
    /// for painting again is refused for the work: painted once the work
    /// is given again, though its box is the same.
    #[test]
    fn a_painting_again_short_of_its_reading_work_is_asked_again() {
        let table =
            halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/h");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        app.current.pictures.as_mut().unwrap().give_rework(10);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((10, 5)));
        assert_eq!(shown(&app).repaints(), 1);
        let pictures = app.current.pictures.as_mut().unwrap();
        pictures.give_rework(pictures::PAGE_SVG_WORK);
        let surface = Surface::new(800, 500, Scale::new(1).unwrap()).unwrap();
        app.input(Input::Resize(surface), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((40, 20)));
        assert_eq!(shown(&app).repaints(), 2);
        slots_free(&app);
    }

    /// A painting again with none of the page's td-svg work for painting
    /// again is not posted, and is asked again once the work is given
    /// again, though its box is the same.
    #[test]
    fn a_painting_again_with_no_reading_work_waits_for_it() {
        let table =
            halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/h");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        app.current.pictures.as_mut().unwrap().give_rework(0);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((10, 5)));
        assert_eq!(shown(&app).repaints(), 0);
        let pictures = app.current.pictures.as_mut().unwrap();
        pictures.give_rework(pictures::PAGE_SVG_WORK);
        let surface = Surface::new(800, 500, Scale::new(1).unwrap()).unwrap();
        app.input(Input::Resize(surface), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((40, 20)));
        assert_eq!(shown(&app).repaints(), 1);
        slots_free(&app);
    }

    /// While its replacement is out, a picture is not painted again for
    /// a box it is leaving: the replacement is, once it comes.
    #[test]
    fn a_picture_being_replaced_is_not_painted_again() {
        let (gate, release) = gate(sourced("width:50%"), &["https://example.org/wide.svg"]);
        let mut app = app_of(gate, 500);
        typed(&mut app, "example.org/p");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 1);
        let narrow = shown(&app).shown_pixels(0);
        assert_eq!(narrow, Some((fits(&app)[0].1, fits(&app)[0].2)));
        app.input(Input::Resize(surface(700)), &mut Board::default());
        relaid(&mut app);
        for _ in 0..20 {
            tick(&mut app, pictures::REPAINT_SETTLE);
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_ne!(narrow, Some((fits(&app)[0].1, fits(&app)[0].2)));
        assert_eq!(shown(&app).repaints(), 1);
        assert_eq!(shown(&app).shown_pixels(0), narrow);
        release.send(()).unwrap();
        pictured_ticking(&mut app);
        assert_eq!(
            first_shown(&app).as_deref(),
            Some("https://example.org/wide.svg")
        );
        let (_, width, height) = fits(&app)[0];
        assert_eq!(shown(&app).shown_pixels(0), Some((width, height)));
        assert_eq!(shown(&app).repaints(), 2);
        slots_free(&app);
    }

    /// A picture whose box is refused for want of the page's repaint work
    /// is asked again once the work is given again, for a new height or
    /// scale as for a new width, though its box is the same.
    #[test]
    fn a_picture_refused_for_work_is_asked_again_once_it_is_given_again() {
        for (to, scale) in [((800, 500), 1), ((1600, 1200), 2)] {
            let table =
                halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
            let mut app = app_at(table, 1);
            typed(&mut app, "example.org/h");
            until(&mut app, "the page did not come", |app| {
                app.current.pictures.is_some()
            });
            app.current.pictures.as_mut().unwrap().give_repaint(50);
            pictured_ticking(&mut app);
            assert_eq!(shown(&app).shown_pixels(0), Some((10, 5)));
            assert_eq!(shown(&app).repaints(), 0);
            let before = app.want();
            let pictures = app.current.pictures.as_mut().unwrap();
            let reading = pictures.reading_left();
            assert!(reading.0 < pictures::PAGE_SVG_READ);
            pictures.spend_repaint();
            pictures.refill_with(pictures::PAGE_REPAINT_WORK);
            let surface = Surface::new(to.0, to.1, Scale::new(scale).unwrap()).unwrap();
            app.input(Input::Resize(surface), &mut Board::default());
            pictured_ticking(&mut app);
            let after = app.want();
            assert_eq!(
                (after.width == before.width, after.height == before.height),
                (true, scale == 2),
                "only the height, or only the scale, changed"
            );
            let box_ = (40 * usize::from(scale), 20 * usize::from(scale));
            assert_eq!(shown(&app).shown_pixels(0), Some(box_), "{to:?}");
            assert_eq!(shown(&app).repaints(), 1);
            // Painting again was given its reading again; the first
            // paintings' is where it was.
            let pictures = app.current.pictures.as_ref().unwrap();
            assert_eq!(pictures.reading_left(), reading);
            slots_free(&app);
        }
    }

    /// A painting again the render thread's full lane did not take is
    /// asked again, not given up.
    #[test]
    fn a_painting_again_the_lane_refuses_is_asked_again() {
        let table =
            halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
        let mut app = app_at(table, 2);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/h");
        held_until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        let held = hold_render(&app);
        while app
            .renderer
            .post(Lane::Drop(Dropped::Document(Document::blank())))
            .is_ok()
        {}
        tick(&mut app, pictures::REPAINT_SETTLE);
        for _ in 0..5 {
            app.poll(0);
        }
        assert!(!shown(&app).repainting());
        assert!(shown(&app).busy());
        drop(held);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((80, 40)));
        slots_free(&app);
    }

    /// A `2x` candidate painted again keeps its density: its layout is
    /// unchanged by it.
    #[test]
    fn a_dense_candidate_painted_again_is_laid_as_before() {
        let table = served(
            "<body style=margin:0><img srcset='/s.svg 2x' alt=s style=width:20px>",
            "<svg xmlns='http://www.w3.org/2000/svg' width='16' height='8'>\
             <rect width='16' height='8' fill='red'/></svg>",
        );
        let mut app = app_at(table, 1);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/s");
        held_until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        let before = fits(&app);
        assert_eq!(before[0].1, 20);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 1);
        assert_eq!(shown(&app).shown_pixels(0), Some((20, 10)));
        assert_eq!(fits(&app), before);
        slots_free(&app);
    }

    /// A layout to be laid once more holds a painting again as a running
    /// relayout does.
    #[test]
    fn a_layout_to_be_laid_again_holds_the_painting_again() {
        let table =
            halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
        let mut app = app_at(table, 2);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/h");
        held_until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        tick(&mut app, 2 * pictures::REPAINT_SETTLE);
        app.current.again = true;
        app.poll(0);
        assert!(!shown(&app).repainting());
        assert_eq!(shown(&app).repaints(), 0);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((80, 40)));
        slots_free(&app);
    }

    /// Many pictures painted again one after another are laid together:
    /// sixteen icons laid four times their size take one relayout, not
    /// sixteen, each asked as the last comes.
    #[test]
    fn pictures_painted_again_together_are_laid_by_one_relayout() {
        const ICONS: usize = 16;
        let mut html = String::from("<body style=margin:0>");
        let mut table = Table::default();
        for at in 0..ICONS {
            html.push_str(&format!(
                "<img src=/i{at}.svg alt=i style=width:32px;height:32px>"
            ));
            table = table.reply(
                &format!("https://example.org/i{at}.svg"),
                200,
                &[("content-type", "image/svg+xml")],
                b"<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                  <circle cx='4' cy='4' r='3' fill='red'/></svg>",
            );
        }
        let table = Arc::new(table.page("https://example.org/i", "text/html", &html));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/i");
        // Shown first with no work to paint them again; then given it,
        // for a new height.
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        app.current.pictures.as_mut().unwrap().give_repaint(0);
        pictured_ticking(&mut app);
        assert_eq!(fits(&app).len(), ICONS);
        assert_eq!(shown(&app).repaints(), 0);
        app.current
            .pictures
            .as_mut()
            .unwrap()
            .refill_with(pictures::PAGE_REPAINT_WORK);
        let surface = Surface::new(800, 500, Scale::new(1).unwrap()).unwrap();
        app.input(Input::Resize(surface), &mut Board::default());
        relaid(&mut app);
        app.poll(0);
        tick(
            &mut app,
            pictures::REPAINT_SETTLE + pictures::PICTURE_SETTLE,
        );
        SETS.with(|sets| sets.set(0));
        held_until(&mut app, "they were not painted again", |app| {
            shown(app).repaints() == ICONS && !shown(app).repainting()
        });
        relaid(&mut app);
        for at in 0..ICONS {
            assert_eq!(shown(&app).shown_pixels(at), Some((32, 32)), "{at}");
        }
        assert_eq!(SETS.with(std::cell::Cell::get), 1);
        slots_free(&app);
    }

    /// The host measurement behind DESIGN.md §10's batching: a page of
    /// `TD_WEB_ICONS` (64) SVG icons laid four times their size, by the
    /// real clock, from the page shown to every icon painted again and
    /// laid: the wall time, the paintings again and the relayouts.
    /// Release build.
    #[test]
    #[ignore = "host measurement: run alone, release build"]
    fn measure_repaint_batches() {
        let icons: usize = std::env::var("TD_WEB_ICONS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(64);
        let mut html = String::from("<body style=margin:0>");
        let mut table = Table::default();
        for at in 0..icons {
            html.push_str(&format!(
                "<img src=/i{at}.svg alt=i style=width:32px;height:32px>"
            ));
            table = table.reply(
                &format!("https://example.org/i{at}.svg"),
                200,
                &[("content-type", "image/svg+xml")],
                b"<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                  <circle cx='4' cy='4' r='3' fill='red'/></svg>",
            );
        }
        let table = Arc::new(table.page("https://example.org/i", "text/html", &html));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/i");
        SETS.with(|sets| sets.set(0));
        let started = std::time::Instant::now();
        let deadline = started + std::time::Duration::from_secs(120);
        while (0..icons).any(|at| shown(&app).shown_pixels(at) != Some((32, 32)))
            || app.current.relayout.is_some()
            || shown(&app).busy()
        {
            assert!(std::time::Instant::now() < deadline);
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        println!(
            "{icons} icons: {:.2?}, {} paintings again, {} relayouts",
            started.elapsed(),
            shown(&app).repaints(),
            SETS.with(std::cell::Cell::get),
        );
    }

    /// A page's inline drawings are painted as one batch on the render
    /// thread, each answered as it is painted, so they come together: the
    /// window, polled at its own pace and its clock moving as fast, lays
    /// them all within two relayouts after its first however many there
    /// are, where one drawing a poll would take a relayout a settle.
    #[test]
    fn a_pages_drawings_come_in_one_batch_and_few_relayouts() {
        const DRAWINGS: usize = 16;
        let mut html = String::from("<body style=margin:0;color:#ff0000>");
        for _ in 0..DRAWINGS {
            html.push_str(
                "<svg width=8 height=8><rect width=8 height=8 fill=currentColor /></svg>",
            );
        }
        let table = Arc::new(Table::default().page("https://example.org/i", "text/html", &html));
        let mut app = app_at(table, 1);
        app.clock.fixed = Some(1_000);
        SETS.with(|sets| sets.set(0));
        typed(&mut app, "example.org/i");
        let deadline = std::time::Instant::now() + WAIT;
        while app.current.pictures.is_none()
            || fits(&app).len() < DRAWINGS
            || app.current.relayout.is_some()
            || app.current.again
            || shown(&app).busy()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the drawings did not come"
            );
            tick(&mut app, LOADING_WAIT_MS);
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(LOADING_WAIT_MS));
        }
        assert_eq!(shown(&app).batches(), 1);
        // One, or two should a loaded host part the batch across polls;
        // one drawing a poll takes four.
        let relayouts = SETS.with(std::cell::Cell::get);
        assert!(relayouts <= 2, "{relayouts}");
        let pixels = window_pixels(&mut app);
        for node in picture_nodes(&app) {
            assert_eq!(
                pixel(&app, &pixels, picture_point(&app, node)),
                [0, 0, 255, 255]
            );
        }
    }

    /// The host measurement behind DESIGN.md §10's "Inline drawings": a
    /// page of `TD_WEB_DRAWINGS` (128) inline 24 by 24 icons in
    /// `currentColor`, by the real clock, the window polled at its own
    /// pace (`wait_ms`), from the page shown to every icon painted and
    /// laid: the wall time and the relayouts. Release build.
    #[test]
    #[ignore = "host measurement: run alone, release build"]
    fn measure_drawing_batches() {
        let icons: usize = std::env::var("TD_WEB_DRAWINGS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(128);
        let mut html = String::from("<body style=margin:0;color:#1f6feb>");
        for _ in 0..icons {
            html.push_str(
                "<svg width=24 height=24 viewBox='0 0 16 16' fill=currentColor>\
                 <path d='M8 0a8 8 0 1 1 0 16A8 8 0 0 1 8 0zm0 3a5 5 0 1 0 0 10A5 5 \
                 0 0 0 8 3z'/></svg>",
            );
        }
        let table = Arc::new(Table::default().page("https://example.org/i", "text/html", &html));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/i");
        SETS.with(|sets| sets.set(0));
        let started = std::time::Instant::now();
        let deadline = started + std::time::Duration::from_secs(120);
        let done = |app: &App| {
            app.current.pictures.is_some()
                && (0..icons).all(|at| shown(app).shown_pixels(at) == Some((24, 24)))
                && app.current.relayout.is_none()
                && !app.current.again
                && !shown(app).busy()
        };
        while !done(&app) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(app.wait_ms(0)));
            app.poll(0);
        }
        assert_eq!(fits(&app).len(), icons);
        println!(
            "{icons} drawings: {:.2?}, {} relayouts",
            started.elapsed(),
            SETS.with(std::cell::Cell::get),
        );
    }

    /// A picture refused unposted, for want of the page's repaint work,
    /// does not end the asking: the next picture is looked for and asked
    /// for.
    #[test]
    fn a_picture_refused_unposted_leaves_the_next_asked() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/two",
                    "text/html",
                    "<body style=margin:0><img src=/a.svg alt=a style=width:110px;height:110px>\
                     <img src=/b.svg alt=b style=width:40px;height:20px>",
                )
                .reply(
                    "https://example.org/a.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                      <rect width='100' height='100' fill='red'/></svg>",
                )
                .reply(
                    "https://example.org/b.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    HALVES.as_bytes(),
                ),
        );
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/two");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        // Too little for the first's least, 102 by 102 pixels; enough for
        // the second's, 14 by 7.
        app.current.pictures.as_mut().unwrap().give_repaint(1000);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((100, 100)));
        // The second asked, whatever its work, too little, makes of it.
        assert_eq!(shown(&app).repaints(), 1);
        assert!(!shown(&app).busy());
        slots_free(&app);
    }

    /// A 600 by 400 SVG laid in a box of odd device pixels at scale 2,
    /// 3201 by 1801: painted first at half of it short of room, in 1601
    /// by 901, a half of the box rounded up, it is drawn at 2 with no
    /// copy, so asked again it comes whole.
    #[test]
    fn an_odd_box_painted_lower_for_its_room_comes_whole() {
        let table = served(
            "<body style=margin:0><img src=/s.svg alt=s style=width:1600.5px;height:900.5px>",
            "<svg xmlns='http://www.w3.org/2000/svg' width='600' height='400'>\
             <rect width='600' height='400' fill='red'/></svg>",
        );
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/s");
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 3201, 1801)]);
        assert_eq!(shown(&app).repaints(), 2);
        assert_eq!(shown(&app).shown_pixels(0), Some((3201, 1801)));
        assert_eq!(laid(&app).copies(), 0);
        slots_free(&app);
    }

    /// A first painting of half its box each side rounded up was not
    /// painted for the box: it is copied, fitted exactly, not drawn at 2
    /// and cut; painted again for the box, it is drawn with no copy.
    #[test]
    fn a_first_painting_of_half_its_box_is_copied() {
        let table = served(
            "<body style=margin:0><img src=/s.svg alt=s style=width:99px;height:49px>",
            "<svg xmlns='http://www.w3.org/2000/svg' width='50' height='25'>\
             <rect width='50' height='25' fill='red'/></svg>",
        );
        let mut app = app_at(table, 1);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/s");
        held_until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        assert_eq!(shown(&app).shown_pixels(0), Some((50, 25)));
        let node = picture_nodes(&app)[0];
        assert_eq!(laid(&app).factor(node), None);
        assert_eq!(laid(&app).copies(), 1);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((99, 49)));
        assert_eq!(laid(&app).factor(node), Some(1));
        assert_eq!(laid(&app).copies(), 0);
        slots_free(&app);
    }

    /// Five pictures painted again together, each beside the others'
    /// old pixels, copies and new ones until their settle: those refused
    /// for room meanwhile are asked once more after it, and all five come
    /// whole.
    #[test]
    fn pictures_refused_for_room_beside_a_batch_are_asked_again() {
        let mut html = String::from("<body style=margin:0>");
        let mut table = Table::default();
        for at in 0..5 {
            html.push_str(&format!(
                "<img src=/w{at}.svg alt=w style=width:1600px;height:900px>"
            ));
            table = table.reply(
                &format!("https://example.org/w{at}.svg"),
                200,
                &[("content-type", "image/svg+xml")],
                b"<svg xmlns='http://www.w3.org/2000/svg' width='1000' height='562'>\
                  <rect width='1000' height='562' fill='red'/></svg>",
            );
        }
        let table = Arc::new(table.page("https://example.org/w", "text/html", &html));
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/w");
        // Shown first with no work to paint them again; then given it,
        // for a new height, the clock held so all five are asked in one
        // batch.
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        app.current.pictures.as_mut().unwrap().give_repaint(0);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 0);
        app.current
            .pictures
            .as_mut()
            .unwrap()
            .refill_with(pictures::PAGE_REPAINT_WORK);
        let surface = Surface::new(800, 500, Scale::new(1).unwrap()).unwrap();
        app.input(Input::Resize(surface), &mut Board::default());
        relaid(&mut app);
        app.poll(0);
        tick(
            &mut app,
            pictures::REPAINT_SETTLE + pictures::PICTURE_SETTLE,
        );
        // A refusal for room ends the batch: those come are laid.
        held_until(&mut app, "none was laid", |app| {
            shown(app).shown_pixels(0) == Some((1600, 900)) && !shown(app).repainting()
        });
        let first = (0..5)
            .filter(|&at| shown(&app).shown_pixels(at) == Some((1600, 900)))
            .count();
        assert!(first < 5, "none refused in the batch: {first}");
        // The batch ended at its first refusal for room, none more asked.
        assert_eq!(shown(&app).repaints(), first + 1);
        pictured_ticking(&mut app);
        for at in 0..5 {
            assert_eq!(shown(&app).shown_pixels(at), Some((1600, 900)), "{at}");
        }
        assert!(shown(&app).repaints() > 5);
        assert_eq!(laid(&app).copies(), 0);
        slots_free(&app);
    }

    /// Two pictures to paint again; the first come, the second held out on
    /// the render thread.
    fn one_come_one_out() -> (App, impl Drop) {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/two",
                    "text/html",
                    "<body style=margin:0><img src=/a.svg alt=a style=width:40px;height:20px>\
                     <img src=/b.svg alt=b style=width:40px;height:20px>",
                )
                .reply(
                    "https://example.org/a.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    HALVES.as_bytes(),
                )
                .reply(
                    "https://example.org/b.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    HALVES.as_bytes(),
                ),
        );
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/two");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        // Shown first with no work to paint them again; then given it,
        // for a new height, at 1000.
        app.current.pictures.as_mut().unwrap().give_repaint(0);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 0);
        app.current
            .pictures
            .as_mut()
            .unwrap()
            .refill_with(pictures::PAGE_REPAINT_WORK);
        app.clock.fixed = Some(1_000);
        let surface = Surface::new(800, 500, Scale::new(1).unwrap()).unwrap();
        app.input(Input::Resize(surface), &mut Board::default());
        relaid(&mut app);
        app.poll(0);
        // Its wait ends at 1250, where the first comes.
        tick(&mut app, pictures::REPAINT_SETTLE);
        held_until(&mut app, "the first was not begun", |app| {
            shown(app).repaints() == 1
        });
        let held = hold_render(&app);
        let came = pictures::tests::came(shown(&app));
        held_until(&mut app, "the first did not come", |app| {
            pictures::tests::came(shown(app)) == came + 1
        });
        assert!(shown(&app).repainting());
        assert_eq!(shown(&app).shown_pixels(0), Some((10, 5)));
        (app, held)
    }

    /// While the next painting again is out, the one come waits to be
    /// laid `REPAINT_BATCH` from when it came, not from the last relayout,
    /// and no longer.
    #[test]
    fn a_batch_waits_its_bound_from_its_first_come() {
        let (mut app, held) = one_come_one_out();
        tick(&mut app, pictures::REPAINT_BATCH - 1);
        app.poll(0);
        assert_eq!(shown(&app).shown_pixels(0), Some((10, 5)));
        tick(&mut app, 1);
        app.poll(0);
        assert_eq!(shown(&app).shown_pixels(0), Some((40, 20)));
        assert!(shown(&app).repainting());
        drop(held);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(1), Some((40, 20)));
        slots_free(&app);
    }

    /// Its inbox closed, as `Escape` while pictures come or leaving
    /// closes it, with one come waiting and the next out: the one come is
    /// laid at once, not after the batch's bound, and the window rests.
    #[test]
    fn a_closed_inbox_ends_a_batch_at_once() {
        let (mut app, held) = one_come_one_out();
        app.current.pictures.as_mut().unwrap().leave();
        app.poll(0);
        assert_eq!(shown(&app).shown_pixels(0), Some((40, 20)));
        drop(held);
        relaid(&mut app);
        assert!(!shown(&app).busy());
        slots_free(&app);
    }

    /// A painting again posted, its least within the page's repaint work
    /// though its box's pixels are not, and refused on the render thread
    /// for its work: asked again once the work is given again.
    #[test]
    fn a_posted_refusal_for_work_is_asked_again_once_given_again() {
        let table =
            halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/h");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        // Its least, 24 by 12, is within 1000; its box, 80 by 40, is not.
        app.current.pictures.as_mut().unwrap().give_repaint(1000);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 1);
        assert_eq!(shown(&app).shown_pixels(0), Some((20, 10)));
        app.current
            .pictures
            .as_mut()
            .unwrap()
            .refill_with(pictures::PAGE_REPAINT_WORK);
        let surface = Surface::new(800, 500, Scale::new(2).unwrap()).unwrap();
        app.input(Input::Resize(surface), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 2);
        assert_eq!(shown(&app).shown_pixels(0), Some((80, 40)));
        slots_free(&app);
    }

    /// A picture that never fits, its old pixels, their copy and its box's
    /// pixels past the pictures term, is refused for its room for good
    /// once none other is come or laid beside it: the picture after it is
    /// painted again, and idle time asks no more.
    #[test]
    fn a_picture_that_never_fits_is_refused_once() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/big",
                    "text/html",
                    "<body style=margin:0><img src=/a.svg alt=a style=width:3200px;height:1800px>\
                     <img src=/b.svg alt=b style=width:40px;height:20px>",
                )
                .reply(
                    "https://example.org/a.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    b"<svg xmlns='http://www.w3.org/2000/svg' width='1700' height='956'>\
                      <rect width='1700' height='956' fill='red'/></svg>",
                )
                .reply(
                    "https://example.org/b.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    HALVES.as_bytes(),
                ),
        );
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/big");
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((1700, 956)));
        assert_eq!(shown(&app).shown_pixels(1), Some((40, 20)));
        // Asked twice at most: once more only if the other came beside it.
        let asked = shown(&app).repaints();
        assert!((2..=3).contains(&asked), "{asked}");
        for _ in 0..20 {
            tick(&mut app, pictures::REPAINT_BATCH);
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!shown(&app).busy());
        assert_eq!(shown(&app).repaints(), asked);
        slots_free(&app);
    }

    /// A painting again refused for its work keeps the picture shown,
    /// fitted to its box, and is not asked again for that box: here the
    /// page's repaint work, too little to clear its least pixels, refuses
    /// it before it is posted, so its body is not read in vain.
    #[test]
    fn a_refused_painting_again_keeps_the_picture_and_is_not_asked_again() {
        let table =
            halves("<body style=margin:0><img src=/h.svg alt=h style=width:40px;height:20px>");
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/h");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        app.current.pictures.as_mut().unwrap().give_repaint(200);
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(shown(&app).repaints(), 0);
        assert_eq!(shown(&app).shown_pixels(0), Some((20, 10)));
        assert_eq!(fits(&app), vec![(nodes[0], 80, 40)]);
        assert_eq!(laid(&app).factor(nodes[0]), Some(4));
        for _ in 0..4 {
            let now = app.clock.fixed.unwrap_or(0) + pictures::REPAINT_SETTLE;
            app.clock.fixed = Some(now);
            app.poll(0);
        }
        assert!(!shown(&app).busy());
        assert_eq!(shown(&app).repaints(), 0);
        slots_free(&app);
    }

    /// A 10 by 5 SVG, a red line 0.2 wide at its middle.
    const LINE: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='5'>\
                        <rect x='4.9' width='0.2' height='5' fill='red'/></svg>";

    /// The app at scale 1 showing `LINE` in a box of `style`, its page's
    /// repaint work given as `work`, its pictures come and painted again.
    fn line_in(style: &str, work: u64) -> App {
        let table = served(
            &format!("<body style=margin:0><img src=/s.svg alt=s style={style}>"),
            LINE,
        );
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        app.current.pictures.as_mut().unwrap().give_repaint(work);
        pictured_ticking(&mut app);
        app
    }

    /// Painted again in an odd box with work for half its pixels, a
    /// picture comes in the box's over 2, each side rounded up, not held
    /// by sixteenths, and replaces its first painting's stretched copy,
    /// drawn at 2 with none: its line sharp, two of its pixels wide.
    #[test]
    fn a_painting_again_halved_for_its_work_is_drawn_with_no_copy() {
        let app = line_in("width:403px;height:200px", 158_000);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 403, 200)]);
        assert_eq!(shown(&app).shown_pixels(0), Some((202, 100)));
        assert_eq!((laid(&app).copies(), laid(&app).short()), (0, 0));
        assert_eq!(laid(&app).factor(nodes[0]), Some(2));
        let (fitted, factor) = drawn(&app);
        assert_eq!((fitted.width, fitted.height, factor), (202, 100, 2));
        for x in [100, 101] {
            assert_eq!(at(fitted, x, 50), [0, 0, 255, 255], "{x}");
        }
        for x in [0, 96, 105, 201] {
            assert_eq!(at(fitted, x, 50), [0, 0, 0, 0], "{x}");
        }
        slots_free(&app);
    }

    /// A box whose work clears less than its pixels, 2403 by 2000 here,
    /// is painted again at a halving, which needs no copy, so it is
    /// shown: held by sixteenths to 2253 by 1875, it needed one beside
    /// its old pixels and that copy's, was refused, and kept its
    /// placeholder for good.
    #[test]
    fn a_large_box_painted_again_short_of_work_is_shown() {
        let app = line_in("width:2403px;height:2000px", 9_000_000);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 2403, 2000)]);
        assert_eq!(shown(&app).shown_pixels(0), Some((1202, 1000)));
        assert_eq!((laid(&app).copies(), laid(&app).short()), (0, 0));
        assert_eq!(laid(&app).factor(nodes[0]), Some(2));
        slots_free(&app);
    }

    /// A box whose copy was refused is painted again for it, which needs
    /// none, though its pixels are within one of the box's: a picture
    /// painted whole the window's width and 8100 px tall, 24 MiB, then
    /// laid a pixel wider, whose copy beside it passes the term, is
    /// painted at half for its room beside its old pixels, then whole
    /// once they are let go, not left its placeholder.
    #[test]
    fn a_box_whose_copy_was_refused_is_painted_again() {
        let mut app = line_in("width:100%;height:8100px", pictures::PAGE_REPAINT_WORK);
        let nodes = picture_nodes(&app);
        let (_, was, height) = fits(&app)[0];
        assert!(was > 700, "{was}");
        assert_eq!(shown(&app).shown_pixels(0), Some((was, height)));
        let before = shown(&app).repaints();
        app.input(Input::Resize(surface(801)), &mut Board::default());
        relaid(&mut app);
        let node = laid(&app).tree().pictures()[0];
        assert!(laid(&app).refused(node));
        assert_eq!(laid(&app).laid_box(node), Some((was + 1, height)));
        pictured_ticking(&mut app);
        assert_eq!(fits(&app), vec![(nodes[0], was + 1, height)]);
        assert_eq!(shown(&app).repaints(), before + 2);
        assert_eq!(shown(&app).shown_pixels(0), Some((was + 1, height)));
        assert_eq!((laid(&app).copies(), laid(&app).short()), (0, 0));
        assert_eq!(laid(&app).factor(nodes[0]), Some(1));
        slots_free(&app);
    }

    /// The app at scale 1 showing a ratio-only SVG filling its width,
    /// whose painting again for that box, posted, came while the window
    /// was resized to 500 and was let go by the settle just made: the
    /// app, the pixels first painted, the box it was painted for and the
    /// fit laid at 500.
    fn painted_for_a_box_left() -> BoxLeft {
        let table = served(
            "<body style=margin:0><img src=/s.svg alt=s>",
            "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 4 1'>\
             <rect width='4' height='1' fill='red'/></svg>",
        );
        let mut app = app_at(table, 1);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/s");
        held_until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        let first = shown(&app).shown_pixels(0);
        let (_, width, height) = fits(&app)[0];
        assert_ne!(first, Some((width, height)));
        // Posted for the box shown, then the window resized at once.
        let deadline = std::time::Instant::now() + WAIT;
        while !shown(&app).repainting() {
            assert!(std::time::Instant::now() < deadline, "none was posted");
            let now = app.clock.fixed.unwrap_or(0) + pictures::REPAINT_SETTLE;
            app.clock.fixed = Some(now);
            app.poll(0);
        }
        app.input(Input::Resize(surface(500)), &mut Board::default());
        held_until(&mut app, "it did not come", |app| {
            app.current.relayout.is_none() && !app.current.again && !shown(app).repainting()
        });
        let left = fits(&app)[0];
        assert!(left.1 < width);
        assert!(pictures::tests::came(shown(&app)) > shown(&app).settled());
        // The settle lets it go.
        app.clock.fixed = Some(app.clock.fixed.unwrap_or(0) + pictures::PICTURE_SETTLE);
        app.poll(0);
        assert_eq!(pictures::tests::came(shown(&app)), shown(&app).settled());
        (app, first, (width, height), left)
    }

    /// A node's index and its box's size, as `fits` gives them.
    type Fitting = (usize, usize, usize);

    /// What `painted_for_a_box_left` gives.
    type BoxLeft = (App, Option<(usize, usize)>, (usize, usize), Fitting);

    /// A painting again that comes for a box the picture has since left,
    /// the window resized while it was out, is let go at the settle, not
    /// shown, and the box it is laid in painted for after.
    #[test]
    fn a_painting_again_for_a_box_since_left_is_let_go() {
        let (mut app, first, _, left) = painted_for_a_box_left();
        // The first painting is laid again.
        relaid(&mut app);
        assert_eq!(fits(&app)[0], left);
        assert_eq!(shown(&app).shown_pixels(0), first);
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).repaints(), 2);
        assert_eq!(shown(&app).shown_pixels(0), Some((left.1, left.2)));
        assert_eq!(laid(&app).copies(), 0);
        slots_free(&app);
    }

    /// The window back at the box a painting again let go was made for,
    /// before the box it went to is painted for, that box is painted
    /// for again, not left drawn from a copy for good.
    #[test]
    fn a_box_come_back_to_after_its_painting_was_let_go_is_painted_again() {
        let (mut app, _, (width, height), _) = painted_for_a_box_left();
        app.input(Input::Resize(surface(800)), &mut Board::default());
        pictured_ticking(&mut app);
        assert_eq!(fits(&app)[0].1, width);
        assert_eq!(shown(&app).shown_pixels(0), Some((width, height)));
        assert_eq!(laid(&app).copies(), 0);
        slots_free(&app);
    }

    /// A page with less repaint work left than the last halving at or
    /// above a picture's least takes is refused it unposted, its body not
    /// read: a 100 by 50 SVG in a 150 by 75 box has a least of 0.69, so
    /// its one attempt is the whole box, 11250 pixels.
    #[test]
    fn a_painting_again_its_work_cannot_reach_is_not_posted() {
        let table = served(
            "<body style=margin:0><img src=/s.svg alt=s style=width:150px;height:75px>",
            "<svg xmlns='http://www.w3.org/2000/svg' width='100' height='50'/>",
        );
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/s");
        until(&mut app, "the page did not come", |app| {
            app.current.pictures.is_some()
        });
        app.current.pictures.as_mut().unwrap().give_repaint(8_000);
        pictured_ticking(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 150, 75)]);
        assert_eq!(shown(&app).shown_pixels(0), Some((100, 50)));
        assert_eq!(shown(&app).repaints(), 0);
        slots_free(&app);
    }

    /// Painting again spends its own work, given again for each size the
    /// page is laid at: never the work pictures still to come are
    /// painted from, and not spent out by many resizes.
    #[test]
    fn painting_again_spends_its_own_work_given_again_each_size() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/w",
                    "text/html",
                    "<body style=margin:0><img src=/w.svg alt=w>",
                )
                .reply(
                    "https://example.org/w.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 4 1'>\
                      <rect width='4' height='1' fill='red'/></svg>",
                ),
        );
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/w");
        pictured_ticking(&mut app);
        let (paint, _) = shown(&app).paint_left();
        for (at, width) in [700, 600, 500].into_iter().enumerate() {
            // Its work spent as though many sizes had been painted.
            shown(&app).spend_repaint();
            let surface = Surface::new(width, 600, Scale::new(1).unwrap()).unwrap();
            app.input(Input::Resize(surface), &mut Board::default());
            pictured_ticking(&mut app);
            assert_eq!(shown(&app).repaints(), at + 2, "{width}");
            let (_, laid_width, height) = fits(&app)[0];
            assert!(laid_width < width);
            assert_eq!(shown(&app).shown_pixels(0), Some((laid_width, height)));
            assert_eq!(shown(&app).paint_left().0, paint);
        }
        slots_free(&app);
    }

    /// A ratio alone laid past td-ui's bounds, 401 by 16001 here, is
    /// drawn soft from a copy within them at the least whole factor, each
    /// side rounded up so its last row and column are painted, not as its
    /// placeholder; then painted again sharp in the copy's pixels.
    #[test]
    fn a_tall_ratio_only_svg_is_drawn_soft_within_the_bounds() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/t",
                    "text/html",
                    "<body style=margin:0><div style=width:401px><img src=/t.svg alt=t></div>",
                )
                .reply(
                    "https://example.org/t.svg",
                    200,
                    &[("content-type", "image/svg+xml")],
                    b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 401 16001'>\
                      <rect width='401' height='16001' fill='red'/></svg>",
                ),
        );
        let mut app = app_at(table, 1);
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/t");
        until(&mut app, "the picture was not laid", |app| {
            app.current.relayout.is_none()
                && !app.current.again
                && app
                    .current
                    .laid()
                    .is_some_and(|laid| laid.fits().count() == 1)
        });
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 401, 16001)]);
        let edges = |fitted: &td_ui::picture::Fitted| {
            assert_eq!((fitted.width, fitted.height), (201, 8001));
            for (x, y) in [(200, 0), (0, 8000), (200, 8000)] {
                assert_eq!(fitted.bgra[(y * fitted.width + x) * 4 + 3], 255, "{x},{y}");
            }
        };
        {
            let laid = laid(&app);
            edges(laid.fit_copy(nodes[0]).unwrap().fitted());
            assert_eq!(laid.fitted_by(0).unwrap().1, 2);
            assert_eq!(laid.copies(), 1);
        }
        // Painted again in the copy's pixels, and drawn at the copy's
        // factor with no copy.
        pictured_ticking(&mut app);
        assert_eq!(shown(&app).shown_pixels(0), Some((201, 8001)));
        assert_eq!(shown(&app).repaints(), 1);
        let laid = laid(&app);
        assert_eq!(laid.factor(nodes[0]), Some(2));
        assert_eq!(laid.copies(), 0);
        edges(laid.fitted_by(0).unwrap().0);
        slots_free(&app);
    }

    /// A box laid past td-ui's bounds takes at most a quarter of the
    /// pictures term (`SOFT_COPY_SHARE`), so it does not starve the
    /// pictures laid after it: a 7 by 5 picture laid 5000 px square at
    /// scale 2 is drawn from a 1667 square copy at 6, not a 42 MiB one at
    /// 3, and six 600 by 400 pictures laid 601 by 401 beside it show.
    #[test]
    fn a_soft_copy_leaves_the_term_to_the_pictures_after_it() {
        let mut html = String::from(
            "<body style=margin:0><img src=/big.png alt=b style=width:5000px;height:5000px>",
        );
        let mut table =
            Table::default().picture("https://example.org/big.png", &png(7, 5, [9, 9, 9]));
        for at in 0..6 {
            html.push_str(&format!(
                "<img src=/p{at}.png alt=p style=width:601px;height:401px>"
            ));
            table = table.picture(
                &format!("https://example.org/p{at}.png"),
                &png(600, 400, [at, 9, 9]),
            );
        }
        let table = Arc::new(table.page("https://example.org/g", "text/html", &html));
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/g");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        let shown: Vec<usize> = fits(&app).iter().map(|(node, ..)| *node).collect();
        assert_eq!(shown, nodes);
        let laid = laid(&app);
        let copy = laid.fit_copy(nodes[0]).unwrap();
        assert_eq!((copy.fitted().width, copy.fitted().height), (1667, 1667));
        assert_eq!(laid.fitted_by(0).unwrap().1, 6);
        assert_eq!(laid.copies(), 7);
        slots_free(&app);
    }

    /// A box past td-ui's bounds whose copy, held to its share, still
    /// finds no room in the pictures term keeps its placeholder: nine
    /// pictures and their copies laid before it, 41 MiB, hold too much of
    /// it for its 10.6 MiB.
    #[test]
    fn a_soft_copy_without_room_keeps_its_placeholder() {
        let mut html = String::from("<body style=margin:0>");
        let mut table =
            Table::default().picture("https://example.org/big.png", &png(7, 5, [9, 9, 9]));
        for at in 0..9 {
            html.push_str(&format!(
                "<img src=/p{at}.png alt=p style=width:601px;height:401px>"
            ));
            table = table.picture(
                &format!("https://example.org/p{at}.png"),
                &png(600, 400, [at, 9, 9]),
            );
        }
        html.push_str("<img src=/big.png alt=b style=width:5000px;height:5000px>");
        let table = Arc::new(table.page("https://example.org/r", "text/html", &html));
        let mut app = app_at(table, 2);
        typed(&mut app, "example.org/r");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        let shown: Vec<usize> = fits(&app).iter().map(|(node, ..)| *node).collect();
        assert_eq!(shown, nodes[..9]);
        assert_eq!(laid(&app).copies(), 9);
        slots_free(&app);
    }

    #[test]
    fn a_picture_redirected_to_http_is_refused_at_that_hop() {
        let picture = png(3, 3, [9, 9, 9]);
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/m",
                    "text/html",
                    "<img src=/r.png alt=r>",
                )
                .redirect("https://example.org/r.png", "http://example.org/r.png")
                .picture("http://example.org/r.png", &picture)
                .page(
                    "http://plain.example/",
                    "text/html",
                    "<img src=/p.png alt=p>",
                )
                .picture("http://plain.example/p.png", &picture),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/m");
        pictured(&mut app);
        assert!(fits(&app).is_empty());
        assert_eq!(refused(&app, 0), Some(pictures::Why::Failed));
        assert_eq!(notes(&mut app), "the page's picture is not shown");
        let urls = table.urls();
        assert!(urls.contains(&"https://example.org/r.png".to_string()));
        assert!(!urls.contains(&"http://example.org/r.png".to_string()));
        // An `http` page's `http` picture is no mixed content.
        typed(&mut app, "http://plain.example/");
        pictured(&mut app);
        assert_eq!(fits(&app).len(), 1);
        slots_free(&app);
    }

    #[test]
    fn pictures_past_max_pictures_keep_their_placeholders() {
        let count = td_page::inline::MAX_PICTURES + 2;
        let picture = png(1, 1, [1, 1, 1]);
        let mut table = Table::default().page(
            "https://example.org/many",
            "text/html",
            &(0..count)
                .map(|n| format!("<img src=/p{n}.png alt=p>"))
                .collect::<String>(),
        );
        for n in 0..count {
            table = table.picture(&format!("https://example.org/p{n}.png"), &picture);
        }
        let table = Arc::new(table);
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/many");
        pictured(&mut app);
        assert_eq!(fits(&app).len(), td_page::inline::MAX_PICTURES);
        // The first in tree order, each once.
        let mut asked = table.urls();
        asked.retain(|url| url.ends_with(".png"));
        asked.sort_unstable();
        let mut first: Vec<_> = (0..td_page::inline::MAX_PICTURES)
            .map(|n| format!("https://example.org/p{n}.png"))
            .collect();
        first.sort_unstable();
        assert_eq!(asked, first);
        assert_eq!(
            notes(&mut app),
            format!("2 of the page's {count} pictures are not shown")
        );
        slots_free(&app);
    }

    /// The pictures term refuses a decoding past it, and a fitted copy;
    /// each keeps its placeholder.
    #[test]
    fn the_pictures_term_bounds_what_a_page_decodes_and_fits() {
        let table = Table::default()
            .page(
                "https://example.org/t",
                "text/html",
                "<img src=/small.png alt=s><img src=/big.png alt=b>\
                 <img src=/small.png width=1100 height=1000 alt=w>",
            )
            .picture("https://example.org/small.png", &png(4, 4, [5, 5, 5]))
            .picture("https://example.org/big.png", &png(1100, 1000, [5, 5, 5]));
        let mut app = app(table);
        // Room for the small one and its bookkeeping; 1100 by 1000 pixels
        // are 4.2 MiB.
        app.pictures_term = 4 << 20;
        typed(&mut app, "example.org/t");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 4, 4)]);
        assert_eq!(refused(&app, 1), Some(pictures::Why::Room));
        // Decoded, but its box takes more than the term has.
        assert_eq!(refused(&app, 2), None);
        assert_eq!(glyph_text(&mut app), "bw");
        assert_eq!(
            app.current.pictures.as_ref().unwrap().term().limit(),
            (4 << 20) + td_alloc::Budget::metadata_bytes()
        );
        slots_free(&app);
    }

    /// Pictures that come within `PICTURE_SETTLE` of a settle wait for the
    /// next: those come are laid together by one relayout, the reader's
    /// place kept, and a fitted copy at the same size kept.
    #[test]
    fn pictures_come_together_are_laid_by_one_relayout_keeping_the_top() {
        let markup = format!(
            "<img src=/a.png width=10 alt=a><img src=/b.png alt=b><img src=/c.png alt=c>{}",
            numbered(200)
        );
        let table = Table::default()
            .page("https://example.org/s", "text/html", &markup)
            .picture("https://example.org/a.png", &png(20, 100, [1, 2, 3]))
            .picture("https://example.org/b.png", &png(20, 300, [1, 2, 3]))
            .picture("https://example.org/c.png", &png(20, 200, [1, 2, 3]));
        let (gate, release) = gate(
            table,
            &["https://example.org/b.png", "https://example.org/c.png"],
        );
        let mut app = app_over(gate.clone());
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/s");
        // The first comes and is laid at once: no settle before it.
        until(&mut app, "a was not laid", |app| {
            fits(app).len() == 1 && app.current.relayout.is_none()
        });
        let nodes = picture_nodes(&app);
        for _ in 0..5 {
            key(&mut app, "PageDown");
        }
        let before = top(&app);
        let text = line_text(&app, top_line(&app));
        let kept = laid(&app).fit_copy(nodes[0]).unwrap().try_clone().unwrap();
        // b and c come within PICTURE_SETTLE of it: taken, not laid.
        release.send(()).unwrap();
        release.send(()).unwrap();
        until(&mut app, "b and c did not come", |app| {
            pictures::tests::came(app.current.pictures.as_ref().unwrap()) == 3
        });
        for _ in 0..10 {
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.current.relayout.is_none());
        assert_eq!(fits(&app).len(), 1);
        assert!(notes(&mut app).ends_with(" · loading pictures, 1 of 3 shown"));
        // A relayout for another cause lays those settled only.
        key(&mut app, "F8");
        relaid(&mut app);
        assert_eq!(fits(&app).len(), 1);
        // At PICTURE_SETTLE, one relayout lays both.
        app.clock.fixed = Some(1_000 + pictures::PICTURE_SETTLE);
        // Counted where it is asked: the render thread may have made it
        // and this same poll taken it before the poll returns.
        SETS.with(|sets| sets.set(0));
        app.poll(0);
        assert_eq!(SETS.with(std::cell::Cell::get), 1, "the settle asked one");
        relaid(&mut app);
        assert_eq!(SETS.with(std::cell::Cell::get), 1, "and no other");
        assert_eq!(fits(&app).len(), 3);
        assert!(!app.current.pictures.as_ref().unwrap().busy());
        assert_eq!(top(&app).place, before.place);
        assert_eq!(line_text(&app, top_line(&app)), text);
        assert!(BudgetShared::ptr_eq(
            &kept,
            laid(&app).fit_copy(nodes[0]).unwrap()
        ));
        drop(kept);
        app.poll(0);
        assert!(app.current.relayout.is_none() && !app.current.again);
        assert!(!notes(&mut app).contains("picture"));
        slots_free(&app);
    }

    #[test]
    fn a_click_on_an_unlinked_picture_opens_it() {
        let picture = png(40, 30, [7, 7, 7]);
        let table = site()
            .page(
                "https://example.org/u",
                "text/html",
                "<img src=/u.png alt=u> <a href=/b><img src=/l.png alt=l></a>",
            )
            .picture("https://example.org/u.png", &picture)
            .picture("https://example.org/l.png", &picture);
        let mut app = app(table);
        typed(&mut app, "example.org/u");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app).len(), 2);
        let unlinked = picture_point(&app, nodes[0]);
        app.mouse(PointerPhase::Press, unlinked, false);
        app.mouse(PointerPhase::Release, unlinked, false);
        settle(&mut app);
        assert_eq!(app.title(), "https://example.org/u.png - td-web");
        key(&mut app, "M-Left");
        settle(&mut app);
        pictured(&mut app);
        let linked = picture_point(&app, nodes[1]);
        app.mouse(PointerPhase::Press, linked, false);
        app.mouse(PointerPhase::Release, linked, false);
        settle(&mut app);
        assert_eq!(app.title(), "B - td-web");
    }

    /// An inline drawing in no link is no image a click opens, whatever
    /// `src` it is written with: the pointer over it names nothing and a
    /// click goes nowhere. One in a link follows the link.
    #[test]
    fn a_click_on_an_unlinked_drawing_opens_nothing() {
        let table = site().page(
            "https://example.org/d",
            "text/html",
            "<title>D</title><svg src=/next width=20 height=20>\
             <rect width=20 height=20 /></svg> <a href=/b><svg width=20 height=20>\
             <rect width=20 height=20 /></svg></a>",
        );
        let mut app = app(table);
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        let unlinked = picture_point(&app, nodes[0]);
        app.motion(Some(unlinked));
        assert_eq!(app.hover_image, None);
        app.mouse(PointerPhase::Press, unlinked, false);
        app.mouse(PointerPhase::Release, unlinked, false);
        settle(&mut app);
        assert_eq!(app.title(), "D - td-web");
        let linked = picture_point(&app, nodes[1]);
        app.mouse(PointerPhase::Press, linked, false);
        app.mouse(PointerPhase::Release, linked, false);
        settle(&mut app);
        assert_eq!(app.title(), "B - td-web");
    }

    #[test]
    fn escape_stops_the_pictures_still_to_come_and_a_reload_asks_again() {
        let h = "https://example.org/h.png";
        let table = Table::default()
            .page(
                "https://example.org/e",
                "text/html",
                "<img src=/ok.png alt=k><img src=/h.png alt=h>",
            )
            .picture("https://example.org/ok.png", &png(5, 5, [3, 3, 3]))
            .picture(h, &png(6, 6, [3, 3, 3]));
        let (gate, release) = gate(table, &[h]);
        let mut app = app_over(gate.clone());
        typed(&mut app, "example.org/e");
        asked(&mut app, &gate, h);
        until(&mut app, "ok was not laid", |app| {
            fits(app).len() == 1 && app.current.relayout.is_none()
        });
        assert_eq!(notes(&mut app), "loading pictures, 1 of 2 shown");
        key(&mut app, "Escape");
        assert_eq!(app.status_text(), "pictures stopped");
        assert_eq!(
            notes(&mut app),
            "1 of the page's 2 pictures is not shown; Ctrl+R asks again"
        );
        assert_eq!(refused(&app, 1), Some(pictures::Why::Stopped));
        // Answered after, it is let go, never shown.
        release.send(()).unwrap();
        slots_free(&app);
        for _ in 0..10 {
            app.poll(0);
        }
        assert_eq!(fits(&app).len(), 1);
        assert_eq!(refused(&app, 1), Some(pictures::Why::Stopped));
        // Nothing more to stop.
        key(&mut app, "Escape");
        assert_ne!(app.status_text(), "pictures stopped");
        // A reload asks again.
        key(&mut app, "C-r");
        settle(&mut app);
        until(&mut app, "h was not asked again", |_| {
            started(&gate).iter().filter(|url| *url == h).count() == 2
        });
        release.send(()).unwrap();
        pictured(&mut app);
        assert_eq!(fits(&app).len(), 2);
        assert_eq!(notes(&mut app), "");
        slots_free(&app);
    }

    /// Escape stops a navigation out before the pictures of the page
    /// shown, which wait for it to end before asking for more.
    #[test]
    fn escape_stops_a_navigation_before_the_pictures() {
        let h = "https://example.org/h.png";
        let next = "https://example.org/next";
        let table = Table::default()
            .page(
                "https://example.org/e",
                "text/html",
                "<img src=/h.png><img src=/i.png><img src=/j.png>",
            )
            .page(next, "text/html", "<p>next")
            .picture(h, &png(2, 2, [3, 3, 3]))
            .picture("https://example.org/i.png", &png(2, 2, [3, 3, 3]))
            .picture("https://example.org/j.png", &png(2, 2, [3, 3, 3]));
        let i = "https://example.org/i.png";
        let (gate, release, apart) = gate_apart(table, &[h, next], &[i]);
        let mut app = app_over(gate.clone());
        // Two picture slots, which h and i fill.
        app.picture_slots = 2;
        typed(&mut app, "example.org/e");
        asked(&mut app, &gate, h);
        asked(&mut app, &gate, i);
        type_address(&mut app, "example.org/next");
        asked(&mut app, &gate, next);
        // While the navigation is out, i's answer is taken but j, whose
        // slot it frees, is not asked.
        apart[0].send(()).unwrap();
        until(&mut app, "i did not come", |app| {
            pictures::tests::came(app.current.pictures.as_ref().unwrap()) == 1
        });
        for _ in 0..10 {
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!started(&gate).iter().any(|url| url.ends_with("/j.png")));
        key(&mut app, "Escape");
        assert_eq!(app.status_text(), "stopped");
        assert!(app.current.pictures.as_ref().unwrap().busy());
        key(&mut app, "Escape");
        assert_eq!(app.status_text(), "pictures stopped");
        release.send(()).unwrap();
        release.send(()).unwrap();
        slots_free(&app);
        idle(&app);
    }

    /// A page overtaken while its pictures come lets them go on the render
    /// thread, its decoded pictures and fitted copies with them, and
    /// returns every charge.
    #[test]
    fn an_overtaken_pages_pictures_go_on_the_render_thread() {
        let page = "https://drops.example/";
        let h = "https://drops.example/h.png";
        let table = Table::default()
            .page("https://drops.example/home", "text/html", "<p>home")
            .page(
                page,
                "text/html",
                "<img src=/a.png width=5><img src=/h.png>",
            )
            .picture("https://drops.example/a.png", &png(8, 8, [1, 2, 3]))
            .picture(h, &png(8, 8, [1, 2, 3]));
        let (gate, release) = gate(table, &[h]);
        let told = pictures::tests::watch(page);
        let mut app = app_over(gate.clone());
        typed(&mut app, "drops.example/home");
        drained(&app.renderer);
        let used = app.renderer.budget().used();
        typed(&mut app, "drops.example/");
        asked(&mut app, &gate, h);
        until(&mut app, "a was not laid", |app| {
            fits(app).len() == 1 && app.current.relayout.is_none()
        });
        typed(&mut app, "drops.example/home");
        // h answers after: decoded by no one.
        release.send(()).unwrap();
        slots_free(&app);
        idle(&app);
        drained(&app.renderer);
        let mut drops: Vec<_> = told.try_iter().collect();
        drops.sort_unstable();
        assert_eq!(drops, [("fit", true), ("inline", true), ("pictures", true)]);
        assert_eq!(app.renderer.budget().used(), used);
    }

    /// Pictures take at most `PICTURE_SLOTS` of the subresource slots:
    /// a page of pictures whose origin never answers holds back neither a
    /// navigation nor the next page's sheets.
    #[test]
    fn a_page_of_tarpit_pictures_holds_back_no_navigation_or_sheet() {
        let mut markup = String::new();
        let mut tarpit = Vec::new();
        // More than every slot, so only the picture bound keeps the
        // sheets' slots free.
        for n in 0..subresource::MAX_SUBRESOURCES + 2 {
            markup.push_str(&format!("<img src=/t{n}.png>"));
            tarpit.push(format!("https://example.org/t{n}.png"));
        }
        let table = Table::default()
            .page("https://example.org/t", "text/html", &markup)
            .page(
                "https://example.org/s",
                "text/html",
                "<link rel=stylesheet href=/s.css><i class=s>styled</i>",
            )
            .sheet("https://example.org/s.css", ".s{display:none}");
        let service = Arc::new(Service {
            table,
            tarpit,
            workers: Mutex::new(0),
            free: std::sync::Condvar::new(),
            served: Mutex::new(Vec::new()),
        });
        let mut app = app_over(service.clone());
        // Long past the bound below, so a loaded host's slow navigation
        // is not taken for one held back.
        app.picture_wait = std::time::Duration::from_secs(20);
        typed(&mut app, "example.org/t");
        let tarpits = |service: &Service| {
            let served = service.served.lock().unwrap();
            served
                .iter()
                .filter(|(url, _)| url.ends_with(".png"))
                .count()
        };
        until(&mut app, "the pictures were not asked", |_| {
            tarpits(&service) == pictures::PICTURE_SLOTS
        });
        for _ in 0..20 {
            app.poll(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(tarpits(&service), pictures::PICTURE_SLOTS);
        assert_eq!(app.slots.out(), pictures::PICTURE_SLOTS);
        // The next page's sheet takes a slot the pictures left.
        let started = std::time::Instant::now();
        typed(&mut app, "example.org/s");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(page_text(&app), "");
        assert_eq!(notes(&mut app), "");
        // The tarpit's fetches end at their wait; none past them asked.
        until(&mut app, "the tarpit's fetches did not end", |app| {
            app.slots.out() == 0
        });
        assert_eq!(tarpits(&service), pictures::PICTURE_SLOTS);
    }

    #[test]
    fn a_data_picture_is_decoded_with_no_request() {
        let picture = png(6, 2, [0, 255, 0]);
        let markup = format!(
            "<img src=\"data:image/png;base64,{}\" alt=d><img src=\"data:,nope\" alt=n>",
            base64(&picture)
        );
        let table = Arc::new(Table::default().page("https://example.org/d", "text/html", &markup));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 6, 2)]);
        assert_eq!(refused(&app, 1), Some(pictures::Why::Failed));
        assert_eq!(table.urls(), ["https://example.org/d"]);
    }

    /// A `data:` candidate chosen from a `srcset` is decoded from it, at
    /// its density, with no request.
    #[test]
    fn a_data_candidate_is_decoded_from_its_srcset() {
        let one = base64(&png(3, 2, [255, 0, 0]));
        let two = base64(&png(6, 4, [0, 255, 0]));
        let markup = format!(
            "<body style=margin:0><img src=\"data:image/png;base64,{one}\" \
             srcset=\"data:image/png;base64,{two} 2x\">"
        );
        let table = Arc::new(Table::default().page("https://example.org/d", "text/html", &markup));
        let mut app = app_at(table.clone(), 2);
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 6, 4)]);
        assert_eq!(laid(&app).factor(nodes[0]), Some(1));
        let pixels = window_pixels(&mut app);
        assert_eq!(
            pixel(&app, &pixels, picture_point(&app, nodes[0])),
            [0, 255, 0, 255]
        );
        assert_eq!(table.urls(), ["https://example.org/d"]);
    }

    /// The render thread held on a relayout of its own until the guard
    /// goes: what is posted after it waits in the lane.
    fn hold_render(app: &App) -> impl Drop {
        use crate::document::tests::{again_of, hold, WAITS};
        let held = hold();
        let page = app.current.doc.page().unwrap();
        let want = Want {
            width: WAITS,
            ..app.want()
        };
        let again = again_of(page, want);
        let (fonts, cancel, answer) = app.renderer.relayout_parts(&app.window_budget).unwrap();
        assert!(app
            .renderer
            .post(Lane::Again {
                again,
                fonts,
                page_fonts: None,
                cancel,
                answer,
            })
            .is_ok());
        crate::document::tests::held_begun();
        held
    }

    /// A page of `count` `data:` pictures one pixel wide and 8192 tall,
    /// each laid 8192 wide and one tall.
    fn thin_pictures(count: usize) -> String {
        let picture = png(1, 8192, [9, 99, 199]);
        let src = format!("data:image/png;base64,{}", base64(&picture));
        let mut markup = String::from("<body style=margin:0><p>thin");
        for _ in 0..count {
            markup.push_str(&format!("<img src=\"{src}\" width=8192 height=1>"));
        }
        markup.push_str("<p>end");
        markup
    }

    /// The fitted copies one layout makes take at most its work: one
    /// past it keeps its placeholder, is not counted shown, and is noted.
    /// Both come before the window takes either, so one settle lays both.
    #[test]
    fn a_layouts_copies_take_at_most_its_work() {
        let (a, b) = ("https://example.org/a.png", "https://example.org/b.png");
        let table = Table::default()
            .page(
                "https://example.org/w",
                "text/html",
                "<body style=margin:0><img src=/a.png width=15 height=15 alt=aa>\
                 <img src=/b.png width=15 height=15 alt=bb>",
            )
            .picture(a, &png(10, 10, [0, 0, 255]))
            .picture(b, &png(10, 10, [0, 0, 255]));
        let (gate, release) = gate(table, &[a, b]);
        let mut app = app_over(gate.clone());
        let one = td_ui::picture::Picture::new(10, 10, vec![0; 400])
            .unwrap()
            .into_fitted()
            .fit_exact_cost(15, 15)
            .unwrap()
            .steps;
        app.fit_work = one + one / 2;
        typed(&mut app, "example.org/w");
        asked(&mut app, &gate, a);
        asked(&mut app, &gate, b);
        relaid(&mut app);
        let held = hold_render(&app);
        release.send(()).unwrap();
        release.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(held);
        let deadline = std::time::Instant::now() + WAIT;
        while pictures::tests::ready(app.current.pictures.as_ref().unwrap()) < 2 {
            assert!(std::time::Instant::now() < deadline, "not decoded");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 15, 15)]);
        assert_eq!(laid(&app).short(), 1);
        assert_eq!(glyph_text(&mut app), "bb");
        assert_eq!(notes(&mut app), "1 of the page's 2 pictures is not shown");
        slots_free(&app);
    }

    /// A page of thin pictures laid very wide (DESIGN.md §10's bound on
    /// fitting): each copy costs its axes in turn, so all are laid in a
    /// relayout of bounded work, and a navigation from it cancels the
    /// relayout it starts beside, so its own page is made first; the page
    /// is laid again once the navigation ends without a page.
    #[test]
    fn a_navigation_cancels_the_relayout_of_the_page_shown() {
        let next = "https://example.org/next";
        let table = Table::default()
            .page(
                "https://example.org/thin",
                "text/html",
                &thin_pictures(td_page::inline::MAX_PICTURES),
            )
            .page(next, "text/html", "<p>next");
        let (gate, release) = gate(table, &[next]);
        let mut app = app_over(gate.clone());
        typed(&mut app, "example.org/thin");
        pictured(&mut app);
        assert_eq!(fits(&app).len(), td_page::inline::MAX_PICTURES);
        assert_eq!(laid(&app).short(), 0);
        let fitted = std::time::Instant::now();
        resize(&mut app, 700);
        let laid_again = fitted.elapsed();
        assert_eq!(fits(&app).len(), td_page::inline::MAX_PICTURES);
        // A relayout asked, then a navigation before it is taken.
        app.input(Input::Resize(surface(760)), &mut Board::default());
        let running = app
            .current
            .relayout
            .as_ref()
            .unwrap()
            .cancel
            .try_clone()
            .unwrap();
        let started = std::time::Instant::now();
        type_address(&mut app, "example.org/next");
        assert!(running.load(Ordering::SeqCst));
        assert!(app.current.relay_after);
        asked(&mut app, &gate, next);
        // Cancelled, it is not asked again while the navigation is out.
        until(&mut app, "the relayout was not taken", |app| {
            app.current.relayout.is_none()
        });
        assert!(app.current.again);
        // Stopped: the page shown is laid again for the window.
        key(&mut app, "Escape");
        relaid(&mut app);
        assert!(!app.current.relay_after);
        assert_eq!(laid(&app).want.width, app.want().width);
        assert_eq!(fits(&app).len(), td_page::inline::MAX_PICTURES);
        // Asked again, its page made behind no relayout.
        app.input(Input::Resize(surface(700)), &mut Board::default());
        type_address(&mut app, "example.org/next");
        // The stopped fetch, then this one.
        release.send(()).unwrap();
        release.send(()).unwrap();
        settle(&mut app);
        let shown = started.elapsed();
        assert_eq!(page_text(&app), "next");
        eprintln!(
            "thin pictures: laid again in {laid_again:.1?}, the navigation shown in {shown:.1?}"
        );
        slots_free(&app);
    }

    /// Block-level and floated pictures, and one in a link, are laid and
    /// drawn as inline ones are; a refused one draws its frame and alt.
    #[test]
    fn block_level_pictures_are_laid_and_drawn() {
        let table = site()
            .page(
                "https://example.org/blocks",
                "text/html",
                "<body style=margin:0><img src=/a.png style=display:block alt=a>\
                 <img src=/b.png style=float:left width=20 alt=b>\
                 <a href=/x><img src=/c.png style=display:block alt=c></a>\
                 <img src=/gone.png style=display:block width=60 height=30 alt=zz>",
            )
            .picture("https://example.org/a.png", &png(30, 20, [255, 0, 0]))
            .picture("https://example.org/b.png", &png(10, 10, [0, 255, 0]))
            .picture("https://example.org/c.png", &png(12, 8, [0, 0, 255]));
        let mut app = app(table);
        typed(&mut app, "example.org/blocks");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(
            fits(&app),
            vec![(nodes[0], 30, 20), (nodes[1], 20, 20), (nodes[2], 12, 8)]
        );
        assert_eq!(images(&mut app).len(), 3);
        assert_eq!(glyph_text(&mut app), "zz");
        let pixels = window_pixels(&mut app);
        for (at, bgra) in [
            (0, [0, 0, 255, 255]),
            (1, [0, 255, 0, 255]),
            (2, [255, 0, 0, 255]),
        ] {
            assert_eq!(
                pixel(&app, &pixels, picture_point(&app, nodes[at])),
                bgra,
                "picture {at}"
            );
        }
        assert_eq!(notes(&mut app), "1 of the page's 4 pictures is not shown");
        slots_free(&app);
    }

    /// Pictures fitted to the window's width, whose copies at a new width
    /// have no room beside the old ones', are laid again once with the
    /// old let go: every resize shows them all.
    #[test]
    fn copies_refused_beside_the_old_layouts_are_made_with_it_let_go() {
        let table = Table::default()
            .page(
                "https://example.org/wide",
                "text/html",
                "<body style=margin:0><img src=/a.png style=width:100%>\
                 <img src=/b.png style=width:100%>",
            )
            .picture("https://example.org/a.png", &png(100, 100, [1, 2, 3]))
            .picture("https://example.org/b.png", &png(100, 100, [4, 5, 6]));
        let mut app = app(table);
        // Room for both copies at 800 pixels square and their scratch,
        // not for those and the next ones beside.
        app.pictures_term = 7 << 20;
        typed(&mut app, "example.org/wide");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        let width = |app: &App| fits(app).first().map(|&(_, width, _)| width);
        let first = width(&app).unwrap();
        assert_eq!(fits(&app).len(), 2);
        for (n, wide) in [700, 790, 700, 790].into_iter().enumerate() {
            resize(&mut app, wide);
            pictured(&mut app);
            assert_eq!(fits(&app).len(), 2, "resize {n}");
            assert_eq!(laid(&app).short(), 0, "resize {n}");
            assert_ne!(width(&app), Some(first), "resize {n}");
            // Each copy made at the size it is drawn at.
            for &node in &nodes {
                let copy = laid(&app).fit_copy(node).unwrap();
                let fit = fits(&app).into_iter().find(|f| f.0 == node).unwrap();
                assert_eq!((copy.fitted().width, copy.fitted().height), (fit.1, fit.2));
            }
            assert!(!notes(&mut app).contains("picture"), "resize {n}");
        }
        slots_free(&app);
    }

    /// A `data:` picture longer than td-url's longest URL is known before
    /// it is joined and decoded, with no request.
    #[test]
    fn a_long_data_picture_is_decoded() {
        let mut noise = Vec::new();
        let mut n = 7u32;
        for _ in 0..40 * 40 * 3 {
            n = n.wrapping_mul(1_103_515_245).wrapping_add(12345);
            noise.push((n >> 16) as u8);
        }
        let picture = td_png::encode_rgb8(40, 40, &noise).unwrap();
        let src = base64(&picture);
        assert!(src.len() > 4096, "{}", src.len());
        let markup = format!("<img src=\"  DATA:image/png;base64,{src}\" alt=d>");
        let table = Arc::new(Table::default().page("https://example.org/d", "text/html", &markup));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/d");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app), vec![(nodes[0], 40, 40)]);
        assert_eq!(table.urls(), ["https://example.org/d"]);
    }

    /// A fetched picture holds its slot until the render thread has
    /// decoded it.
    #[test]
    fn a_picture_holds_its_slot_until_it_is_decoded() {
        let a = "https://example.org/a.png";
        let table = Table::default()
            .page("https://example.org/k", "text/html", "<img src=/a.png>")
            .picture(a, &png(3, 3, [1, 1, 1]));
        let (gate, release) = gate(table, &[a]);
        let mut app = app_over(gate.clone());
        typed(&mut app, "example.org/k");
        asked(&mut app, &gate, a);
        let held = hold_render(&app);
        // Fetched; its decoding waits behind the held job.
        release.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        for _ in 0..10 {
            app.poll(0);
        }
        assert_eq!(app.slots.out(), 1);
        assert!(fits(&app).is_empty());
        drop(held);
        pictured(&mut app);
        assert_eq!(fits(&app).len(), 1);
        slots_free(&app);
    }

    /// A picture in the link marked is framed in the selection's colour
    /// over its picture.
    #[test]
    fn a_picture_in_the_marked_link_is_framed() {
        let table = site()
            .page(
                "https://example.org/f",
                "text/html",
                "<body style=margin:0><a href=/b><img src=/a.png></a>",
            )
            .picture("https://example.org/a.png", &png(20, 20, [255, 0, 0]));
        let mut app = app(table);
        typed(&mut app, "example.org/f");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        let (x, y) = picture_point(&app, nodes[0]);
        let corner = (x - 10, y - 10);
        let pixels = window_pixels(&mut app);
        assert_eq!(pixel(&app, &pixels, corner), [0, 0, 255, 255]);
        key(&mut app, "Tab");
        let pixels = window_pixels(&mut app);
        assert_ne!(pixel(&app, &pixels, corner), [0, 0, 255, 255]);
        assert_eq!(pixel(&app, &pixels, (x, y)), [0, 0, 255, 255]);
    }

    /// Pictures that come while a relayout runs are not settled until it
    /// has been taken: a settle would cancel it for their sake and ask
    /// another.
    #[test]
    fn no_settle_cancels_a_running_relayout() {
        let h = "https://example.org/h.png";
        let table = Table::default()
            .page(
                "https://example.org/n",
                "text/html",
                "<img src=/h.png alt=h><p>text",
            )
            .picture(h, &png(4, 4, [1, 1, 1]));
        let (gate, release) = gate(table, &[h]);
        let mut app = app_over(gate.clone());
        app.clock.fixed = Some(1_000);
        typed(&mut app, "example.org/n");
        asked(&mut app, &gate, h);
        relaid(&mut app);
        let held = hold_render(&app);
        // h is fetched and its decoding waits; a relayout is asked.
        release.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        app.input(Input::Resize(surface(700)), &mut Board::default());
        drop(held);
        // Both done on the render thread, neither taken by the window.
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let answered = app
                .current
                .relayout
                .as_ref()
                .unwrap()
                .answer
                .lock()
                .unwrap()
                .is_some();
            if answered && pictures::tests::ready(app.current.pictures.as_ref().unwrap()) > 0 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "not done");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // One poll takes h while the relayout is out, then the relayout:
        // h waits for the next, none asked for it now.
        app.poll(0);
        assert_eq!(
            pictures::tests::came(app.current.pictures.as_ref().unwrap()),
            1
        );
        assert!(app.current.relayout.is_none() && !app.current.again);
        assert!(fits(&app).is_empty());
        app.clock.fixed = Some(1_000 + pictures::PICTURE_SETTLE);
        pictured(&mut app);
        assert_eq!(fits(&app).len(), 1);
        slots_free(&app);
    }

    /// A relayout that steps down to another tree, or is refused into the
    /// static notice, lets the page's pictures go, their fetches told at
    /// once, before the render thread drops them.
    #[test]
    fn a_step_down_or_refusal_lets_the_pictures_go() {
        for refused in [false, true] {
            let h = "https://example.org/h.png";
            let table = Table::default()
                .page(
                    "https://example.org/s",
                    "text/html",
                    "<p>alpha <img src=/h.png> beta",
                )
                .picture(h, &png(4, 4, [1, 1, 1]));
            let (gate, release) = gate(table, &[h]);
            let mut app = app_over(gate.clone());
            typed(&mut app, "example.org/s");
            asked(&mut app, &gate, h);
            let inbox = pictures::tests::inbox(app.current.pictures.as_ref().unwrap());
            let answer_with = if refused {
                Err(Refusal::Limit("memory"))
            } else {
                let going = Arc::new(AtomicBool::new(false));
                let other = app
                    .renderer
                    .document(
                        Url::parse("https://example.org/s").unwrap(),
                        200,
                        Some("text/html"),
                        b"<p>alpha beta".to_vec(),
                        app.want(),
                        &going,
                    )
                    .unwrap();
                let Body::Page(page) = std::mem::replace(&mut { other }.body, Body::Blank) else {
                    panic!("a page");
                };
                Ok(page)
            };
            let held = hold_render(&app);
            let (_, cancel, answer) = app.renderer.relayout_parts(&app.window_budget).unwrap();
            *answer.lock().unwrap() = Some(answer_with);
            app.current.relayout = Some(Relayout {
                answer,
                cancel,
                top: app.anchor(),
                focused: None,
                want: app.want(),
                let_go: refused,
                states: None,
            });
            app.poll(0);
            assert!(app.current.pictures.is_none(), "refused {refused}");
            assert!(pictures::tests::gone(&inbox), "refused {refused}");
            assert_eq!(matches!(app.current.doc.body, Body::Resources), refused);
            drop(held);
            release.send(()).unwrap();
            drop(inbox);
            slots_free(&app);
        }
    }
    /// A page shown on rung 3, its text, starts no pictures: it lays
    /// none; on rung 2 it does.
    #[test]
    fn a_text_rung_page_starts_no_pictures() {
        let table = Table::default().page(
            "https://example.org/r3",
            "text/html",
            "<img src=/a.png><p>text",
        );
        let mut app = app(table);
        typed(&mut app, "example.org/r3");
        for (rung, starts) in [(Rung::Text, false), (Rung::UserAgent, true)] {
            app.let_go_pictures();
            app.current.doc.page_mut().unwrap().rung = rung;
            app.start_pictures();
            assert_eq!(app.current.pictures.is_some(), starts, "{rung:?}");
        }
        app.let_go_pictures();
    }
    /// A navigation started while a relayout that let the layout go
    /// runs leaves it running: the page is laid again, never left paper,
    /// while the navigation is out.
    #[test]
    fn a_navigation_leaves_a_let_go_relayout_running() {
        let next = "https://example.org/next";
        let table = Table::default()
            .page(
                "https://example.org/p",
                "text/html",
                &format!("<p>words shown{}", numbered(400)),
            )
            .page(next, "text/html", "<p>next");
        let (gate, release) = gate(table, &[next]);
        let mut app = app_over(gate.clone());
        typed(&mut app, "example.org/p");
        relaid(&mut app);
        let held = hold_render(&app);
        // Too little room beside the layout shown: the relayout lets it
        // go first.
        let root = app.renderer.budget().try_clone().unwrap();
        let hog = root
            .charge(root.limit() - root.used() - (64 << 10))
            .unwrap();
        app.input(Input::Resize(surface(700)), &mut Board::default());
        drop(hog);
        assert!(app.current.laid().is_none());
        let running = app
            .current
            .relayout
            .as_ref()
            .unwrap()
            .cancel
            .try_clone()
            .unwrap();
        type_address(&mut app, "example.org/next");
        asked(&mut app, &gate, next);
        assert!(!running.load(Ordering::SeqCst));
        assert!(!app.current.relay_after);
        drop(held);
        until(&mut app, "the page was not laid again", |app| {
            app.current.laid().is_some()
        });
        assert!(app.loading.is_some());
        assert_eq!(laid(&app).want.width, app.want().width);
        release.send(()).unwrap();
        settle(&mut app);
        assert_eq!(page_text(&app), "next");
    }

    /// A picture whose copy no room ever holds is laid again once a want
    /// after a resize, not again and again.
    #[test]
    fn a_refit_is_asked_once_a_want() {
        let table = Table::default()
            .page(
                "https://example.org/once",
                "text/html",
                "<body style=margin:0><img src=/a.png style=width:25%>\
                 <img src=/b.png style=width:100%>",
            )
            .picture("https://example.org/a.png", &png(100, 100, [1, 2, 3]))
            .picture("https://example.org/b.png", &png(100, 100, [4, 5, 6]));
        let mut app = app(table);
        // Room for a's copy, never for b's.
        app.pictures_term = 2 << 20;
        typed(&mut app, "example.org/once");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(fits(&app).len(), 1);
        for wide in [700, 760] {
            resize(&mut app, wide);
            pictured(&mut app);
            assert_eq!(fits(&app).len(), 1, "at {wide}");
            assert_eq!(fits(&app)[0].0, nodes[0]);
            assert_eq!(laid(&app).short(), 1);
            assert_eq!(app.current.refit, Some(laid(&app).want));
            assert!(notes(&mut app).ends_with("1 of the page's 2 pictures is not shown"));
        }
        slots_free(&app);
    }

    /// `data:` pictures go to the render thread one at a time.
    #[test]
    fn data_pictures_take_the_lane_one_at_a_time() {
        let picture = png(3, 3, [0, 255, 0]);
        let src = format!("data:image/png;base64,{}", base64(&picture));
        let markup = format!("<img src=\"{src}\"><img src=\"{src}\"><img src=\"{src}\">");
        let table = Table::default().page("https://example.org/d3", "text/html", &markup);
        let mut app = app(table);
        typed(&mut app, "example.org/d3");
        pictured(&mut app);
        assert_eq!(fits(&app).len(), 3);
        // Asked anew with the render thread held: one on the lane.
        app.let_go_pictures();
        let held = hold_render(&app);
        app.start_pictures();
        for _ in 0..5 {
            app.poll(0);
        }
        assert_eq!(
            pictures::tests::asked(app.current.pictures.as_ref().unwrap()),
            1
        );
        drop(held);
        pictured(&mut app);
        assert_eq!(fits(&app).len(), 3);
    }

    /// A JPEG decoded at a reduced scale is laid at its frame's size.
    #[test]
    fn a_reduced_jpeg_is_laid_at_its_frames_size() {
        let table = Table::default()
            .page(
                "https://example.org/wide",
                "text/html",
                "<body style=margin:0><img src=/w.jpg alt=w>",
            )
            .reply(
                "https://example.org/w.jpg",
                200,
                &[("content-type", "image/jpeg")],
                &crate::picture::tests::wide_jpeg(),
            );
        let mut app = app(table);
        typed(&mut app, "example.org/wide");
        pictured(&mut app);
        let node = picture_nodes(&app)[0];
        let r = laid(&app)
            .lines()
            .iter()
            .flat_map(|line| line.replaced.iter())
            .find(|r| r.node.index() == node)
            .map(|r| (r.width, r.height))
            .unwrap();
        assert_eq!(r, (16384.0, 16.0));
        slots_free(&app);
    }

    /// A refused picture's `alt` text is drawn inside its box, inline and
    /// block-level.
    #[test]
    fn alt_text_is_drawn_within_its_box() {
        let table = Table::default().page(
            "https://example.org/alt",
            "text/html",
            "<body style=margin:0><p>top<p><img src=/gone.png width=120 height=40 alt=qq>\
             <img src=/gone.png style=display:block width=200 height=50 alt=zz>",
        );
        let mut app = app(table);
        typed(&mut app, "example.org/alt");
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        let pane = app.pane();
        let frame = app.current.view.frame(&pane);
        let marks = Marks {
            hits: &[],
            selection: None,
            link: None,
            focus: None,
            controls: None,
        };
        let mut scratch = Scratch::new_empty();
        paint::reserve(&mut scratch, app.renderer.budget()).unwrap();
        let (laid_now, measure) =
            measure_of(&app.current.doc, &mut app.current.measure, &app.renderer).unwrap();
        let mut glyphs = Vec::new();
        paint::paint(
            &laid_now,
            measure,
            &frame,
            app.surface.bounds(),
            &marks,
            &mut scratch,
            &mut |draw| {
                if let Primitive::Glyph { x, y, scalar, .. } = draw.primitive {
                    glyphs.push((x, y, scalar));
                }
            },
        );
        drop(laid_now);
        for (node, letter, (width, height)) in
            [(nodes[0], 'q', (120, 40)), (nodes[1], 'z', (200, 50))]
        {
            let (cx, cy) = picture_point(&app, node);
            let (left, top) = (cx - width / 2, cy - height / 2);
            let drawn: Vec<_> = glyphs.iter().filter(|g| g.2 == letter).collect();
            assert_eq!(drawn.len(), 2, "{letter}");
            for &&(x, y, _) in &drawn {
                assert!(x >= left && x < left + width, "{letter} at {x}, box {left}");
                assert!(y >= top && y < top + height, "{letter} at {y}, box {top}");
            }
        }
    }

    pub(super) fn base64(bytes: &[u8]) -> String {
        const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(DIGITS[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// The window over `table`, blocking by the lists of `text`.
    fn blocking_app(table: &Arc<Table>, text: &'static str) -> App {
        let mut app = app_over(table.clone());
        let lists = crate::blocking::tests::given(text);
        app.blocking = Blocking::new(lists, &app.window_budget).unwrap();
        app
    }

    /// A picture a list blocks is never asked: it keeps its placeholder,
    /// counted not shown, and the status row counts it blocked.
    #[test]
    fn a_blocked_picture_is_never_asked_and_keeps_its_placeholder() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/",
                    "text/html",
                    "<p><img src=\"https://ads.example/a.png\" alt=ad> \
                     <img src=\"/b.png\" alt=b>",
                )
                .picture("https://ads.example/a.png", &png(4, 4, [9, 9, 9]))
                .picture("https://example.org/b.png", &png(4, 4, [9, 9, 9])),
        );
        let mut app = blocking_app(&table, "||ads.example^$image\n");
        typed(&mut app, "example.org");
        pictured(&mut app);
        let asked = table.urls();
        assert!(
            !asked.iter().any(|at| at.contains("ads.example")),
            "{asked:?}"
        );
        assert!(asked.iter().any(|at| at == "https://example.org/b.png"));
        assert_eq!(refused(&app, 0), Some(pictures::Why::Failed));
        assert_eq!(refused(&app, 1), None);
        let notes = notes(&mut app);
        assert!(
            notes.contains("1 request blocked; Ctrl+Shift+B lets the site's through"),
            "{notes}"
        );
        assert!(
            notes.contains("1 of the page's 2 pictures is not shown"),
            "{notes}"
        );
    }

    /// A sheet a list blocks is never asked, the page styled without it.
    #[test]
    fn a_blocked_sheet_is_never_asked() {
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/",
                    "text/html",
                    "<link rel=stylesheet href=\"https://ads.example/s.css\">\
                     <link rel=stylesheet href=\"/t.css\"><p>text",
                )
                .sheet("https://ads.example/s.css", "p{color:red}")
                .sheet("https://example.org/t.css", "p{color:blue}"),
        );
        let mut app = blocking_app(&table, "||ads.example^$stylesheet\n");
        typed(&mut app, "example.org");
        let asked = table.urls();
        assert_eq!(
            asked,
            ["https://example.org/", "https://example.org/t.css"],
            "the blocked sheet never asked"
        );
        let notes = notes(&mut app);
        assert!(notes.contains("1 request blocked"), "{notes}");
        assert!(
            notes.contains("1 of the page's style sheets was not applied"),
            "{notes}"
        );
    }

    /// A navigation a list blocks shows td-web's notice, naming the list
    /// and the rule; Ctrl+Shift+B lets the site through for the session
    /// and loads it again, and again turns blocking back on.
    #[test]
    fn a_blocked_navigation_shows_the_notice_and_the_key_lets_it_through() {
        let table = Arc::new(Table::default().page(
            "https://popunder.example/",
            "text/html",
            "<title>P</title><p>the page itself",
        ));
        let mut app = blocking_app(&table, "||popunder.example^$document\n");
        typed(&mut app, "popunder.example");
        assert!(table.urls().is_empty(), "never asked");
        let shown = page_text(&app);
        assert!(
            shown.contains(
                "td-web blocked https://popunder.example/: Test's rule \
                 ||popunder.example^$document matches it."
            ),
            "{shown}"
        );
        assert!(notes(&mut app).contains("1 request blocked"));
        key(&mut app, "C-S-b");
        assert_eq!(
            app.status_text(),
            "blocking off for popunder.example for this session; Ctrl+Shift+B again turns it on"
        );
        settle(&mut app);
        assert_eq!(table.urls(), ["https://popunder.example/"]);
        assert!(page_text(&app).contains("the page itself"));
        let notes_now = notes(&mut app);
        assert!(
            notes_now.contains("blocking off for popunder.example (Ctrl+Shift+B)"),
            "{notes_now}"
        );
        assert!(!notes_now.contains("blocked;"), "{notes_now}");
        key(&mut app, "C-S-b");
        assert_eq!(app.status_text(), "blocking on again for popunder.example");
        settle(&mut app);
        assert_eq!(table.urls().len(), 1, "blocked again, not asked");
        assert!(page_text(&app).contains("td-web blocked"));
    }

    /// An index refused its budget blocks nothing, and the status row
    /// says so.
    #[test]
    fn a_refused_index_is_said_in_the_status_row() {
        let table = Arc::new(site());
        let mut app = app_over(table.clone());
        app.blocking = Blocking::new(crate::blocking::Lists::Refused, &app.window_budget).unwrap();
        typed(&mut app, "example.org");
        let notes = notes(&mut app);
        assert!(
            notes.contains("blocking unavailable: no room for the filter lists' index"),
            "{notes}"
        );
        assert_eq!(table.urls(), ["https://example.org/"]);
    }

    /// With no page there is no site to turn blocking off for.
    #[test]
    fn blocking_needs_a_page() {
        let table = Arc::new(Table::default());
        let mut app = blocking_app(&table, "||ads.example^\n");
        key(&mut app, "C-S-b");
        assert_eq!(
            app.status_text(),
            "no page: blocking is turned off for a page's site"
        );
        assert!(app.loading.is_none());
    }

    // A page's own fonts (DESIGN.md, "Web fonts").

    /// Waits for the page's fonts to come and be laid.
    fn fonted(app: &mut App) {
        until(app, "the fonts did not come", |app| {
            !app.current.fonts.as_ref().is_some_and(Fonts::out)
                && app
                    .current
                    .fonts
                    .as_ref()
                    .is_none_or(|fonts| !fonts.due(u64::MAX))
                && app.current.relayout.is_none()
                && !app.current.again
        });
    }

    /// Each glyph a frame of the window draws in the page, with the
    /// family it is drawn in.
    fn families(app: &mut App) -> Vec<(char, TextFamily)> {
        framed(app)
            .iter()
            .filter_map(|draw| match draw.primitive {
                Primitive::Glyph { scalar, style, .. } if style.family != TextFamily::Cell => {
                    Some((scalar, style.family))
                }
                _ => None,
            })
            .collect()
    }

    const ICONS: &str = "<style>@font-face{font-family:Icons;src:url(/i.woff2) format('woff2'),\
        url(/i.woff) format('woff')}\
        @font-face{font-family:Unused;src:url(/u.ttf)}\
        p{font-family:Icons;margin:0}</style><p>m\u{e000}";

    #[test]
    fn a_pages_own_font_comes_and_its_text_is_drawn_in_it() {
        let font = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
        let table = Arc::new(
            Table::default()
                .page("https://example.org/f", "text/html", ICONS)
                .reply(
                    "https://example.org/i.woff",
                    200,
                    &[("content-type", "font/woff")],
                    &font,
                ),
        );
        let mut app = app_at(Arc::clone(&table), 1);
        typed(&mut app, "example.org/f");
        fonted(&mut app);
        let fonts = laid(&app).fonts().unwrap();
        assert!(fonts.faces().get(0).is_some() && fonts.faces().get(1).is_none());
        assert_eq!(app.current.fonts.as_ref().unwrap().count(), (1, 1));
        // The icon in its font; 'm', which it lacks, in Sans, the page's
        // body family.
        let drawn = families(&mut app);
        assert!(
            drawn.contains(&('\u{e000}', TextFamily::Page(0))),
            "{drawn:?}"
        );
        assert!(drawn.contains(&('m', TextFamily::Sans)), "{drawn:?}");
        // Asked once, public, as a font: the first source td reads, not
        // the WOFF 2.0 one, nor the font no text names.
        let asked: Vec<(String, bool)> = table
            .reach()
            .into_iter()
            .filter(|(url, _)| !url.ends_with("/f"))
            .collect();
        assert_eq!(asked, [("https://example.org/i.woff".to_string(), true)]);
        slots_free(&app);
    }

    /// A selection dragged over a fonted page ends where the page's font
    /// laid its text, before any frame is drawn: the window's measure,
    /// made anew for the new layout, takes the layout's fonts before a
    /// place is found.
    #[test]
    fn a_selection_ends_where_the_pages_font_laid_its_text() {
        let font = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
        let table = Arc::new(
            Table::default()
                .page("https://example.org/f", "text/html", ICONS)
                .reply(
                    "https://example.org/i.woff",
                    200,
                    &[("content-type", "font/woff")],
                    &font,
                ),
        );
        let surface = Surface::new(800, 600, Scale::new(1).unwrap()).unwrap();
        let faces = fonts::tests::prose();
        let mut app = App::new(table.clone(), surface, Some(faces.data().clone())).unwrap();
        app.style_wait = std::time::Duration::from_secs(60);
        typed(&mut app, "example.org/f");
        fonted(&mut app);
        assert!(app.current.measure.is_none(), "no frame since the relayout");
        let pane = app.pane();
        let frame = app.current.view.frame(&pane);
        let (from, to) = {
            let line = &laid(&app).lines()[0];
            let x = line.fragments[0].x;
            // Sans's 'm', 800 units at 16 px, and the icon in its font,
            // 900 units: 27.2 px.
            assert!((line.fragments[0].width - 27.2).abs() < 0.05);
            let y = frame.y + (line.y + line.height / 2.0) as i64;
            (
                (frame.x + (x + 1.0) as i64, y),
                (frame.x + (x + 18.0) as i64, y),
            )
        };
        app.drag_from(from, to);
        // 18 px falls short of the icon's middle (20 px), so the
        // selection ends before it; replayed in Sans, it ends past it.
        let selection = app.current.view.selection.unwrap();
        assert_eq!((selection.anchor.offset, selection.focus.offset), (0, 1));
    }

    /// A relayout refused into the static notice lets the page's fonts
    /// go, the window's measure, which painted in them, among their
    /// holders: the page's budget, the fonts term's parent, gives back
    /// all the term held.
    #[test]
    fn a_refused_relayout_lets_the_pages_fonts_go() {
        let font = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
        let table = Arc::new(
            Table::default()
                .page("https://example.org/f", "text/html", ICONS)
                .reply("https://example.org/i.woff", 200, &[], &font),
        );
        let mut app = app_at(table, 1);
        typed(&mut app, "example.org/f");
        fonted(&mut app);
        assert!(families(&mut app).contains(&('\u{e000}', TextFamily::Page(0))));
        assert!(app
            .current
            .measure
            .as_ref()
            .is_some_and(|measure| measure.fonts().is_some()));
        let page = app.current.doc.page().unwrap().budget.try_clone().unwrap();
        let held = hold_render(&app);
        let (_, cancel, answer) = app.renderer.relayout_parts(&app.window_budget).unwrap();
        *answer.lock().unwrap() = Some(Err(Refusal::Limit("memory")));
        app.current.relayout = Some(Relayout {
            answer,
            cancel,
            top: app.anchor(),
            focused: None,
            want: app.want(),
            let_go: true,
            states: None,
        });
        app.poll(0);
        assert!(matches!(app.current.doc.body, Body::Resources));
        assert!(app.current.measure.is_none() && app.current.fonts.is_none());
        drop(held);
        // Under a kilobyte left of what was charged: none of the fonts'
        // bytes nor the 16 KiB of the measure's coverage.
        until(&mut app, "the page's fonts were held", |_| {
            page.used() < 1024
        });
    }

    /// A font a list blocks as a font is never asked: its text stays in
    /// td's faces, and the status row counts it blocked.
    #[test]
    fn a_blocked_font_is_never_asked() {
        let font = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
        let table = Arc::new(
            Table::default()
                .page("https://example.org/f", "text/html", ICONS)
                .reply("https://example.org/i.woff", 200, &[], &font),
        );
        let mut app = blocking_app(&table, "||example.org/i.woff$font\n");
        typed(&mut app, "example.org/f");
        fonted(&mut app);
        assert!(!table.urls().iter().any(|url| url.ends_with("/i.woff")));
        assert_eq!(
            app.current.fonts.as_ref().unwrap().refused(0),
            Some(fonts::Why::Failed)
        );
        assert!(laid(&app).fonts().is_none());
        let notes = notes(&mut app);
        assert!(
            notes.contains("1 request blocked; Ctrl+Shift+B lets the site's through"),
            "{notes}"
        );
    }

    /// A frame's canvas recording whether the last page fonts it was
    /// given held a font.
    struct Given(Option<bool>);
    impl Canvas for Given {
        fn draw(&mut self, _: Draw) {}
        fn image(&mut self, _: Rect, _: Rect, _: u64, _: &Fitted, _: usize) {}
        fn set_page(&mut self, page: &PageFaces) {
            self.0 = Some(page.get(0).is_some());
        }
    }

    /// A frame drawing no layout, here a picture shown after the page,
    /// gives the raster no fonts, so the window's faces let the page's
    /// go (DESIGN.md, "Memory").
    #[test]
    fn a_frame_drawing_no_layout_lets_the_pages_fonts_go() {
        let font = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
        let table = Arc::new(
            Table::default()
                .page("https://example.org/f", "text/html", ICONS)
                .reply("https://example.org/i.woff", 200, &[], &font)
                .reply(
                    "https://example.org/g.gif",
                    200,
                    &[("content-type", "image/gif")],
                    crate::picture::tests::GIF,
                ),
        );
        let mut app = app_at(table, 1);
        let given = |app: &mut App| {
            let mut given = Given(None);
            let surface = app.surface;
            app.frame(surface, &mut given);
            given.0
        };
        typed(&mut app, "example.org/f");
        fonted(&mut app);
        assert_eq!(given(&mut app), Some(true));
        typed(&mut app, "example.org/g.gif");
        assert!(matches!(app.current.doc.body, Body::Picture(_)));
        assert_eq!(given(&mut app), Some(false), "the page's fonts let go");
    }

    #[test]
    fn a_fonts_url_is_joined_against_its_sheets_and_a_font_not_read_is_skipped() {
        let otto = {
            let mut font = fonts::tests::ttf(&['m'], 600);
            font[0..4].copy_from_slice(b"OTTO");
            font
        };
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/g",
                    "text/html",
                    "<link rel=stylesheet href=/css/s.css><p>mq",
                )
                .sheet(
                    "https://example.org/css/s.css",
                    "@font-face{font-family:Body;src:url(b.ttf)}p{font-family:Body}",
                )
                .reply("https://example.org/css/b.ttf", 200, &[], &otto),
        );
        let mut app = app_at(Arc::clone(&table), 1);
        typed(&mut app, "example.org/g");
        fonted(&mut app);
        assert!(table
            .urls()
            .contains(&"https://example.org/css/b.ttf".to_string()));
        let fonts = app.current.fonts.as_ref().unwrap();
        assert_eq!(fonts.refused(0), Some(fonts::Why::Unsupported));
        assert_eq!(fonts.count(), (0, 1));
        assert!(laid(&app).fonts().is_none());
        assert!(families(&mut app)
            .iter()
            .all(|(_, family)| *family == TextFamily::Sans));
        slots_free(&app);
    }

    /// A font a redirected sheet names is joined against the URL the
    /// sheet answered from, as CSS Values 4 resolves a sheet's URLs
    /// against its response URL, and as its background pictures' are.
    #[test]
    fn a_redirected_sheets_font_is_joined_against_where_it_answered() {
        let font = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/r",
                    "text/html",
                    "<link rel=stylesheet href=/old/s.css><p>\u{e000}",
                )
                .redirect("https://example.org/old/s.css", "/new/s.css")
                .sheet(
                    "https://example.org/new/s.css",
                    "@font-face{font-family:Icons;src:url(i.woff)}p{font-family:Icons}",
                )
                .reply(
                    "https://example.org/new/i.woff",
                    200,
                    &[("content-type", "font/woff")],
                    &font,
                ),
        );
        let mut app = app_at(Arc::clone(&table), 1);
        typed(&mut app, "example.org/r");
        fonted(&mut app);
        let asked = table.urls();
        assert!(
            asked.contains(&"https://example.org/new/i.woff".to_string()),
            "{asked:?}"
        );
        assert!(
            !asked.contains(&"https://example.org/old/i.woff".to_string()),
            "{asked:?}"
        );
        assert!(laid(&app).fonts().is_some());
        slots_free(&app);
    }

    /// The `cookie` headers a font at `font` was asked with, the page
    /// `https://example.org/` setting a Strict and a Lax cookie and
    /// linking `sheet`, `table` answering the rest.
    fn font_cookies(table: Table, sheet: &str, font: &str) -> Vec<String> {
        let page = format!("<link rel=stylesheet href=\"{sheet}\"><p>\u{e000}");
        let woff = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
        let table = Arc::new(
            table
                .reply(
                    "https://example.org/",
                    200,
                    &[
                        ("content-type", "text/html"),
                        ("set-cookie", "s=1; SameSite=Strict"),
                        ("set-cookie", "l=1"),
                    ],
                    page.as_bytes(),
                )
                .reply(font, 200, &[("content-type", "font/woff")], &woff),
        );
        let mut app = app_at(Arc::clone(&table), 1);
        typed(&mut app, "example.org/");
        fonted(&mut app);
        assert!(laid(&app).fonts().is_some(), "{:?}", table.urls());
        slots_free(&app);
        table
            .sent()
            .into_iter()
            .filter(|(url, _)| url == font)
            .map(|(_, cookie)| cookie)
            .collect()
    }

    const ICON_FACE: &str = "p{font-family:Icons}@font-face{font-family:Icons;src:url";

    /// A font the page's own sheet names on its site sends the page's
    /// cookies, Strict ones too.
    #[test]
    fn a_font_of_the_pages_own_sheet_has_its_cookies() {
        let table = Table::default().sheet(
            "https://example.org/s.css",
            &format!("{ICON_FACE}(i.woff)}}"),
        );
        let sent = font_cookies(table, "/s.css", "https://example.org/i.woff");
        assert_eq!(sent, ["s=1; l=1"]);
    }

    /// A font on the page's site that another site's sheet names sends
    /// none of the page's cookies: the sheet is foreign (DESIGN.md §6,
    /// "Cookies").
    #[test]
    fn a_font_another_sites_sheet_names_has_no_cookie() {
        let table = Table::default().sheet(
            "https://cdn.example/s.css",
            &format!("{ICON_FACE}(https://example.org/i.woff)}}"),
        );
        let sent = font_cookies(
            table,
            "https://cdn.example/s.css",
            "https://example.org/i.woff",
        );
        assert_eq!(sent, [""]);
    }

    /// Another site's sheet redirected to the page's site stays foreign,
    /// as its own fetch sends no cookie past the hop: a font it names
    /// there sends none either.
    #[test]
    fn a_font_of_another_sites_sheet_redirected_home_has_no_cookie() {
        let table = Table::default()
            .redirect("https://cdn.example/s.css", "https://example.org/s.css")
            .sheet(
                "https://example.org/s.css",
                &format!("{ICON_FACE}(i.woff)}}"),
            );
        let sent = font_cookies(
            table,
            "https://cdn.example/s.css",
            "https://example.org/i.woff",
        );
        assert_eq!(sent, [""]);
    }

    /// A `data:` sheet another site's sheet imports is foreign as its
    /// importer is: a font it names on the page's site sends no cookie.
    #[test]
    fn a_font_of_a_data_sheet_another_site_imports_has_no_cookie() {
        let table = Table::default().sheet(
            "https://cdn.example/s.css",
            &format!("@import 'data:text/css,{ICON_FACE}(https://example.org/i.woff)}}';"),
        );
        let sent = font_cookies(
            table,
            "https://cdn.example/s.css",
            "https://example.org/i.woff",
        );
        assert_eq!(sent, [""]);
    }

    /// A source that fails, or is a font td does not draw, gives way to
    /// the next, as CSS Fonts 4 takes the first that loads.
    #[test]
    fn a_font_comes_from_the_first_of_its_sources_that_loads() {
        let font = fonts::tests::ttf(&['\u{e000}'], 900);
        let mut cff = font.clone();
        cff[0..4].copy_from_slice(b"OTTO");
        let table = Arc::new(
            Table::default()
                .page(
                    "https://example.org/s",
                    "text/html",
                    "<style>@font-face{font-family:Icons;src:url(/a.woff2),\
                     url(/gone.ttf),url(/c.otf),url(/d.ttf),url(/e.ttf)}\
                     p{font-family:Icons}</style><p>\u{e000}",
                )
                .reply("https://example.org/a.woff2", 200, &[], b"wOF2 and more")
                .reply("https://example.org/gone.ttf", 404, &[], b"")
                .reply("https://example.org/c.otf", 200, &[], &cff)
                .reply("https://example.org/d.ttf", 200, &[], &font)
                .reply("https://example.org/e.ttf", 200, &[], &font),
        );
        let mut app = app_at(Arc::clone(&table), 1);
        typed(&mut app, "example.org/s");
        fonted(&mut app);
        assert!(laid(&app).fonts().is_some());
        assert_eq!(app.current.fonts.as_ref().unwrap().count(), (1, 1));
        let asked: Vec<String> = table
            .urls()
            .into_iter()
            .filter(|url| !url.ends_with("/s"))
            .collect();
        assert_eq!(
            asked,
            [
                "https://example.org/a.woff2",
                "https://example.org/gone.ttf",
                "https://example.org/c.otf",
                "https://example.org/d.ttf",
            ],
            "each in turn, none past the one that loads"
        );
        slots_free(&app);
    }

    #[test]
    fn a_page_naming_no_font_its_text_uses_asks_for_none() {
        let table = Arc::new(Table::default().page(
            "https://example.org/n",
            "text/html",
            "<style>@font-face{font-family:Icons;src:url(/i.woff)}</style><p>text",
        ));
        let mut app = app_at(Arc::clone(&table), 1);
        typed(&mut app, "example.org/n");
        fonted(&mut app);
        assert!(app.current.fonts.is_none());
        assert_eq!(table.urls(), ["https://example.org/n"]);
    }

    #[test]
    fn a_failed_font_leaves_the_page_in_tds_faces_and_escape_stops_those_out() {
        let table = Arc::new(Table::default().page("https://example.org/f", "text/html", ICONS));
        let mut app = app_at(Arc::clone(&table), 1);
        typed(&mut app, "example.org/f");
        fonted(&mut app);
        let fonts = app.current.fonts.as_ref().unwrap();
        assert_eq!(fonts.refused(0), Some(fonts::Why::Failed));
        assert!(laid(&app).fonts().is_none());
        // A font still to come is stopped by Escape, and says so.
        let font = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
        let slow = Arc::new(
            Table::default()
                .page("https://example.org/f", "text/html", ICONS)
                .reply("https://example.org/i.woff", 200, &[], &font),
        );
        let mut app = app_at(slow, 1);
        app.picture_slots = 0;
        typed(&mut app, "example.org/f");
        until(&mut app, "the fonts were not wanted", |app| {
            app.current.fonts.is_some()
        });
        assert!(app.current.fonts.as_ref().unwrap().out());
        assert!(app.stop());
        assert_eq!(app.status_text(), "fonts stopped");
        let fonts = app.current.fonts.as_ref().unwrap();
        assert_eq!(fonts.refused(0), Some(fonts::Why::Stopped));
        assert!(!fonts.out());
    }
}
