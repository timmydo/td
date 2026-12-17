//! Tab controls and the window-local switcher.
use super::*;
use td_ui::chrome::{Panel, Row, PANEL_ROWS};

const QUERY: usize = 256;

pub(super) struct Switcher {
    query: EntryModel,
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
        let bytes = url.map_or(0, |url| address_bytes(url, None));
        Some(Self {
            _charge: budget.charge(QUERY + bytes).ok()?,
            title: td_alloc::BudgetString::copy(budget, tab_label(app.tab_name())).ok()?,
            url: match url {
                Some(url) => Some(copy_url(budget, url)?),
                None => None,
            },
            pending: false,
            query: EntryModel::new_in(QUERY, budget).ok()?,
            selected: 0,
        })
    }

    fn step(&mut self, count: usize, direction: isize) {
        let n = count.max(1);
        self.selected = (self.selected + direction.rem_euclid(n as isize) as usize) % n;
    }
}

struct Choice<'a> {
    index: usize,
    label: &'a str,
    host: &'a str,
}

impl App {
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
            .filter_map(move |(index, tab)| {
                let (label, url) = match tab {
                    Some(t) => (t.label.as_str(), t.here.as_ref().map(|e| &e.url)),
                    None => (picker.title.as_str(), picker.url.as_ref()),
                };
                let matches = needle.is_empty()
                    || suggest::holds(label, needle)
                    || url.is_some_and(|url| {
                        let mut buf = [0; td_url::MAX_URL];
                        td_alloc::format_into(
                            &mut buf,
                            format_args!("{}{}", url.origin(), url.path_and_query()),
                        )
                        .is_ok_and(|name| suggest::holds(name, needle))
                    });
                matches.then_some(Choice {
                    index,
                    label,
                    host: url.map_or("", |url| url.destination.host.as_str()),
                })
            })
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
        self.gesture.cancel();
        self.pressed = None;
        self.let_suggestions_go();
        if self.switcher_geometry(self.tabs.len(), 0).is_none()
            || TextEntry::new(self.surface, self.status().rect()).is_none()
        {
            self.message = Some(Cow::Borrowed("enlarge the window to search tabs"));
            return;
        }
        let Some(mut switcher) = Switcher::new(self) else {
            self.message = Some(Cow::Borrowed("no memory to search tabs"));
            return;
        };
        switcher.selected = self.tabs.active();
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
        match input {
            Input::Key { chord, repeat } => match chord {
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
                        picker.selected = 0;
                    }
                }
            },
            Input::Paste(text) => {
                if picker.query.paste(text.lines().next().unwrap_or_default())
                    == Ok(Outcome::Changed)
                {
                    picker.selected = 0;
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
        if let Some(at) = activate {
            let target = self.choices(&picker).nth(at).map(|c| c.index);
            if let Some(index) = target {
                self.track_field();
                self.show_tab(index);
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
        if let Some(entry) = TextEntry::new(self.surface, row) {
            picker.query.reveal(entry);
            entry.emit(
                picker.query.field("Search tabs", true, true),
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
        let rows = self.choices(picker).skip(first).map(|c| Row {
            label: c.label,
            shortcut: if c.host.len() < columns / 2 {
                c.host
            } else {
                ""
            },
            enabled: true,
            checked: self.tabs.pinned(c.index),
        });
        let empty = (count == 0).then_some(Row {
            label: "No matching tabs",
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
