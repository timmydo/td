//! Tab controls and the window-local switcher.
use super::*;
use td_ui::chrome::{Panel, Row, PANEL_ROWS};
mod visits;
use visits::{Direction, Scope, Visits};

const QUERY: usize = 256;
/// The most cells of its site a search row shows.
const SITE_CELLS: usize = 200;
/// The place in an address before it is scrolled: cut to fit.
const UNSCROLLED: usize = usize::MAX;

pub(super) struct Switcher {
    query: EntryModel,
    library: Option<Library>,
    pending: bool,
    // Parked names are stable. Freeze the live row too, so a title
    // or history change cannot move a match under a press.
    title: td_alloc::BudgetString,
    url: Option<Url>,
    _charge: td_alloc::Charge,
    selected: usize,
}

impl Switcher {
    fn new(app: &App) -> Option<Self> {
        let budget = &app.window_budget;
        let url = app.current.visible_url();
        let url = match url {
            Some(url) => Some(copy_url(budget, url)?),
            None => None,
        };
        let bytes = url.as_ref().map_or(0, Url::retained_bytes);
        Some(Self {
            _charge: budget.charge(QUERY + bytes).ok()?,
            title: td_alloc::BudgetString::copy(budget, tab_label(app.tab_name())).ok()?,
            url,
            pending: false,
            library: None,
            query: EntryModel::new_in(QUERY, budget).ok()?,
            selected: 0,
        })
    }

    fn step(&mut self, count: usize, direction: isize) {
        let n = count.max(1);
        self.selected = (self.selected + direction.rem_euclid(n as isize) as usize) % n;
    }
}

fn matches_url(url: &Url, needle: &str) -> bool {
    let (origin, path) = (url.origin(), url.path_and_query());
    if suggest::holds(origin, needle) || suggest::holds(path, needle) {
        return true;
    }
    // Also match across the boundary without copying the whole address.
    let bytes = needle.as_bytes();
    (1..bytes.len()).take(origin.len()).any(|split| {
        let (first, last) = bytes.split_at(split);
        origin
            .as_bytes()
            .get(origin.len() - split..)
            .is_some_and(|s| s.eq_ignore_ascii_case(first))
            && path
                .as_bytes()
                .get(..last.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(last))
    })
}

struct Choice<'a> {
    index: usize,
    label: &'a str,
    host: &'a str,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Collection {
    History,
    Bookmarks,
}

struct Place {
    label: td_alloc::BudgetString,
    url: td_alloc::BudgetString,
    rank: u64,
}

struct Library {
    visits: Option<Visits>,
    rows: td_alloc::BudgetVec<Place>,
    removing: Option<usize>,
}

impl Library {
    fn new(app: &App, collection: Collection) -> Option<Self> {
        let budget = &app.window_budget;
        let profile = app.profile.as_ref().ok()?;
        let mut rows = td_alloc::BudgetVec::new(budget).ok()?;
        if collection == Collection::History {
            let mut list = Self {
                visits: Some(Visits::new(profile)),
                rows,
                removing: None,
            };
            list.read_visits(app, "", None).ok()?;
            return Some(list);
        }
        let (store, table) = profile.of(&profile::BOOKMARKS);
        store.scan(table, |entries| {
            for (key, value) in entries {
                let Some(b) = bookmarks::read(key, value) else {
                    continue;
                };
                let (url, title, folder, rank) = (b.url, b.title, b.folder, b.id);
                let title = if title.is_empty() { url } else { title };
                let mut label =
                    td_alloc::BudgetString::with_capacity(budget, folder.len() + title.len() + 3)
                        .ok()?;
                if !folder.is_empty() {
                    for piece in ["[", folder, "] "] {
                        label.push_str_within_capacity(piece).ok()?;
                    }
                }
                label.push_str_within_capacity(title).ok()?;
                rows.try_push(Place {
                    label,
                    url: td_alloc::BudgetString::copy(budget, url).ok()?,
                    rank,
                })
                .ok()?;
            }
            Some(())
        })?;
        rows.sort_unstable_by_key(|p| std::cmp::Reverse(p.rank));
        Some(Self {
            visits: None,
            rows,
            removing: None,
        })
    }

