//! Browser commands share the desktop's adaptive popup controller.
use super::*;
use td_ui::chrome::Row;
use td_ui::menus::{Controller, Error, Event, Fit, Item, Key, Kind, Model, Node, Outcome};

mod context;
pub(super) mod downloads;
mod site;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Clear {
    Storage,
    Cookies,
}

/// The most cells the details panel is wide.
const DETAILS_WIDTH: usize = 80;

enum Details {
    Settings,
    Downloads,
    Site {
        origin: td_alloc::BudgetString,
        /// Lines on the scripts not run.
        left: String,
        confirm: Option<Clear>,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Command {
    Page(context::PageAction),
    New,
    Reopen,
    Bookmark(Option<u64>),
    Bookmarks,
    History,
    Find,
    Reader,
    Source,
    Save,
    Close,
    Provider,
    Downloads,
    Cancel(u32),
    ClearDownloads,
    Site,
    Scripts,
    OtherScripts,
    Blocking,
    AskClear(Clear),
    ClearSite,
    Settings,
    Private,
    Import,
    Export,
    Dismiss,
    Pin,
    Duplicate,
    Search,
    Library(tab_tools::Collection),
    Zoom(zoom::Step),
    Restore,
}

enum MenuFor {
    Browser(Option<context::PageMenu>),
    Context(context::PageMenu),
    Details(Details),
}

pub(super) struct Menu {
    target: MenuFor,
    panel: Controller<'static, Command, ()>,
    _charge: td_alloc::Charge,
}

fn row(
    label: &'static str,
    shortcut: &'static str,
    enabled: bool,
    action: Command,
) -> Node<'static, Command> {
    Node {
        parent: None,
        row: Row {
            label,
            shortcut,
            enabled,
            checked: false,
        },
        item: Item::Action(action),
    }
}

impl App {
    fn bookmark_id(&self) -> Option<u64> {
        let mut buf = [0; td_url::MAX_URL];
        bookmarks::find(self.profile.as_ref().ok()?, self.page_address(&mut buf)?)
    }

    pub(super) fn open_menu(&mut self) {
        let profile = self.profile.is_ok();
        let page = self.current.doc.page().is_some();
        let url = self.current.visible_url().is_some() && self.loading.is_none();
        let id = self.bookmark_id();
        let firefox = self.browser_page();
        let mut items = [
            row("New tab", "Ctrl+T", self.tabs.room(), Command::New),
            row(
                "Reopen closed tab",
                "Ctrl+Shift+T",
                self.tabs.can_reopen(),
                Command::Reopen,
            ),
            row(
                if id.is_some() {
                    "Remove bookmark"
                } else {
                    "Bookmark page"
                },
                "Ctrl+D",
                profile && url,
                Command::Bookmark(id),
            ),
            row("Bookmarks", "Ctrl+Shift+O", profile, Command::Bookmarks),
            row("History", "Ctrl+H", profile, Command::History),
            row("Find in page", "Ctrl+F", page, Command::Find),
            row(
                if self.reading.is_some() {
                    "Exit reader view"
                } else {
                    "Reader view"
                },
                "Ctrl+Alt+R",
                page && url && !self.current.doc.source,
                Command::Reader,
            ),
            row(
                "View source",
                "Ctrl+U",
                self.held_source().is_ok() && self.tabs.room(),
                Command::Source,
            ),
            row("Save page", "Ctrl+S", url, Command::Save),
            row(
                "Open in Firefox",
                "",
                self.firefox.pending.is_none(),
                Command::Page(context::PageAction::FirefoxPage),
            ),
            row("Close tab", "Ctrl+W", self.tabs.len() > 1, Command::Close),
            row(
                "Zoom in",
                "Ctrl++",
                page && self.loading.is_none() && self.zoom_level().percent() < 200,
                Command::Zoom(zoom::Step::In),
            ),
            row(
                "Zoom out",
                "Ctrl+-",
                page && self.loading.is_none() && self.zoom_level().percent() > 50,
                Command::Zoom(zoom::Step::Out),
            ),
            row(
                "Reset zoom",
                "Ctrl+0",
                self.loading.is_none() && self.can_reset_zoom(),
                Command::Zoom(zoom::Step::Reset),
            ),
            row(self.provider.label(), "", true, Command::Provider),
            row("Downloads", "Ctrl+J", true, Command::Downloads),
            row(
                "Site information",
                "Ctrl+I",
                self.site_url().is_some(),
                Command::Site,
            ),
            row("Search tabs", "Ctrl+Shift+A", true, Command::Search),
            row(
                if self.tabs.pinned(self.tabs.active()) {
                    "Unpin tab"
                } else {
                    "Pin tab"
                },
                "Ctrl+Alt+P",
                true,
                Command::Pin,
            ),
            row(
                "Duplicate tab",
                "Ctrl+Alt+D",
                self.can_duplicate(),
                Command::Duplicate,
            ),
            row(
                if self.restores_tabs() {
                    "Disable restore"
                } else {
                    "Restore on launch"
                },
                "",
                profile && !self.private,
                Command::Restore,
            ),
            row("Settings", "Ctrl+,", true, Command::Settings),
            row(
                "Search history",
                "Ctrl+Alt+H",
                profile && !self.private,
                Command::Library(tab_tools::Collection::History),
            ),
            row(
                "Manage bookmarks",
                "Ctrl+Alt+B",
                profile,
                Command::Library(tab_tools::Collection::Bookmarks),
            ),
        ];
        self.show_menu(
            context::page_rows(&mut items, 0, firefox.is_some()),
            self.surface.width as i64,
            i64::from(self.address_rect().height),
            MenuFor::Browser(firefox),
        );
    }

