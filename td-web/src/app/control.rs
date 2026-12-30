//! The window through td-ui's driven seam (td-ui/DESIGN.md, "The
//! semantic seam"; DESIGN.md §8, "Driving"): the window's own key and
//! pointer paths, its facts as tab-separated fields, and what it shows as
//! a composition, one paint of it recorded and replayed, so an agent or a
//! test operates the window it would see.

use std::cell::RefCell;

use td_alloc::{Budget, BudgetVec};
use td_ui::control::{self, Error, ErrorCode};
use td_ui::driven::{Binding, Controller, Input, Outcome, PointerPhase, StateReply, StateWriter};
use td_ui::picture::Fitted;
use td_ui::raster::{Composition, Draw, Primitive, Rect, Scale, Surface};
use td_ui::window::{self, Flow, Handler, NoClipboard};

use super::{App, Canvas, Focus, PictureFit, PAGE_PICTURE};
use crate::document::Body;
use td_page::paint::MAX_PAINT;

/// The most draws one recorded frame holds: the page's `MAX_PAINT` and
/// the address and status rows', each a glyph a cell at most.
pub const MAX_RECORDED: usize = MAX_PAINT + 65_536;
/// A recording's first capacity, doubled as it fills.
const FIRST_RECORDED: usize = 4_096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    Protocol,
    Limit,
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        match error {
            Error::Protocol => Self::Protocol,
            Error::Limit => Self::Limit,
        }
    }
}

impl ErrorCode for Refusal {
    fn code(&self) -> &'static str {
        match self {
            Self::Protocol => "protocol",
            Self::Limit => "limit",
        }
    }
}

/// The window's actions, each delivered as its chord through the key path
/// but `open`, which goes to an address as the address row's `Return`
/// does. A chord means what it means where the focus is (DESIGN.md §8).
pub const BINDINGS: &[Binding] = &[
    Binding {
        name: "open",
        chord: None,
        arguments: "HEX_ADDRESS",
        help: "Go to an address, as the address row's Return takes it: a text with no scheme is taken as https.",
    },
    Binding {
        name: "address",
        chord: Some("C-l"),
        arguments: "",
        help: "Focus the address row, its text selected; type it as keys, Return goes, Escape returns to the page.",
    },
    Binding {
        name: "back",
        chord: Some("M-Left"),
        arguments: "",
        help: "Go back a page in the history.",
    },
    Binding {
        name: "forward",
        chord: Some("M-Right"),
        arguments: "",
        help: "Go forward a page in the history.",
    },
    Binding {
        name: "reload",
        chord: Some("C-r"),
        arguments: "",
        help: "Fetch the page again.",
    },
    Binding {
        name: "stop",
        chord: Some("Escape"),
        arguments: "",
        help: "Stop a slow script when warned. On the page, stop a script task, loading, pending scripts or pictures, or a save before publication, else clear the focused link, find's marks and the selection.",
    },
    Binding {
        name: "next-link",
        chord: Some("Tab"),
        arguments: "",
        help: "On the page: focus the next link, clearing the selection.",
    },
    Binding {
        name: "previous-link",
        chord: Some("S-Tab"),
        arguments: "",
        help: "On the page: focus the previous link, clearing the selection.",
    },
    Binding {
        name: "follow",
        chord: Some("Return"),
        arguments: "",
        help: "On the page: follow the focused link, press a focused submit button, or submit the form of a focused text field. In the address row: go to its text.",
    },
    Binding {
        name: "find",
        chord: Some("C-f"),
        arguments: "",
        help: "Find in the page: type the query as keys, each match found as it is typed and the current one selected; Return and S-Return step, Escape returns to the page.",
    },
    Binding {
        name: "encoding",
        chord: Some("C-S-e"),
        arguments: "",
        help: "Choose the encoding the page is decoded in: type a label as keys (utf-8, shift_jis, big5 and so on), Return fetches the page again in it, an empty one returns it to the page's own; Escape returns to the page.",
    },
    Binding {
        name: "page-down",
        chord: Some("PageDown"),
        arguments: "",
        help: "On the page: scroll down a pane.",
    },
    Binding {
        name: "page-up",
        chord: Some("PageUp"),
        arguments: "",
        help: "On the page: scroll up a pane.",
    },
    Binding {
        name: "top",
        chord: Some("Home"),
        arguments: "",
        help: "On the page: scroll to the top.",
    },
    Binding {
        name: "bottom",
        chord: Some("End"),
        arguments: "",
        help: "On the page: scroll to the bottom.",
    },
    Binding {
        name: "select-all",
        chord: Some("C-a"),
        arguments: "",
        help: "On the page: select the page.",
    },
    Binding {
        name: "copy",
        chord: Some("C-c"),
        arguments: "",
        help: "Copy the selection, else the focused link's address, else the page's; the seam has no clipboard, so the status row says the copy was refused.",
    },
    Binding {
        name: "save",
        chord: Some("C-s"),
        arguments: "",
        help: "Save the document into the Downloads the human granted td-web.",
    },
    Binding {
        name: "source",
        chord: Some("C-u"),
        arguments: "",
        help: "Show the page's source as text in a new tab, as the page holds it, nothing fetched; where it holds none, the status row says why.",
    },
    Binding {
        name: "reader",
        chord: Some("C-M-r"),
        arguments: "",
        help: "Show the page's main text alone in its place, made from the page shown with nothing fetched, or the page again as it was left.",
    },
    Binding {
        name: "forget-cookies",
        chord: Some("C-S-Delete"),
        arguments: "",
        help: "Forget cookies and Web Storage. The status row shows how many cookies were forgotten.",
    },
    Binding {
        name: "history",
        chord: Some("C-h"),
        arguments: "",
        help: "Show the history page: the pages visited, the latest first, each a link.",
    },
    Binding {
        name: "bookmark",
        chord: Some("C-d"),
        arguments: "",
        help: "Keep the page shown as a bookmark, or let its bookmark go.",
    },
    Binding {
        name: "file-bookmark",
        chord: Some("C-S-d"),
        arguments: "",
        help: "The folder row for the page shown's bookmark, made first if there is none.",
    },
    Binding {
        name: "bookmarks",
        chord: Some("C-S-o"),
        arguments: "",
        help: "Show the bookmarks page: the bookmarks by folder, each a link.",
    },
    Binding {
        name: "import-bookmarks",
        chord: Some("C-S-i"),
        arguments: "",
        help: "Choose a Netscape bookmarks file in td-portal's file chooser and import its bookmarks.",
    },
    Binding {
        name: "export-bookmarks",
        chord: Some("C-S-x"),
        arguments: "",
        help: "Export the bookmarks as a Netscape bookmarks file into the Downloads the human granted td-web.",
    },
    Binding {
        name: "forget-history",
        chord: Some("C-S-Backspace"),
        arguments: "",
        help: "Forget the whole history the profile keeps; the status row says how many pages.",
    },
    Binding {
        name: "private",
        chord: Some("C-S-p"),
        arguments: "",
        help: "Make the window private, with no history and a jar of its own, or not; either lets the back and forward steps go.",
    },
    Binding {
        name: "blocking",
        chord: Some("C-S-b"),
        arguments: "",
        help: "Turn ad and tracker blocking off for the page's site for this session, or on again, and load the page again.",
    },
    Binding {
        name: "site-script",
        chord: Some("C-S-j"),
        arguments: "",
        help: "Toggle JavaScript for this site and reload unless started with --no-script.",
    },
    Binding {
        name: "body-face",
        chord: Some("F8"),
        arguments: "",
        help: "Body text in Noto Sans or Noto Serif, for this run.",
    },
    Binding {
        name: "page-styles",
        chord: Some("F9"),
        arguments: "",
        help: "The page without its own styles, or with them.",
    },
    Binding {
        name: "new-tab",
        chord: Some("C-t"),
        arguments: "",
        help: "Open a new tab with no page and show it, the address row focused.",
    },
    Binding {
        name: "next-tab",
        chord: Some("C-Tab"),
        arguments: "",
        help: "Show the next tab, round from the last to the first; the tab left keeps its history and place, and its page while there is room.",
    },
    Binding {
        name: "previous-tab",
        chord: Some("C-S-Tab"),
        arguments: "",
        help: "Show the previous tab, round from the first to the last.",
    },
    Binding {
        name: "close-tab",
        chord: Some("C-w"),
        arguments: "",
        help: "Close the tab shown, kept to open again; with the last tab, the window.",
    },
    Binding {
        name: "reopen-tab",
        chord: Some("C-S-t"),
        arguments: "",
        help: "Open the last tab closed again, in its place, and show it.",
    },
    Binding {
        name: "close",
        chord: Some("C-q"),
        arguments: "",
        help: "Close the window.",
    },
];