    fn choices<'a>(&'a self, needle: &'a str) -> impl Iterator<Item = Choice<'a>> {
        self.rows
            .iter()
            .enumerate()
            .filter_map(move |(index, row)| {
                let url = row.url.as_str();
                let label = if row.label.is_empty() {
                    url
                } else {
                    row.label.as_str()
                };
                (self.visits.is_some()
                    || needle.is_empty()
                    || suggest::holds(label, needle)
                    || suggest::holds(url, needle))
                .then_some(Choice {
                    index,
                    label,
                    host: url,
                })
            })
    }
}

/// Whether `text` cut to `columns` cells lacks anything but its end.
fn cut_before(text: &str, columns: usize) -> bool {
    let kept = columns.saturating_sub(1);
    let shown = shown::address(text, columns).chars();
    !text.chars().take(kept).eq(shown.take(kept))
}

/// Whether `name` is `url`, as a page with no title and a tab never shown
/// are named, or as much of it as a name holds.
fn names_url(name: &str, url: &Url) -> bool {
    let whole = [url.origin(), url.path_and_query()];
    let mut whole = whole.into_iter().flat_map(str::chars);
    name.len() >= url.origin().len().min(MAX_TAB_LABEL)
        && name.chars().all(|c| whole.next() == Some(c))
        || name.chars().eq(shown::bare(url, ADDRESS_LABEL).chars())
}