    pub(super) fn open_settings(&mut self) {
        let profile = self.profile.is_ok();
        let mut rows = [
            row(
                "Site information",
                "Ctrl+I",
                self.site_url().is_some(),
                Command::Site,
            ),
            row(self.provider.label(), "Change", true, Command::Provider),
            row(
                if self.restores_tabs() {
                    "Disable restore"
                } else {
                    "Restore on launch"
                },
                "",
                profile && !self.private,
                Command::Restore,
            ),
            row(
                if self.private {
                    "Leave private mode"
                } else {
                    "Private browsing"
                },
                "Ctrl+Shift+P",
                !self.private || self.cookies_aside.is_some(),
                Command::Private,
            ),
            row("Import bookmarks", "", profile, Command::Import),
            row("Export bookmarks", "", profile, Command::Export),
            row("Downloads", "Ctrl+J", true, Command::Downloads),
            row("Close", "Esc", true, Command::Dismiss),
        ];
        self.details_menu(&mut rows, Details::Settings);
    }

    pub(super) fn browser_menu_open(&self) -> bool {
        self.menu
            .as_ref()
            .is_some_and(|m| matches!(m.target, MenuFor::Browser(_)))
    }

    fn show_menu(&mut self, items: &mut [Node<'static, Command>], x: i64, y: i64, target: MenuFor) {
        self.let_suggestions_go();
        self.gesture.cancel();
        self.pressed = None;
        self.message = None;
        let columns = self.surface.width / (CELL_WIDTH * self.scale() as usize);
        for item in items.iter_mut() {
            let needed = item.row.label.len() + 5;
            if needed > columns {
                self.message = Some(Cow::Borrowed("enlarge the window to show the menu"));
                return;
            }
            if needed + item.row.shortcut.len() > columns {
                item.row.shortcut = "";
            }
        }
        let build = || {
            let budget = &self.window_budget;
            // One fixed allowance for the rows, indices and eight controller levels.
            let charge = budget.charge(4096).map_err(|_| Error::Allocation)?;
            let model = Model::new_in(Kind::Context, (), items, budget)?;
            let mut panel = Controller::new_in(model, self.surface, Fit::Adaptive, budget)?;
            panel.open_context(x, y)?;
            Ok::<_, Error>(Menu {
                target,
                panel,
                _charge: charge,
            })
        };
        match build() {
            Ok(menu) => self.menu = Some(menu),
            Err(Error::NoRoom) => {
                self.message = Some(Cow::Borrowed("enlarge the window to show the menu"))
            }
            Err(_) => self.message = Some(Cow::Borrowed("no memory for the menu")),
        }
        self.refresh_hover();
    }

    fn details_menu(&mut self, items: &mut [Node<'static, Command>], details: Details) {
        let height = i64::from(self.address_rect().height);
        let lines = if matches!(details, Details::Settings) {
            2
        } else {
            1
        };
        if self.surface.height < (items.len() + lines + 2) * height as usize {
            self.message = Some(Cow::Borrowed("enlarge the window to show details"));
            return;
        }
        self.show_menu(
            items,
            self.surface.width as i64,
            height,
            MenuFor::Details(details),
        );
    }

    /// The cells a line of the details panel holds: its width less a cell
    /// either side and the two ahead of a row's label.
    pub(super) fn detail_columns(&self) -> usize {
        (self.surface.width / (CELL_WIDTH * self.surface.scale.value()))
            .min(DETAILS_WIDTH)
            .saturating_sub(4)
            .max(1)
    }

    fn paint_details<'a>(
        &self,
        canvas: &mut dyn Canvas,
        header: Rect,
        lines: impl Iterator<Item = &'a str>,
    ) {
        let row = i64::from(self.address_rect().height);
        let y = header.y + i64::from(header.height);
        let count =
            td_ui::chrome::PANEL_ROWS.min(((self.status().rect().y - y).max(0) / row) as usize);
        let width =
            (self.surface.width as i64).min((DETAILS_WIDTH * CELL_WIDTH) as i64 * self.scale());
        let rect = Rect {
            x: self.surface.width as i64 - width,
            y,
            width: width as u32,
            height: (count as i64 * row) as u32,
        };
        if let Some(panel) = td_ui::chrome::Panel::within(self.surface, rect) {
            panel.emit(
                lines.take(count).map(|label| Row {
                    label,
                    shortcut: "",
                    enabled: true,
                    checked: false,
                }),
                usize::MAX,
                self.surface.bounds(),
                &mut |draw| canvas.draw(draw),
            );
        }
    }

    pub(super) fn menu_paint(&self, canvas: &mut dyn Canvas) {
        if let Some(menu) = &self.menu {
            menu.panel
                .emit(self.surface.bounds(), &mut |draw| canvas.draw(draw));
            if let (MenuFor::Details(details), Some(header)) = (&menu.target, menu.panel.panel(0)) {
                match details {
                    Details::Settings => self.paint_details(
                        canvas,
                        header,
                        [
                            if self.private {
                                "Settings (private)"
                            } else {
                                "Settings"
                            },
                            if self.script {
                                "JavaScript by site"
                            } else {
                                "JavaScript off"
                            },
                        ]
                        .into_iter(),
                    ),
                    Details::Downloads => self.download_details(canvas, header),
                    Details::Site {
                        origin,
                        left,
                        confirm,
                    } => self.site_details(canvas, header, origin.as_str(), left, *confirm),
                }
            }
        }
    }

    pub(super) fn menu_motion(&mut self, x: i64, y: i64) {
        if let Some(menu) = &mut self.menu {
            if matches!(
                menu.panel.event(Some(()), Event::Move { x, y }),
                Ok(Outcome::Changed)
            ) {
                self.redraw = true;
            }
        }
    }

    // While open, no input reaches a covered tab, page script or editor.
    pub(super) fn menu_input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> bool {
        // The window can repeat a key after it activated or dismissed a row.
        if let Input::Key { repeat, .. } = input {
            if !repeat {
                self.menu_key = self.menu.is_some() || self.switcher.is_some();
            } else if self.menu_key && self.menu.is_none() && self.switcher.is_none() {
                return true;
            }
        }
        let Some(menu) = self.menu.as_mut() else {
            return false;
        };
        let event = match input {
            Input::Key { chord, repeat } => Event::Key {
                key: match chord {
                    "Up" | "S-Tab" => Key::Up,
                    "Down" | "Tab" => Key::Down,
                    "Return" | " " | "space" => Key::Activate,
                    "Escape" | "F10" => Key::Dismiss,
                    _ => return true,
                },
                repeated: repeat,
            },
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
            Input::Wheel { rows, .. } => match menu.panel.panel(0) {
                Some(panel) => Event::Wheel {
                    x: panel.x,
                    y: panel.y,
                    rows,
                },
                None => Event::Other,
            },
            Input::Context { .. } => Event::FocusLost,
            Input::Focus(true) => return false,
            Input::Focus(false) | Input::Resize(_) | Input::Close => {
                self.menu = None;
                self.redraw = true;
                return false;
            }
            _ => return true,
        };
        let result = menu.panel.event(Some(()), event);
        self.redraw = true;
        if menu.panel.is_open() && result.is_ok() {
            return true;
        }
        let Some(menu) = self.menu.take() else {
            return true;
        };
        let (page, details) = match menu.target {
            MenuFor::Browser(page) => (page, None),
            MenuFor::Context(page) => (Some(page), None),
            MenuFor::Details(details) => (None, Some(details)),
        };
        drop(menu.panel);
        drop(menu._charge);
        self.refresh_hover();
        if let Ok(Outcome::Activated(action)) = result {
            self.message = None;
            self.track_field();
            if let Some(Details::Site {
                origin, confirm, ..
            }) = details
            {
                if self
                    .site_url()
                    .is_some_and(|url| url.origin() == origin.as_str())
                {
                    match action {
                        Command::Scripts => self.toggle_site_scripts(),
                        Command::OtherScripts => self.toggle_other_scripts(),
                        Command::Blocking => self.toggle_blocking(),
                        Command::AskClear(kind) => self.open_site(Some(kind)),
                        Command::ClearSite => match confirm {
                            Some(Clear::Storage) => self.clear_site(origin),
                            Some(Clear::Cookies) => self.clear_host_cookies(),
                            None => {}
                        },
                        _ => {}
                    }
                } else {
                    self.message = Some(Cow::Borrowed("page changed, reopen site information"));
                }
            } else {
                self.run_menu(action, page, clipboard);
            }
            self.track_field();
        }
        true
    }

    fn run_menu(
        &mut self,
        action: Command,
        page: Option<context::PageMenu>,
        clipboard: &mut dyn Clipboard,
    ) {
        match action {
            Command::Page(action) => {
                if let Some(page) = page {
                    self.page_action(page, action, clipboard)
                }
            }
            Command::New => {
                self.new_tab(false);
            }
            Command::Reopen => self.reopen_tab(),
            Command::Bookmark(id) if id == self.bookmark_id() => self.toggle_bookmark(),
            Command::Bookmark(_) => {
                self.message = Some(Cow::Borrowed("bookmarks changed, open the menu again"))
            }
            Command::Bookmarks => self.show_bookmarks(),
            Command::History => self.show_history(),
            Command::Find => self.open_find(),
            Command::Reader => self.toggle_reader(),
            Command::Source => self.view_source(),
            Command::Save => self.save(td_alloc::Alloc::UNLIMITED),
            Command::Close => self.close_tab(),
            Command::Provider => self.cycle_search(),
            Command::Downloads => self.open_downloads(),
            Command::Cancel(id) => {
                if !self.cancel_save(id) && self.saving.iter().any(|job| job.id == id) {
                    self.message = Some(Cow::Borrowed("file publication already started"));
                }
            }
            Command::ClearDownloads => {
                self.downloads = menu::downloads::Downloads::default();
                self.message = Some(Cow::Borrowed("download list cleared, files kept"));
            }
            Command::Site => self.open_site(None),
            Command::Settings => self.open_settings(),
            Command::Private => self.toggle_private(),
            Command::Import => self.import_bookmarks(),
            Command::Export => self.export_bookmarks(),
            Command::Dismiss
            | Command::Scripts
            | Command::OtherScripts
            | Command::Blocking
            | Command::AskClear(_)
            | Command::ClearSite => {}
            Command::Search => self.search_tabs(),
            Command::Library(collection) => self.search_library(collection),
            Command::Restore => self.toggle_restore(),
            Command::Pin => self.toggle_pin(),
            Command::Duplicate => self.duplicate_tab(),
            Command::Zoom(step) => self.zoom(step),
        }
    }
}