/// The window as the seam drives it. A copy has no press to be offered
/// at, so the seam's inputs reach the clipboard as no clipboard.
pub struct Remote<'a> {
    /// Borrowed mutably by `compose` alone, to record a paint, and only
    /// while no other borrow is out.
    app: RefCell<&'a mut App>,
}

impl<'a> Remote<'a> {
    pub fn new(app: &'a mut App) -> Self {
        Self {
            app: RefCell::new(app),
        }
    }

    /// `input` through the window's own path. The key list is opened
    /// from the live keyboard and pointer only (td-ui/DESIGN.md, "Key
    /// list"), so a `?` from the seam leaves its edge as it was.
    fn deliver(&mut self, input: window::Input<'_>) -> Outcome {
        let app = self.app.get_mut();
        let was = std::mem::replace(&mut app.redraw, false);
        let keys = app.show_keys;
        // What the seam delivers is not the person's key: `Ctrl+O`, which
        // starts a program, refuses it (td-web/DESIGN.md §5, "Opening a
        // PDF").
        app.driven = true;
        let flow = app.input(input, &mut NoClipboard);
        app.driven = false;
        app.show_keys = keys;
        outcome(app, was, flow)
    }

    /// Where the pointer is with no button held, or that a button is
    /// held, as the window tells its handler after each pointer event.
    fn moved(&mut self, at: Option<(u32, u32)>) -> Outcome {
        let app = self.app.get_mut();
        let was = std::mem::replace(&mut app.redraw, false);
        app.motion(at.map(|(x, y)| (i64::from(x), i64::from(y))));
        let flow = app.flow();
        outcome(app, was, flow)
    }
}

/// Two dispatches' outcomes as one: `quit` over `changed` over `ignored`.
fn either(a: Outcome, b: Outcome) -> Outcome {
    match (a, b) {
        (Outcome::Quit, _) | (_, Outcome::Quit) => Outcome::Quit,
        (Outcome::Changed, _) | (_, Outcome::Changed) => Outcome::Changed,
        _ => Outcome::Ignored,
    }
}

/// What a dispatch did: the window asked to paint again, or to close.
fn outcome(app: &mut App, was: bool, flow: Flow) -> Outcome {
    let changed = app.redraw;
    app.redraw |= was;
    match flow {
        Flow::Quit => Outcome::Quit,
        _ if changed => Outcome::Changed,
        _ => Outcome::Ignored,
    }
}

