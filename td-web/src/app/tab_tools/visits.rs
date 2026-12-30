//! Read a page of recent history at a time. A search that misses can
//! continue at the next poll, without keeping earlier batches alive.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Scope {
    Page,
    Host,
    Hour,
}

impl Scope {
    pub(super) fn next(self, reverse: bool) -> Self {
        match (self, reverse) {
            (Self::Page, false) | (Self::Hour, true) => Self::Host,
            (Self::Host, false) | (Self::Page, true) => Self::Hour,
            (Self::Hour, false) | (Self::Host, true) => Self::Page,
        }
    }

    pub(super) fn prompt(self) -> &'static str {
        match self {
            Self::Page => "Forget page   Tab changes scope   Ctrl+Delete confirms",
            Self::Host => "Forget host   Tab changes scope   Ctrl+Delete confirms",
            Self::Hour => "Forget last hour   All hosts   Ctrl+Delete confirms",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Direction {
    Older,
    Newer,
}

pub(super) struct Visits {
    revision: u64,
    offset: usize,
    total: usize,
    pending: Option<Direction>,
    pub(super) scope: Scope,
}

impl Visits {
    pub(super) fn new(profile: &Profile) -> Self {
        Self {
            revision: history::revision(profile),
            offset: 0,
            total: 0,
            pending: None,
            scope: Scope::Page,
        }
    }

    fn adjacent(&self, direction: Direction) -> Option<usize> {
        match direction {
            Direction::Older => self
                .offset
                .checked_add(history::BATCH)
                .filter(|&at| at < self.total),
            Direction::Newer => self.offset.checked_sub(history::BATCH),
        }
    }

    pub(super) fn empty(&self) -> &'static str {
        if self.pending.is_some() {
            "Searching history"
        } else if self.offset > 0 {
            "No older matches   PageUp for newer visits"
        } else if self.total > history::BATCH {
            "No newer matches   PageDown for older visits"
        } else {
            "No matching pages"
        }
    }
}

const CHANGED: &str = "history changed, open search again";
const ROOM: &str = "no memory for the list";

impl Library {
    pub(super) fn read_visits(
        &mut self,
        app: &App,
        needle: &str,
        direction: Option<Direction>,
    ) -> Result<bool, &'static str> {
        let Some(visits) = self.visits.as_mut() else {
            return Ok(false);
        };
        let profile = app.profile.as_ref().map_err(|_| CHANGED)?;
        if app.private || visits.revision != history::revision(profile) {
            return Err(CHANGED);
        }
        visits.offset = if let Some(direction) = direction {
            let Some(next) = visits.adjacent(direction) else {
                return Ok(false);
            };
            next
        } else {
            0
        };
        self.rows.clear();
        let budget = &app.window_budget;
        let mut full = false;
        visits.total = history::recent(profile, visits.offset, |url, value| {
            if full {
                return;
            }
            let Some((_, title)) = history::visits_and_title(value) else {
                return;
            };
            if !needle.is_empty() && !suggest::holds(title, needle) && !suggest::holds(url, needle)
            {
                return;
            }
            full = (|| {
                self.rows.try_push(Place {
                    label: td_alloc::BudgetString::copy(budget, title)?,
                    url: td_alloc::BudgetString::copy(budget, url)?,
                    rank: 0,
                })
            })()
            .is_err();
        });
        if full {
            return Err(ROOM);
        }
        let direction = direction.unwrap_or(Direction::Older);
        visits.pending = if self.rows.is_empty() && visits.adjacent(direction).is_some() {
            Some(direction)
        } else {
            None
        };
        Ok(true)
    }
}

impl App {
    pub(in crate::app) fn history_picker_pending(&self) -> bool {
        self.pending_history_page().is_some()
    }

    fn pending_history_page(&self) -> Option<Direction> {
        self.switcher
            .as_ref()?
            .library
            .as_ref()?
            .visits
            .as_ref()?
            .pending
    }

    pub(in crate::app) fn poll_history_picker(&mut self) {
        let Some(direction) = self.pending_history_page() else {
            return;
        };
        let Some(mut picker) = self.switcher.take() else {
            return;
        };
        if self.read_history_picker(&mut picker, Some(direction)) {
            self.switcher = Some(picker);
        }
        self.redraw = true;
    }

    pub(super) fn read_history_picker(
        &mut self,
        picker: &mut Switcher,
        direction: Option<Direction>,
    ) -> bool {
        let Some(list) = picker.library.as_mut() else {
            return true;
        };
        match list.read_visits(self, picker.query.text().trim(), direction) {
            Ok(changed) => {
                if changed {
                    picker.selected = 0;
                }
                true
            }
            Err(why) => {
                self.message = Some(Cow::Borrowed(why));
                self.refresh_hover();
                false
            }
        }
    }

    pub(super) fn remove_visit(&mut self, visits: &Visits, place: &Place) {
        let Ok(profile) = &self.profile else {
            return;
        };
        if self.private || visits.revision != history::revision(profile) {
            self.message = Some(Cow::Borrowed(CHANGED));
            return;
        }
        let which = match visits.scope {
            Scope::Page => history::Remove::Page(place.url.as_str()),
            Scope::Host => history::Remove::Host(place.url.as_str()),
            Scope::Hour => history::Remove::Since(cookies::now().saturating_sub(3600)),
        };
        let (count, result) = history::remove(profile, &self.window_budget, which);
        if result != Forgetting::Refused && count > 0 {
            self.let_suggestions_go();
            fetch::cache::Cache::retire(&mut self.page_cache);
            self.discard_history_lists();
        }
        self.message = Some(match (count, result) {
            (_, Forgetting::Refused) => Cow::Borrowed("could not forget history"),
            (_, Forgetting::Owed | Forgetting::Later) => {
                Cow::Borrowed("history removed, profile rewrite pending")
            }
            (0, _) => Cow::Borrowed("no matching visits"),
            (1, _) => Cow::Borrowed("forgot 1 page of the history"),
            (many, _) => status_message(
                &self.window_budget,
                format_args!("forgot {many} pages of the history"),
                "forgot matching pages",
            ),
        });
    }
}
