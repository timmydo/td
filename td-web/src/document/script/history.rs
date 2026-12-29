//! Only the current same-document address and traversal counts pass to
//! the window. The renderer retains the state objects and other URLs.
use crate::address::MAX_URL;
use td_alloc::{Budget, BudgetShared, BudgetVec, Charge};
use td_js_web::HistoryState;
use td_page::view::Anchor;
use td_url::Url;

const ENTRIES: usize = 64;

pub struct Cursor {
    pub url: Url,
    pub revision: u64,
    pub entry: u64,
    pub pushes: u64,
    pub back: usize,
    pub forward: usize,
    pub fragment_entry: bool,
    _held: Charge,
}

pub struct Position {
    pub current: BudgetShared<Cursor>,
    pub fragment: Option<String>,
}

impl Position {
    pub(super) fn capture(state: HistoryState<'_>, origin: &str, budget: &Budget) -> Option<Self> {
        if state.url.len() > MAX_URL {
            return None;
        }
        let (address, fragment) = state
            .url
            .split_once('#')
            .map_or((state.url, None), |(u, f)| (u, Some(f)));
        let url = crate::address::parse(budget, address).ok()?;
        let held = budget
            .charge(url.retained_bytes() + fragment.map_or(0, |s| s.len().max(8)))
            .ok()?;
        if url.origin() != origin || address.strip_prefix(origin) != Some(url.path_and_query()) {
            return None;
        }
        let fragment = fragment
            .map(|s| td_alloc::string_in(budget, s))
            .transpose()
            .ok()?;
        let (url, _parsed) = url.into_charged();
        Some(Self {
            current: BudgetShared::new(
                budget,
                Cursor {
                    url,
                    revision: state.revision,
                    entry: state.entry,
                    pushes: state.pushes,
                    back: state.back,
                    forward: state.forward,
                    fragment_entry: state.fragment_entry,
                    _held: held,
                },
            )
            .ok()?,
            fragment,
        })
    }

    pub(super) fn changed(
        old: Option<&Cursor>,
        state: Option<HistoryState<'_>>,
        budget: &Budget,
    ) -> Option<Option<Self>> {
        match (old, state) {
            (Some(old), Some(s)) if old.revision != s.revision => {
                Some(Some(Self::capture(s, old.url.origin(), budget)?))
            }
            (None, None) | (Some(_), Some(_)) => Some(None),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Scroll {
    pub anchor: Option<Anchor>,
    pub x: i64,
    pub y: i64,
}

pub enum Step {
    Traverse(i32),
    Fragment(BudgetShared<Cursor>, td_alloc::BudgetString),
}

pub struct History {
    pub position: Position,
    saved: BudgetVec<(u64, Scroll)>,
    pub queued: Option<Step>,
}

impl History {
    pub(super) fn new(p: Position, budget: &Budget) -> Option<Self> {
        Some(Self {
            position: p,
            saved: td_alloc::BudgetVec::with_capacity(budget, ENTRIES).ok()?,
            queued: None,
        })
    }

    pub fn advance(&mut self, next: Position, top: Scroll) -> Option<Scroll> {
        let from = self.position.current.entry;
        let to = next.current.entry;
        // The traversal handler can itself branch. Entry numbers are
        // never reused, so retain recent anchors regardless of depth.
        self.position = next;
        if from == to {
            return None;
        }
        // Revisit an entry by identity. A new branch may use the same
        // depth as a discarded forward entry.
        if let Some(i) = self.saved.iter().position(|(key, _)| *key == from) {
            self.saved.remove(i);
        }
        if self.saved.len() >= ENTRIES {
            self.saved.remove(0);
        }
        let _ = self.saved.push_within_capacity((from, top));
        self.saved
            .iter()
            .find_map(|(key, spot)| (*key == to).then_some(*spot))
    }
}