impl Controller for Remote<'_> {
    type Error = Refusal;

    fn bindings(&self) -> &'static [Binding] {
        BINDINGS
    }

    fn action(&mut self, name: &str, arguments: &[&str]) -> Result<Outcome, Refusal> {
        if name == "open" {
            let [address] = arguments else {
                return Err(Refusal::Protocol);
            };
            let bytes = control::unhex(address)?;
            let address = std::str::from_utf8(&bytes).map_err(|_| Refusal::Protocol)?;
            let app = self.app.get_mut();
            let was = std::mem::replace(&mut app.redraw, false);
            app.message = None;
            app.open(address);
            app.redraw = true;
            let flow = app.flow();
            return Ok(outcome(app, was, flow));
        }
        if !arguments.is_empty() {
            return Err(Refusal::Protocol);
        }
        let chord = BINDINGS
            .iter()
            .find(|binding| binding.name == name)
            .and_then(|binding| binding.chord)
            .ok_or(Refusal::Protocol)?;
        Ok(self.deliver(window::Input::Key {
            chord,
            repeat: false,
        }))
    }

    fn input(&mut self, input: Input<'_>) -> Result<Outcome, Refusal> {
        let pointer = |phase, x: u32, y: u32| window::Input::Pointer {
            phase,
            x: i64::from(x),
            y: i64::from(y),
            extend: false,
            follow: false,
        };
        Ok(match input {
            Input::Key { chord } => self.deliver(window::Input::Key {
                chord,
                repeat: false,
            }),
            // As td-ui's window: a press holds the button and tells the
            // handler the pointer is no longer hovering; a move while it
            // is held is the drag's, else where the pointer is; a release
            // lets it go and tells where the pointer is. A press while
            // one is held, and a release with none, the window drops.
            Input::Pointer {
                phase: PointerPhase::Press,
                ..
            } if self.app.get_mut().driven_press => Outcome::Ignored,
            Input::Pointer {
                phase: PointerPhase::Release,
                ..
            } if !self.app.get_mut().driven_press => Outcome::Ignored,
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
            } => {
                self.app.get_mut().driven_press = true;
                let pressed = self.deliver(pointer(window::PointerPhase::Press, x, y));
                either(pressed, self.moved(None))
            }
            Input::Pointer {
                phase: PointerPhase::Move,
                x,
                y,
            } => {
                if self.app.get_mut().driven_press {
                    self.deliver(pointer(window::PointerPhase::Move, x, y))
                } else {
                    self.moved(Some((x, y)))
                }
            }
            Input::Pointer {
                phase: PointerPhase::Release,
                x,
                y,
            } => {
                self.app.get_mut().driven_press = false;
                let released = self.deliver(pointer(window::PointerPhase::Release, x, y));
                either(released, self.moved(Some((x, y))))
            }
            Input::Wheel { rows, columns } => self.deliver(window::Input::Wheel {
                rows: rows as isize,
                columns: columns as isize,
            }),
            Input::Resize {
                width,
                height,
                scale,
            } => {
                let scale = Scale::new(scale).map_err(|_| Refusal::Protocol)?;
                let surface = Surface::new(width, height, scale).map_err(|_| Refusal::Limit)?;
                self.deliver(window::Input::Resize(surface))
            }
            Input::Focus(focused) => self.deliver(window::Input::Focus(focused)),
            Input::Tick(now) => {
                let app = self.app.get_mut();
                let was = std::mem::replace(&mut app.redraw, false);
                let flow = app.poll(now);
                outcome(app, was, flow)
            }
            // No hints to show: the roles held are nothing to it.
            Input::Held(_) => Outcome::Ignored,
        })
    }

    fn state(&self, reply: StateReply<'_>) -> Result<(), Refusal> {
        let app = self.app.try_borrow().map_err(|_| Refusal::Limit)?;
        let budget = &app.window_budget;
        reply
            .stream_in(budget, |out| facts(&app, budget, out))
            .map_err(Into::into)
    }

    fn compose<R>(&self, view: impl FnOnce(&dyn Composition) -> R) -> Result<R, Refusal> {
        self.compose_with_reservations(|_, scene| view(scene))
    }

    fn compose_with_reservations<R>(
        &self,
        view: impl FnOnce(&dyn td_alloc::Reservations, &dyn Composition) -> R,
    ) -> Result<R, Refusal> {
        let draws = {
            let mut app = self.app.try_borrow_mut().map_err(|_| Refusal::Limit)?;
            let mut recording = Recording::new(app.renderer.budget())?;
            let surface = app.surface;
            app.frame(surface, &mut recording);
            recording.finish()?
        };
        let app = self.app.try_borrow().map_err(|_| Refusal::Limit)?;
        Ok(view(
            app.renderer.budget(),
            &Recorded {
                app: &app,
                draws: &draws,
            },
        ))
    }
}

/// `state`'s body: `KEY=VALUE` fields, a tab between, a value's tabs,
/// line ends and other controls each a space.
fn facts(app: &App, budget: &Budget, out: &mut StateWriter<'_>) -> control::Result<()> {
    use control::TextField::Controls;
    let doc = &app.current.doc;
    match &doc.url {
        Some(url) => write!(
            out,
            "url={}{}",
            Controls(url.origin()),
            Controls(url.path_and_query())
        )?,
        None => write!(out, "url=none")?,
    }
    let focus = match app.focus {
        Focus::Address => "address",
        Focus::Page => "page",
        Focus::Find => "find",
        Focus::Encoding => "encoding",
        Focus::Folder => "folder",
    };
    let loading = match &app.loading {
        Some(loading) if loading.styling => "styles",
        Some(_) => "page",
        None if app.current.pictures.as_ref().is_some_and(|p| p.busy()) => "pictures",
        None => "none",
    };
    let body = match &doc.body {
        Body::Blank => "blank",
        Body::Page(_) => "page",
        Body::Picture(_) => "picture",
        Body::Resources => "refused",
    };
    write!(
        out,
        "\ttitle={}\tfocus={focus}\taddress={}\tloading={loading}\tbody={body}\
         \tstatus={}\tback={}\tforward={}\ttabs={}\ttab={}\treader={}",
        Controls(&app.title),
        Controls(app.address.text()),
        doc.status,
        app.back.len(),
        app.forward.len(),
        app.tabs.len(),
        app.tabs.active() + 1,
        u8::from(app.reading.is_some())
    )?;
    let view = &app.current.view;
    let shown = |link: Option<usize>| {
        link.and_then(|link| app.try_link_shown(link))
            .transpose()
            .map_err(|_| Error::Limit)
    };
    match shown(view.focus)? {
        Some(address) => write!(out, "\tlink={}", Controls(address))?,
        None => write!(out, "\tlink=none")?,
    }
    match shown(app.hover)? {
        Some(address) => write!(out, "\thover={}", Controls(address))?,
        None => write!(out, "\thover=none")?,
    }
    let selection = view.selection.and_then(|s| s.range()).is_some();
    write!(
        out,
        "\tselection={}\tquery={}\tmatches={}\tencoding={}\tstyles={}\tface={}\tsaving={}",
        if selection { "some" } else { "none" },
        Controls(app.query.text()),
        view.hits().len(),
        Controls(app.encodings.text()),
        if app.current.styles { "page" } else { "none" },
        if app.serif { "serif" } else { "sans" },
        u8::from(app.saving.is_some())
    )?;
    match &app.profile {
        Ok(profile) => write!(out, "\tprofile=kept {}", profile.bytes())?,
        Err(unkept) => write!(out, "\tprofile={}", Controls(unkept))?,
    }
    write!(out, "\tprivate={}", u8::from(app.private))?;
    let line = app
        .try_status_text(budget, usize::MAX)
        .map_err(|_| Error::Limit)?;
    write!(out, "\tline={}", Controls(line))
}

/// One paint of the window, its draws kept in order in storage charged
/// to the window's root, at most `MAX_RECORDED`.
struct Recording {
    draws: BudgetVec<Draw>,
    refused: bool,
}

impl Recording {
    fn new(budget: &Budget) -> Result<Self, Refusal> {
        let draws = td_alloc::BudgetVec::with_capacity(budget, FIRST_RECORDED)
            .map_err(|_| Refusal::Limit)?;
        Ok(Self {
            draws,
            refused: false,
        })
    }