impl App {
    /// What the strip calls `tab`, the tab shown when none, in `columns`
    /// cells: its page's title, else its address with its site in view,
    /// marked while it loads.
    pub(super) fn strip_name<'b>(
        &self,
        tab: Option<&Parked>,
        columns: usize,
        buffer: &'b mut [u8; STRIP_NAME],
    ) -> &'b str {
        let (loading, name, url) = match tab {
            Some(tab) => (
                tab.arriving(),
                tab.label.as_str(),
                tab.here.as_ref().map(|entry| &entry.url),
            ),
            None => (
                self.loading.is_some(),
                tab_label(self.tab_name()),
                self.current.visible_url().or(self.named_address().0),
            ),
        };
        let mark = if loading { LOADING_MARK } else { "" };
        let room = columns.saturating_sub(mark.chars().count());
        match url.filter(|url| names_url(name, url)) {
            Some(url) => {
                let shown = shown::bare(url, room.min(ADDRESS_LABEL));
                td_alloc::format_into(buffer, format_args!("{mark}{shown}")).unwrap_or_default()
            }
            None => marked(buffer, mark, name),
        }
    }

    pub(super) fn search_library(&mut self, collection: Collection) {
        if self.profile.is_err()
            || (collection == Collection::History && self.history_profile().is_none())
        {
            self.message = Some(Cow::Borrowed("unavailable in this window"));
            return;
        }
        let Some(library) = Library::new(self, collection) else {
            self.message = Some(Cow::Borrowed("no memory for the list"));
            return;
        };
        self.open_picker(Some(library));
    }

    fn edit_selected_bookmark(&mut self, place: &Place, remove: bool) {
        let Some(profile) = self.bookmark_profile() else {
            return;
        };
        let id = place.rank;
        if bookmarks::find(&profile, place.url.as_str()) != Some(id) {
            self.message = Some(Cow::Borrowed("bookmark has changed"));
        } else if remove {
            self.filing = None;
            if self.focus == Focus::Folder {
                self.focus = Focus::Page;
            }
            self.message = Some(Cow::Borrowed(match bookmarks::remove(&profile, id) {
                Forgetting::Done => "bookmark removed",
                Forgetting::Owed | Forgetting::Later => "bookmark removed, profile rewrite pending",
                Forgetting::Refused => "could not remove bookmark",
            }));
        } else {
            self.choose_folder(&profile, id);
        }
    }
    pub(super) fn drop_tab(&mut self, from: usize, x: i64, y: i64) {
        let Some(TabHit::Select(to) | TabHit::Close(to)) = self.strip().and_then(|s| s.hit(x, y))
        else {
            return;
        };
        if self.tabs.pinned(from) != self.tabs.pinned(to) {
            self.message = Some(Cow::Borrowed("pinned tabs stay at the front"));
            return;
        }
        self.show_tab(from);
        if self.tabs.active() == from {
            self.tabs.reorder(from, to);
        }
    }

    pub(super) fn toggle_pin(&mut self) {
        self.tabs.toggle_pin();
        self.message = Some(Cow::Borrowed(if self.tabs.pinned(self.tabs.active()) {
            "tab pinned"
        } else {
            "tab unpinned"
        }));
    }

    pub(super) fn can_duplicate(&self) -> bool {
        self.tabs.room()
            && self.loading.is_none()
            && self.current.visible_url().is_some()
            && self.current.posted.is_none()
            && self.current.held.is_none()
            && self.reading.is_none()
            && !self.current.doc.source
    }

    pub(super) fn duplicate_tab(&mut self) {
        if !self.can_duplicate() {
            self.message = Some(Cow::Borrowed(if self.tabs.room() {
                "this page cannot be duplicated"
            } else {
                TABS_FULL
            }));
            return;
        }
        let budget = &self.window_budget;
        let target = || {
            Some(Reference::Fetch {
                url: copy_url(budget, self.current.visible_url()?)?,
                fragment: match self.current.fragment.as_deref() {
                    Some(name) => Some(td_alloc::string_in(budget, name).ok()?),
                    None => None,
                },
            })
        };
        if let Some(reference) = target() {
            self.open_tab(reference, true, Chooser::Person);
        } else {
            self.message = Some(Cow::Borrowed(NO_ROOM_FOR_TAB));
        }
    }

    fn choices<'a>(&'a self, picker: &'a Switcher) -> impl Iterator<Item = Choice<'a>> {
        let needle = picker.query.text().trim();
        self.tabs
            .iter()
            .enumerate()
            .take(if picker.library.is_none() {
                self.tabs.len()
            } else {
                0
            })
            .filter_map(move |(index, tab)| {
                let (label, url) = match tab {
                    Some(t) => (t.label.as_str(), t.here.as_ref().map(|e| &e.url)),
                    None => (picker.title.as_str(), picker.url.as_ref()),
                };
                let matches = needle.is_empty()
                    || suggest::holds(label, needle)
                    || url.is_some_and(|url| matches_url(url, needle));
                matches.then_some(Choice {
                    index,
                    label,
                    host: url.map_or("", |url| url.destination.host.as_str()),
                })
            })
            .chain(picker.library.iter().flat_map(move |l| l.choices(needle)))
    }

    fn switcher_geometry(&self, count: usize, selected: usize) -> Option<(Panel, usize)> {
        let row = self.status().rect();
        let available = usize::try_from(row.y)
            .ok()?
            .checked_div(row.height as usize)?
            .saturating_sub(1);
        let height = count.max(1).min(available).min(PANEL_ROWS) as u32 * row.height;
        let panel = Panel::within(
            self.surface,
            Rect {
                y: row.y - i64::from(height),
                height,
                ..row
            },
        )?;
        Some((panel, (selected + 1).saturating_sub(panel.rows())))
    }

    pub(super) fn search_tabs(&mut self) {
        self.open_picker(None);
    }

    fn open_picker(&mut self, library: Option<Library>) {
        self.gesture.cancel();
        self.pressed = None;
        self.let_suggestions_go();
        if self.switcher_geometry(self.tabs.len(), 0).is_none()
            || TextEntry::new(self.surface, self.status().rect()).is_none()
        {
            self.message = Some(Cow::Borrowed("enlarge the window to search"));
            return;
        }
        let Some(mut switcher) = Switcher::new(self) else {
            self.message = Some(Cow::Borrowed("no memory to search"));
            return;
        };
        if library.is_none() {
            switcher.selected = self.tabs.active();
        }
        switcher.library = library;
        self.switcher = Some(switcher);
        self.refresh_hover();
    }

    // A clipboard request can outlive the picker. A new request can
    // replace it only after the clipboard has finished or cancelled it.
    pub(super) fn stale_search_paste(
        &mut self,
        input: Input<'_>,
        clipboard: &dyn Clipboard,
    ) -> bool {
        match input {
            Input::Key { chord: "C-v", .. } if !clipboard.pasting() => self.switcher_paste = false,
            Input::Paste(_) if std::mem::take(&mut self.switcher_paste) => {
                return !self
                    .switcher
                    .as_mut()
                    .is_some_and(|s| std::mem::take(&mut s.pending));
            }
            _ => {}
        }
        false
    }

    // Modal, like the browser menu. Do not route text to a covered editor.
    pub(super) fn switcher_input(
        &mut self,
        input: Input<'_>,
        clipboard: &mut dyn Clipboard,
    ) -> bool {
        let Some(mut picker) = self.switcher.take() else {
            return false;
        };
        self.redraw = true;
        let count = self.choices(&picker).count();
        let mut keep = true;
        let mut consumed = true;
        let mut activate = None;
        let mut edit = None;
        if let Some(list) = picker.library.as_mut() {
            match input {
                Input::Key {
                    chord: "C-Delete",
                    repeat,
                } if count > 0 => {
                    if !repeat {
                        if list.removing.is_some() {
                            edit = Some(true);
                        } else {
                            list.removing = Some(UNSCROLLED);
                            if let Some(visits) = &mut list.visits {
                                visits.scope = Scope::Page;
                            }
                        }
                    }
                }
                Input::Key {
                    chord: "C-S-d",
                    repeat: false,
                } if count > 0 && list.visits.is_none() => edit = Some(false),
                Input::Key {
                    chord: chord @ ("Tab" | "S-Tab"),
                    repeat,
                } if list.removing.is_some() && list.visits.is_some() => {
                    if !repeat {
                        if let Some(visits) = &mut list.visits {
                            visits.scope = visits.scope.next(chord == "S-Tab");
                        }
                    }
                    self.switcher = Some(picker);
                    return true;
                }
                Input::Key {
                    chord: chord @ ("Left" | "Right" | "Home" | "End"),
                    ..
                } if list.removing.is_some() => {
                    let columns = self.status().columns();
                    let step = (columns / 2).max(1);
                    let extent = list
                        .choices(picker.query.text().trim())
                        .nth(picker.selected)
                        .map(|c| (c.host.chars().count(), cut_before(c.host, columns)));
                    if let Some((len, cut)) = extent {
                        let end = len.saturating_sub(columns);
                        let at = list.removing.filter(|at| *at != UNSCROLLED);
                        list.removing = Some(match (chord, at) {
                            ("End", _) => end,
                            // What the first view cut comes first.
                            ("Right", None) if cut => 0,
                            ("Right", at) => at.unwrap_or(0).saturating_add(step).min(end),
                            ("Left", Some(at)) => at.saturating_sub(step),
                            _ => 0,
                        });
                    }
                    self.switcher = Some(picker);
                    return true;
                }
                Input::Key { .. }
                | Input::Wheel { .. }
                | Input::Paste(_)
                | Input::Pointer {
                    phase: PointerPhase::Press,
                    ..
                } => list.removing = None,
                _ => {}
            }
        }
        if let Some(remove) = edit {
            if let Some(list) = &picker.library {
                let index = self.choices(&picker).nth(picker.selected).map(|c| c.index);
                if let Some(place) = index.and_then(|i| list.rows.get(i)) {
                    if let Some(visits) = &list.visits {
                        self.remove_visit(visits, place);
                    } else {
                        self.edit_selected_bookmark(place, remove);
                    }
                }
            }
            self.refresh_hover();
            return true;
        }
        let mut changed = false;
        match input {
            Input::Key { chord, repeat } => match chord {
                "C-Delete" | "C-S-d" if picker.library.is_some() => {}
                "PageUp" | "PageDown"
                    if picker.library.as_ref().is_some_and(|l| l.visits.is_some()) =>
                {
                    let direction = if chord == "PageDown" {
                        Direction::Older
                    } else {
                        Direction::Newer
                    };
                    keep = self.read_history_picker(&mut picker, Some(direction));
                }
                "C-v" => {
                    if clipboard.paste().is_ok() {
                        picker.pending = true;
                        self.switcher_paste = true;
                    }
                }
                "Down" | "Tab" => picker.step(count, 1),
                "Up" | "S-Tab" => picker.step(count, -1),
                "Escape" | "C-S-a" if !repeat => keep = false,
                "Return" if !repeat && count > 0 => activate = Some(picker.selected),
                _ => {
                    if Self::edit(
                        &mut picker.query,
                        chord,
                        clipboard,
                        &self.window_budget,
                        &mut self.message,
                    ) == Edited::Changed
                    {
                        changed = true;
                    }
                }
            },
            Input::Paste(text) => {
                if picker.query.paste(text.lines().next().unwrap_or_default())
                    == Ok(Outcome::Changed)
                {
                    changed = true;
                }
            }
            Input::Wheel { rows, .. } => picker.step(count, rows),
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                extend,
                ..
            } => {
                if let Some(entry) = TextEntry::new(self.surface, self.status().rect())
                    .filter(|e| e.rect().contains(x, y))
                {
                    picker.query.place(entry, x, y, extend);
                } else {
                    activate = self
                        .switcher_geometry(count, picker.selected)
                        .and_then(|(panel, first)| panel.hit(x, y).map(|row| first + row));
                    keep = false;
                }
            }
            Input::Close | Input::Focus(false) | Input::Resize(_) => {
                keep = false;
                consumed = false;
            }
            Input::Focus(true) => consumed = false,
            Input::Context { .. } => keep = false,
            _ => {}
        }
        if changed {
            picker.selected = 0;
            keep = self.read_history_picker(&mut picker, None);
        }
        if let Some(at) = activate {
            let target = self.choices(&picker).nth(at).map(|c| c.index);
            if let Some(index) = target {
                self.track_field();
                if let Some(library) = &picker.library {
                    if let Some(place) = library.rows.get(index) {
                        match crate::address::address(&self.window_budget, place.url.as_str()) {
                            Ok(reference) => self.follow_address(reference, Chooser::Person),
                            Err(why) => self.address_refused(why),
                        }
                    }
                } else {
                    self.show_tab(index);
                }
                self.track_field();
            }
            keep = false;
        }
        if keep {
            self.switcher = Some(picker);
        } else {
            self.refresh_hover();
        }
        consumed
    }

    pub(super) fn switcher_paint(&mut self, canvas: &mut dyn Canvas) {
        let row = self.status().rect();
        let Some(picker) = self.switcher.as_mut() else {
            return;
        };
        let bounds = self.surface.bounds();
        if let Some(entry) = TextEntry::new(self.surface, row)
            .filter(|_| picker.library.as_ref().and_then(|l| l.removing).is_none())
        {
            picker.query.reveal(entry);
            entry.emit(
                picker.query.field(
                    match picker.library.as_ref() {
                        None => "Search tabs",
                        Some(list) if list.visits.is_none() => {
                            "Bookmarks   Ctrl+Shift+D folder   Ctrl+Delete remove"
                        }
                        Some(_) => {
                            "Search history   PageUp newer   PageDown older   Ctrl+Delete forget"
                        }
                    },
                    true,
                    true,
                ),
                bounds,
                &mut |draw| canvas.draw(draw),
            );
        }
        let Some(picker) = &self.switcher else { return };
        let selected = picker.selected;
        let count = self.choices(picker).count();
        let Some((panel, first)) = self.switcher_geometry(count, selected) else {
            return;
        };
        let columns = self.surface.width / (CELL_WIDTH * self.surface.scale.value());
        // Half the row less a cell, so the label keeps its half.
        let room = (columns / 2).saturating_sub(1).min(SITE_CELLS);
        let removing = picker.library.as_ref().and_then(|l| l.removing);
        let visits = picker.library.as_ref().and_then(|l| l.visits.as_ref());
        if let Some(offset) = removing {
            if let Some(choice) = self.choices(picker).nth(selected) {
                // First cut to keep the site, then the whole address
                // scrolled.
                let (room, skip) = match offset {
                    UNSCROLLED => (self.status().columns(), 0),
                    at => (usize::MAX, at),
                };
                let line = shown::address(choice.host, room).chars().skip(skip);
                self.status()
                    .emit(line, bounds, &mut |draw| canvas.draw(draw));
            }
        }
        let mut sites = [const { [0u8; SITE_CELLS * 4] }; PANEL_ROWS];
        let rows = self
            .choices(picker)
            .enumerate()
            .skip(first)
            .zip(&mut sites)
            .map(|((at, c), site)| Row {
                label: if removing.is_some() && at == selected {
                    visits.map_or(
                        "Ctrl+Delete again to remove   Left/Right to inspect URL",
                        |v| v.scope.prompt(),
                    )
                } else {
                    c.label
                },
                shortcut: if removing.is_some() && at == selected && visits.is_some() {
                    ""
                } else {
                    td_alloc::format_into(site, format_args!("{}", shown::address(c.host, room)))
                        .unwrap_or_default()
                },
                enabled: true,
                checked: picker.library.is_none() && self.tabs.pinned(c.index),
            });
        let empty = (count == 0).then_some(Row {
            label: if let Some(v) = visits {
                v.empty()
            } else if picker.library.is_some() {
                "No matching pages"
            } else {
                "No matching tabs"
            },
            shortcut: "",
            enabled: false,
            checked: false,
        });
        panel.emit(
            rows.chain(empty),
            selected.saturating_sub(first),
            bounds,
            &mut |draw| canvas.draw(draw),
        );
    }
}