    fn keep(&mut self, draw: Draw) {
        if self.refused {
            return;
        }
        let draws = &mut self.draws;
        if draws.len() == draws.capacity() {
            let target = draws.capacity().saturating_mul(2).min(MAX_RECORDED);
            let grown = (target > draws.capacity())
                .then(|| td_alloc::BudgetVec::with_capacity(draws.budget(), target).ok())
                .flatten();
            let Some(mut grown) = grown else {
                self.refused = true;
                return;
            };
            for &kept in draws.iter() {
                if grown.push_within_capacity(kept).is_err() {
                    self.refused = true;
                    return;
                }
            }
            *draws = grown;
        }
        if draws.push_within_capacity(draw).is_err() {
            self.refused = true;
        }
    }

    /// The draws, or `limit` where one could not be kept.
    fn finish(self) -> Result<BudgetVec<Draw>, Refusal> {
        if self.refused {
            Err(Refusal::Limit)
        } else {
            Ok(self.draws)
        }
    }
}

impl Canvas for Recording {
    fn draw(&mut self, draw: Draw) {
        self.keep(draw);
    }
    /// Replay resolves the id against the same layout that supplied the draw.
    fn image(&mut self, clip: Rect, rect: Rect, id: u64, _: &Fitted, _: usize) {
        self.keep(Draw {
            clip,
            primitive: Primitive::Image { id, rect },
        });
    }
}

/// A recorded paint replayed within a damage, its pictures the window's.
struct Recorded<'r> {
    app: &'r App,
    draws: &'r [Draw],
}

impl Composition for Recorded<'_> {
    fn surface(&self) -> Surface {
        self.app.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        for draw in self.draws {
            if let Some(clip) = draw.clip.intersection(damage) {
                sink(Draw { clip, ..*draw });
            }
        }
    }

    fn picture(&self, id: u64, with: &mut dyn FnMut(&Fitted)) {
        self.picture_scaled(id, &mut |fitted, _| with(fitted));
    }

    fn picture_scaled(&self, id: u64, with: &mut dyn FnMut(&Fitted, usize)) {
        if id == PAGE_PICTURE {
            if let PictureFit::Ready(fitted) = &self.app.current.fitted {
                with(fitted, 1);
            }
        } else if id >= super::FIRST_TAB_ICON {
            let index = (id - super::FIRST_TAB_ICON) as usize;
            if let Some(icon) = self.app.tab_icon(index) {
                with(icon, self.app.surface.scale.value());
            }
        } else if let Some((fitted, factor)) =
            self.app.current.laid().and_then(|laid| laid.fitted_by(id))
        {
            with(fitted, factor);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;
    use crate::app::tests::{app, base64, pictured, png, settle, site};
    use crate::fetch::tests::Table;
    use td_ui::driven;

    fn ask(app: &mut App, line: &str) -> String {
        driven::request(&mut Remote::new(app), line.as_bytes())
    }

    /// The body of an `ok` reply.
    fn body(reply: &str) -> &str {
        let mut fields = reply.splitn(4, '\t');
        assert_eq!(fields.nth(2), Some("ok"), "{reply}");
        fields.next().unwrap_or("")
    }

    fn open(app: &mut App, address: &str) {
        let line = format!("1\t1\taction\topen\t{}", control::hex(address.as_bytes()));
        assert_eq!(body(&ask(app, &line)), "changed");
        settle(app);
    }

    /// The window read back as text, a line a row.
    fn text(app: &mut App) -> Vec<String> {
        let reply = ask(app, "1\t2\ttext");
        let hex = body(&reply).rsplit('\t').next().unwrap();
        let bytes = control::unhex(hex).unwrap();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn state(app: &mut App) -> Vec<String> {
        let reply = ask(app, "1\t3\tstate");
        body(&reply).split('\t').map(str::to_string).collect()
    }

    fn has(facts: &[String], fact: &str) -> bool {
        facts.iter().any(|f| f == fact)
    }

    #[test]
    fn text_request_reports_the_page_in_the_current_window() {
        let mut app = app(site());
        open(&mut app, "https://example.org/a");
        let request = "1\t2\ttext";
        let reply = ask(&mut app, request);
        assert!(body(&reply).contains(&control::hex(b"page a")));
    }

    #[test]
    fn a_recorded_frame_can_refuse_text_readback_on_the_wire() {
        let request = "1\t2\ttext";
        let mut reference = app(site());
        let surface = reference.surface;
        let expected = ask(&mut reference, request);
        let mut refused_after_recording = false;
        for attempts in 0..128 {
            let build = || {
                let root = crate::memory::root(attempts).ok()?;
                let renderer = crate::document::Renderer::with_budget(&root, None).ok()?;
                App::with_renderer(std::sync::Arc::new(site()), surface, renderer).ok()
            };
            let Some(mut probe) = build() else { continue };
            let recorded = Remote::new(&mut probe).compose(|_| ()).is_ok();
            let mut window = build().unwrap();
            let reply = ask(&mut window, request);
            if reply == expected {
                assert!(refused_after_recording);
                return;
            }
            assert_eq!(reply, "1\t2\terror\tlimit\t6c696d6974");
            refused_after_recording |= recorded;
        }
        panic!("the text request never succeeded");
    }

    #[test]
    fn the_action_table_holds_to_the_grammar() {
        driven::check(BINDINGS).unwrap();
        let help = driven::help(BINDINGS).to_string();
        for binding in BINDINGS {
            assert!(help.contains(binding.name), "{}", binding.name);
        }
    }

    /// The seam's `forget-cookies` forgets them as the key does: the
    /// next request sends none.
    #[test]
    fn forget_cookies_is_the_keys_action() {
        let headers = [("content-type", "text/plain"), ("set-cookie", "a=1")];
        let table = std::sync::Arc::new(
            Table::default()
                .reply("https://example.org/", 200, &headers, b"set")
                .page("https://example.org/next", "text/plain", "next"),
        );
        let mut app = crate::app::tests::app_over(table.clone());
        open(&mut app, "https://example.org/");
        let reply = ask(&mut app, "1\t4\taction\tforget-cookies");
        assert_eq!(body(&reply), "changed");
        assert_eq!(app.status_text(), "forgot 1 cookie");
        open(&mut app, "https://example.org/next");
        assert_eq!(table.sent().last().unwrap().1, "");
    }

    /// The seam's `blocking` turns blocking off for the page's site as
    /// the key does, and loads the page again.
    #[test]
    fn blocking_is_the_keys_action() {
        use crate::blocking::{tests::given, Blocking};
        let table =
            std::sync::Arc::new(Table::default().page("https://example.org/", "text/plain", "hi"));
        let mut app = crate::app::tests::app_over(table.clone());
        app.blocking =
            Blocking::new(given("||example.org^$document\n"), &app.window_budget).unwrap();
        open(&mut app, "https://example.org/");
        assert!(table.urls().is_empty());
        let reply = ask(&mut app, "1\t4\taction\tblocking");
        assert_eq!(body(&reply), "changed");
        crate::app::tests::settle(&mut app);
        assert_eq!(table.urls(), ["https://example.org/"]);
        assert!(app.blocking.is_off("example.org"));
    }

    #[test]
    fn site_script_is_the_keys_action() {
        let url = "https://example.org/";
        let table =
            std::sync::Arc::new(Table::default().page(url, "text/html", "<script>0</script>"));
        let mut app = crate::app::tests::app_over(table.clone());
        app.script = true;
        open(&mut app, url);
        assert!(app.current.doc.script.is_some());
        let reply = ask(&mut app, "1\t4\taction\tsite-script");
        assert_eq!(body(&reply), "changed");
        settle(&mut app);
        assert_eq!(table.urls(), [url, url]);
        assert!(app.current.doc.script.is_none());
    }

    /// The page's words read back apart: the painter draws each space,
    /// which the seam's prose read-back needs.
    #[test]
    fn a_page_reads_back_as_its_words() {
        let mut app = app(site());
        open(&mut app, "https://example.org/");
        let lines = text(&mut app);
        assert!(
            lines[0].contains("https://example.org/"),
            "the address row: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.trim() == "to a mail"),
            "the page: {lines:?}"
        );
        let markup = "<pre>one\ttwo  three</pre><p>a&nbsp;b</p>";
        let mut app = super::super::tests::app(Table::default().page(
            "https://example.org/t",
            "text/html",
            markup,
        ));
        open(&mut app, "https://example.org/t");
        let lines = text(&mut app);
        // A tab reads as a space at its pen, then the run after its stop.
        assert!(
            lines.iter().any(|line| {
                let line = line.trim();
                line.starts_with("one ") && line.ends_with("two  three")
            }),
            "{lines:?}"
        );
        assert!(lines.iter().any(|line| line.trim() == "a b"), "{lines:?}");
    }

    #[test]
    fn state_follows_the_window_through_its_own_keys() {
        let mut app = app(site());
        let facts = state(&mut app);
        assert!(has(&facts, "url=none"), "{facts:?}");
        assert!(has(&facts, "focus=address"), "{facts:?}");
        assert!(has(&facts, "body=blank"), "{facts:?}");
        open(&mut app, "example.org");
        let facts = state(&mut app);
        for fact in [
            "url=https://example.org/",
            "title=Home - td-web",
            "focus=page",
            "loading=none",
            "body=page",
            "status=200",
            "back=0",
            "forward=0",
            "link=none",
            "selection=none",
            "styles=page",
            "face=sans",
        ] {
            assert!(has(&facts, fact), "{fact}: {facts:?}");
        }
        assert_eq!(body(&ask(&mut app, "1\t4\taction\tnext-link")), "changed");
        assert!(has(&state(&mut app), "link=https://example.org/a"));
        assert_eq!(body(&ask(&mut app, "1\t5\taction\tfollow")), "changed");
        settle(&mut app);
        let facts = state(&mut app);
        assert!(has(&facts, "title=A - td-web"), "{facts:?}");
        assert!(has(&facts, "back=1"), "{facts:?}");
        assert_eq!(body(&ask(&mut app, "1\t6\taction\tback")), "changed");
        settle(&mut app);
        let facts = state(&mut app);
        assert!(has(&facts, "title=Home - td-web"), "{facts:?}");
        assert!(has(&facts, "forward=1"), "{facts:?}");
        assert_eq!(body(&ask(&mut app, "1\t7\taction\tselect-all")), "changed");
        assert!(has(&state(&mut app), "selection=some"));
        // F8 and F9 as their actions.
        ask(&mut app, "1\t8\taction\tbody-face");
        ask(&mut app, "1\t9\taction\tpage-styles");
        let facts = state(&mut app);
        assert!(has(&facts, "face=serif"), "{facts:?}");
        assert!(has(&facts, "styles=none"), "{facts:?}");
        // A copy through the seam has no clipboard to reach.
        ask(&mut app, "1\t10\taction\tcopy");
        let facts = state(&mut app);
        assert!(
            has(
                &facts,
                "line=not copied: the clipboard refused the selection"
            ),
            "{facts:?}"
        );
    }

    /// `profile` is `kept` and its bytes, or why none is kept, which the
    /// status row says once at startup.
    #[test]
    fn state_says_whether_the_profile_is_kept() {
        let mut app = app(site());
        assert!(has(&state(&mut app), "profile=none"));
        let dir = td_fs::TempDir::new("td-web-profile").unwrap();
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        app.message = None;
        app.keep_profile(crate::profile::open_at(&file, &aside));
        let facts = state(&mut app);
        assert!(has(&facts, "profile=kept 190"), "{facts:?}");
        assert!(!facts.iter().any(|f| f.starts_with("line=nothing")));
        let mut second = crate::app::tests::app(site());
        second.keep_profile(crate::profile::open_at(&file, &aside));
        let facts = state(&mut second);
        assert!(has(&facts, "profile=locked"), "{facts:?}");
        assert!(
            has(
                &facts,
                "line=nothing is kept between runs: another td-web holds the profile"
            ),
            "{facts:?}"
        );
        drop(app);
        std::fs::write(&file, b"not a td-kv log, and long enough").unwrap();
        let mut third = crate::app::tests::app(site());
        third.keep_profile(crate::profile::open_at(&file, &aside));
        let facts = state(&mut third);
        assert!(has(&facts, "profile=kept 190"), "{facts:?}");
        assert!(
            has(
                &facts,
                &format!("line={}", crate::profile::SET_ASIDE_NOTICE)
            ),
            "{facts:?}"
        );
    }

    /// The tab actions are the tab keys, and the state counts the tabs
    /// and names the one shown, from 1.
    #[test]
    fn the_tab_actions_are_the_keys_and_the_state_counts_the_tabs() {
        let mut app = app(site());
        open(&mut app, "example.org");
        let facts = state(&mut app);
        assert!(has(&facts, "tabs=1") && has(&facts, "tab=1"), "{facts:?}");
        assert_eq!(body(&ask(&mut app, "1\t4\taction\tnew-tab")), "changed");
        let facts = state(&mut app);
        assert!(has(&facts, "tabs=2") && has(&facts, "tab=2"), "{facts:?}");
        assert!(has(&facts, "focus=address"), "{facts:?}");
        ask(&mut app, "1\t5\taction\tnext-tab");
        settle(&mut app);
        let facts = state(&mut app);
        assert!(has(&facts, "tab=1"), "{facts:?}");
        assert!(has(&facts, "title=Home - td-web"), "{facts:?}");
        ask(&mut app, "1\t6\taction\tprevious-tab");
        assert!(has(&state(&mut app), "tab=2"));
        ask(&mut app, "1\t7\taction\tclose-tab");
        settle(&mut app);
        assert!(has(&state(&mut app), "tabs=1"));
        ask(&mut app, "1\t8\taction\treopen-tab");
        assert!(has(&state(&mut app), "tabs=2"));
        ask(&mut app, "1\t9\taction\tclose-tab");
        settle(&mut app);
        assert_eq!(body(&ask(&mut app, "1\t10\taction\tclose-tab")), "quit");
    }

    /// The seam's `source` is `Ctrl+U`: the page's source in a new tab.
    #[test]
    fn the_source_action_shows_the_source_in_a_tab() {
        let mut app = app(site());
        open(&mut app, "example.org");
        assert_eq!(body(&ask(&mut app, "1\t4\taction\tsource")), "changed");
        settle(&mut app);
        let facts = state(&mut app);
        assert!(has(&facts, "tabs=2"), "{facts:?}");
        let title = "title=source of https://example.org/ - td-web";
        assert!(has(&facts, title), "{facts:?}");
    }

    /// The seam's `reader` is `Ctrl+Alt+R`, and the state says the reader
    /// view is shown.
    #[test]
    fn the_reader_action_shows_the_reader_view() {
        let mut app = app(site());
        open(&mut app, "example.org");
        assert!(has(&state(&mut app), "reader=0"));
        assert_eq!(body(&ask(&mut app, "1\t4\taction\treader")), "changed");
        settle(&mut app);
        assert!(has(&state(&mut app), "reader=1"));
        ask(&mut app, "1\t5\taction\treader");
        assert!(has(&state(&mut app), "reader=0"));
    }

    #[test]
    fn state_serializes_the_complete_status() {
        let mut app = app(site());
        open(&mut app, "example.org");
        app.current.doc.status = 503;
        app.current.doc.note = Some("café\u{85}東京\t雪\n".into());
        app.current.cut = true;
        app.message = None;
        let request = "1\t41\tstate";
        let reply = ask(&mut app, request);
        assert!(body(&reply)
            .ends_with("line=status 503 · café 東京 雪  · the page was painted in part"));
    }

    #[test]
    fn state_shows_focused_addresses_and_their_fragments() {
        let mut app = app(Table::default().page(
            "https://example.org/p",
            "text/html",
            "<a href='/a#x\u{2028}y'>fetch</a><a href='mailto:x\u{85}y'>mail</a>",
        ));
        app.open("https://example.org/p");
        assert!(has(&state(&mut app), "line=loading https://example.org/p"));
        settle(&mut app);
        for expected in ["https://example.org/a#x%E2%80%A8y", "mailto:x%C2%85y"] {
            ask(&mut app, "1\t7\taction\tnext-link");
            let fields = state(&mut app);
            assert!(has(&fields, &format!("link={expected}")), "{fields:?}");
            assert!(has(&fields, &format!("line={expected}")), "{fields:?}");
        }
    }

    #[test]
    fn a_state_request_refuses_the_painted_loading_and_link_fallbacks() {
        let mut app = crate::app::tests::app(site());
        app.open("https://example.org/");
        let request = "1\t3\tstate";
        for (fallback, full) in [
            ("loading", "loading https://example.org/"),
            ("", "https://example.org/a"),
        ] {
            let expected = ask(&mut app, request);
            assert!(body(&expected).ends_with(&format!("line={full}")));
            assert_eq!(
                crate::app::tests::with_window_admission(&mut app, 0, |app| app
                    .status_text()
                    .into_owned()),
                fallback
            );
            let mut complete = false;
            for attempts in 0..64 {
                let reply = crate::app::tests::with_window_admission(&mut app, attempts, |app| {
                    ask(app, request)
                });
                if reply == expected {
                    assert!(attempts > 0);
                    complete = true;
                    break;
                }
                assert_eq!(reply, "1\t3\terror\tlimit\t6c696d6974");
            }
            assert!(complete);
            if app.loading.is_some() {
                settle(&mut app);
                ask(&mut app, "1\t4\taction\tnext-link");
            }
        }
    }

    #[test]
    fn state_reuses_the_reply_under_an_exhausted_window_allowance() {
        let mut app = app(site());
        app.message = Some("fixed\t猫".into());
        let request = "1\t72\tstate";
        let expected = ask(&mut app, request);
        assert!(body(&expected).ends_with("line=fixed 猫"));
        crate::app::tests::with_window_admission(&mut app, 0, |app| {
            assert_eq!(ask(app, request), "1\t72\terror\tlimit\t6c696d6974");
            let mut out = String::with_capacity(expected.len());
            driven::request_into(&mut Remote::new(app), request.as_bytes(), &mut out);
            assert_eq!(out, expected);
        });
    }

    #[test]
    fn a_finite_page_root_returns_all_state_fields_or_a_limit_reply() {
        let note = "café\t東京 ".repeat(32);
        let prepare = |app: &mut App| {
            app.current.doc.status = 503;
            app.current.doc.note = Some(note.clone());
            app.current.cut = true;
        };
        let request = "1\t72\tstate";
        let mut reference = app(site());
        prepare(&mut reference);
        let expected = ask(&mut reference, request);
        assert!(body(&expected).contains("line=status 503 · café 東京 "));
        let mut startup_refused = false;
        let mut refused = false;
        for attempts in 0..64 {
            let root = crate::memory::root(attempts).unwrap();
            let Ok(renderer) = crate::document::Renderer::with_budget(&root, None) else {
                startup_refused = true;
                continue;
            };
            let surface = Surface::new(160, 120, Scale::new(1).unwrap()).unwrap();
            let Ok(mut app) = App::with_renderer(std::sync::Arc::new(site()), surface, renderer)
            else {
                continue;
            };
            prepare(&mut app);
            let reply = ask(&mut app, request);
            if reply == expected {
                assert!(startup_refused && refused);
                return;
            }
            assert_eq!(
                reply, "1\t72\terror\tlimit\t6c696d6974",
                "attempts {attempts}"
            );
            refused = true;
        }
        panic!("the state request never succeeded");
    }

    #[test]
    fn a_fact_holds_no_tab_or_line_end() {
        let mut app = app(Table::default().page(
            "https://example.org/",
            "text/html",
            "<title>a\tb\nc</title><p>x",
        ));
        open(&mut app, "https://example.org/");
        let facts = state(&mut app);
        // The window's title, as the window names it.
        assert!(has(&facts, "title=a b c - td-web"), "{facts:?}");
    }

    #[test]
    fn the_pointer_over_a_link_says_where_it_goes_and_a_click_follows_it() {
        let mut app = app(site());
        open(&mut app, "https://example.org/");
        let page = app.page_rect();
        let (x, y) = (page.y..page.y + i64::from(page.height))
            .flat_map(|y| (0..i64::from(page.width)).map(move |x| (x, y)))
            .find(|&(x, y)| app.link_at(x, y) == Some(0))
            .unwrap();
        let line = format!("1\t1\tpointer\tmove\t{x}\t{y}");
        assert_eq!(body(&ask(&mut app, &line)), "changed");
        assert!(has(&state(&mut app), "hover=https://example.org/a"));
        // A press and its release there are a click, which follows it.
        ask(&mut app, &format!("1\t2\tpointer\tpress\t{x}\t{y}"));
        ask(&mut app, &format!("1\t3\tpointer\trelease\t{x}\t{y}"));
        settle(&mut app);
        assert!(has(&state(&mut app), "title=A - td-web"));
    }

    #[test]
    fn tab_icons_replay_with_the_page_at_each_scale() {
        let table = Table::default()
            .page(
                "https://example.org/",
                "text/html",
                "<link rel=icon href=/i.png><title>News</title>",
            )
            .picture("https://example.org/i.png", &png(32, 32, [0, 200, 0]));
        let mut app = app(table);
        open(&mut app, "https://example.org/");
        pictured(&mut app);
        assert!(app.tab_icon(0).is_some());
        assert!(app.new_tab(false));
        assert_eq!(app.tabs.len(), 2);
        assert_frames(&mut app);
        assert_eq!(body(&ask(&mut app, "1\t1\tresize\t640\t400\t2")), "changed");
        assert_frames(&mut app);
    }

    #[test]
    fn scale_two_at_4k_replays_every_pixel_and_keeps_the_link_live() {
        let mut app = app(Table::default().page(
            "https://example.org/proof", "text/html",
            "<style>p{font-size:15.25px;max-width:240px}</style><p>A sentence that wraps before <a href='/next'>the next page</a> ends.</p>",
        ));
        assert_eq!(
            body(&ask(&mut app, "1\t1\tresize\t3840\t2160\t2")),
            "changed"
        );
        open(&mut app, "https://example.org/proof");
        let laid = app.current.laid().unwrap();
        assert_eq!(laid.want.scale, 2);
        assert!(laid.lines().len() > 1);
        assert_frames(&mut app);
        assert_eq!(body(&ask(&mut app, "1\t1\taction\tnext-link")), "changed");
        assert!(has(&state(&mut app), "link=https://example.org/next"));
    }

    /// The seam's recording replays the window's draws: the paint
    /// recorded is the one `Handler::paint` draws, its pictures among
    /// it, here on the cell, with no prose faces on either side.
    #[test]
    fn the_seams_frame_is_the_windows() {
        let inline = png(6, 4, [0, 200, 0]);
        let markup = format!(
            "<p>a picture <img src=\"data:image/png;base64,{}\" alt=g> in a line",
            base64(&inline)
        );
        let table = Table::default()
            .page("https://example.org/p", "text/html", &markup)
            .picture("https://example.org/w.png", &png(40, 30, [200, 0, 0]));
        let mut app = app(table);
        open(&mut app, "https://example.org/p");
        pictured(&mut app);
        assert_frames(&mut app);
        assert_eq!(body(&ask(&mut app, "1\t1\tresize\t640\t400\t2")), "changed");
        pictured(&mut app);
        assert_frames(&mut app);
        open(&mut app, "https://example.org/w.png");
        assert!(has(&state(&mut app), "body=picture"));
        assert_frames(&mut app);
        assert_eq!(body(&ask(&mut app, "1\t1\tresize\t320\t200\t1")), "changed");
        assert_frames(&mut app);
        let frame = ask(&mut app, "1\t2\tframe");
        assert!(body(&frame).starts_with("320\t200\t1\t"), "{frame}");
    }

    /// `Handler::paint` into a raster over the pinned cell face, and the
    /// seam's paint of its recording, pixel for pixel.
    fn assert_frames(app: &mut App) {
        let font = td_ui::font::pinned().unwrap();
        let surface = app.surface;
        let stride = surface.width * 4;
        let mut pixels = vec![0u8; stride * surface.height];
        let mut raster = td_ui::raster::Raster::new(&mut pixels, &font, surface, stride).unwrap();
        app.paint(&mut raster, surface).unwrap();
        let window = td_ui::raster::rgb(&pixels, surface, stride).unwrap();
        let seam = Remote::new(app)
            .compose(|composition| driven::paint(composition).unwrap().rgb)
            .unwrap();
        assert!(window == seam, "the seam's frame differs from the window's");
    }

    #[test]
    fn fields_the_actions_do_not_take_are_refused() {
        let mut app = app(site());
        for line in [
            "1\t1\taction\topen",
            "1\t1\taction\topen\tzz",
            "1\t1\taction\topen\t61\t62",
            // Not UTF-8.
            "1\t1\taction\topen\tff",
            "1\t1\taction\treload\tx",
            "1\t1\taction\tnope",
        ] {
            let reply = ask(&mut app, line);
            assert!(
                reply.starts_with("1\t1\terror\tprotocol\t"),
                "{line}: {reply}"
            );
        }
        assert!(has(&state(&mut app), "url=none"));
    }

    #[test]
    fn close_is_reported_as_quit() {
        let mut app = app(site());
        assert_eq!(body(&ask(&mut app, "1\t1\taction\tclose")), "quit");
        assert!(app.quit);
    }

    /// `?` opens the key list from the window's own keyboard, and never
    /// through the seam.
    #[test]
    fn the_seam_never_opens_the_key_list() {
        let mut app = app(site());
        open(&mut app, "https://example.org/");
        assert_eq!(body(&ask(&mut app, "1\t1\tkey\t3f")), "changed");
        assert!(!app.take_show_keys());
        let chord = window::Input::Key {
            chord: "?",
            repeat: false,
        };
        app.input(chord, &mut NoClipboard);
        assert!(app.take_show_keys());
    }

    /// The first link's pixel and one well past it on the page.
    fn on_and_off_the_link(app: &mut App) -> ((i64, i64), (i64, i64)) {
        let page = app.page_rect();
        let on = (page.y..page.y + i64::from(page.height))
            .flat_map(|y| (0..i64::from(page.width)).map(move |x| (x, y)))
            .find(|&(x, y)| app.link_at(x, y) == Some(0))
            .unwrap();
        (on, (on.0 + 200, on.1 + 40))
    }

    /// A drag from a link through the seam leaves the window as the same
    /// drag delivered as td-ui's window delivers it: the hover let go
    /// at the press, the text selected, nothing followed.
    #[test]
    fn a_drag_through_the_seam_is_the_windows_drag() {
        let mut seam = app(site());
        open(&mut seam, "https://example.org/");
        let (on, off) = on_and_off_the_link(&mut seam);
        let mut window = app(site());
        open(&mut window, "https://example.org/");
        let pointer = |phase, (x, y): (i64, i64)| window::Input::Pointer {
            phase,
            x,
            y,
            extend: false,
            follow: false,
        };
        let steps = [("move", on), ("press", on), ("move", off), ("release", off)];
        for (step, (phase, (x, y))) in steps.into_iter().enumerate() {
            ask(&mut seam, &format!("1\t1\tpointer\t{phase}\t{x}\t{y}"));
            let board = &mut NoClipboard;
            match phase {
                "press" => {
                    window.input(pointer(window::PointerPhase::Press, (x, y)), board);
                    window.motion(None);
                }
                "release" => {
                    window.input(pointer(window::PointerPhase::Release, (x, y)), board);
                    window.motion(Some((x, y)));
                }
                _ if step == 0 => window.motion(Some((x, y))),
                _ => {
                    window.input(pointer(window::PointerPhase::Move, (x, y)), board);
                }
            }
            assert_eq!(state(&mut seam), state(&mut window), "after {phase} {step}");
        }
        let seam = state(&mut seam);
        assert!(has(&seam, "selection=some"), "{seam:?}");
        assert!(has(&seam, "hover=none"), "{seam:?}");
        assert!(has(&seam, "title=Home - td-web"), "{seam:?}");
    }

    #[test]
    fn clicking_an_inactive_address_field_keeps_the_press_through_focus_gain() {
        let mut app = app(site());
        open(&mut app, "https://example.org/");
        let x = app.address_rect().x + 40;
        assert_eq!(body(&ask(&mut app, "1\t1\tfocus\t0")), "changed");
        ask(&mut app, &format!("1\t2\tpointer\tpress\t{x}\t5"));
        assert_eq!(body(&ask(&mut app, "1\t3\tfocus\t1")), "ignored");
        ask(&mut app, &format!("1\t4\tpointer\trelease\t{x}\t5"));
        assert_eq!(
            app.address.selected_text().unwrap(),
            Some("https://example.org/")
        );
    }

    /// A press in the address row holds the button too: a move over a
    /// link then is no hover.
    #[test]
    fn a_press_off_the_page_still_holds_the_button() {
        let mut app = app(site());
        open(&mut app, "https://example.org/");
        let ((x, y), _) = on_and_off_the_link(&mut app);
        ask(&mut app, "1\t1\tpointer\tpress\t5\t5");
        ask(&mut app, &format!("1\t2\tpointer\tmove\t{x}\t{y}"));
        assert!(has(&state(&mut app), "hover=none"));
        ask(&mut app, &format!("1\t3\tpointer\trelease\t{x}\t{y}"));
        assert!(has(&state(&mut app), "hover=https://example.org/a"));
        // A release with no press held, and a press while one is, are
        // the window's to drop.
        let release = format!("1\t4\tpointer\trelease\t{x}\t{y}");
        assert_eq!(body(&ask(&mut app, &release)), "ignored");
        ask(&mut app, "1\t5\tpointer\tpress\t5\t5");
        let press = format!("1\t6\tpointer\tpress\t{x}\t{y}");
        assert_eq!(body(&ask(&mut app, &press)), "ignored");
        assert!(!app.gesture.held(), "the second press reached the window");
    }

    /// The wheel scrolls as the window's does, and `tick` is its poll,
    /// taking a page that has come.
    #[test]
    fn the_wheel_scrolls_and_a_tick_takes_what_has_come() {
        let lines: String = (0..200).map(|n| format!("<p>line {n}")).collect();
        let mut app = app(Table::default().page("https://example.org/", "text/html", &lines));
        let line = format!(
            "1\t1\taction\topen\t{}",
            control::hex(b"https://example.org/")
        );
        assert_eq!(body(&ask(&mut app, &line)), "changed");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.loading.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the page did not come"
            );
            ask(&mut app, "1\t2\ttick\t0");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(has(&state(&mut app), "body=page"));
        let top = app.current.view.y;
        assert_eq!(body(&ask(&mut app, "1\t3\twheel\t5\t0")), "changed");
        assert!(app.current.view.y > top);
        // Nothing come and nothing to settle: a tick changes nothing.
        assert_eq!(body(&ask(&mut app, "1\t4\ttick\t0")), "ignored");
    }

    fn one_pixel() -> Draw {
        let rect = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        Draw {
            clip: rect,
            primitive: Primitive::Fill { rect, color: 0 },
        }
    }

    /// A recording its budget cannot grow, or one past `MAX_RECORDED`
    /// draws, is refused whole, its charge returned.
    #[test]
    fn a_recording_past_its_room_is_refused() {
        let size = std::mem::size_of::<Draw>();
        // Room for the first capacity and not for the doubled one beside it.
        let budget = Budget::new(FIRST_RECORDED * size * 2).unwrap();
        let before = budget.used();
        let mut recording = Recording::new(&budget).unwrap();
        for _ in 0..=FIRST_RECORDED {
            recording.keep(one_pixel());
        }
        assert_eq!(recording.finish().err(), Some(Refusal::Limit));
        assert_eq!(budget.used(), before);
        let budget = Budget::new(MAX_RECORDED * size * 4).unwrap();
        let before = budget.used();
        let mut recording = Recording::new(&budget).unwrap();
        for _ in 0..MAX_RECORDED {
            recording.keep(one_pixel());
        }
        assert!(!recording.refused);
        recording.keep(one_pixel());
        assert_eq!(recording.finish().err(), Some(Refusal::Limit));
        assert_eq!(budget.used(), before);
    }
}
