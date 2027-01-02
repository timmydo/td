//! Keep decoded pictures near the visible part of a long document.
use super::*;

#[derive(Default)]
pub(super) struct Window {
    active: bool,
    tight: bool,
    origin: (i64, u64),
    band: Option<((i64, u64), u32, bool)>,
    retry_after: Option<u32>,
    pub(super) scan: bool,
}

impl Window {
    pub(super) fn changed(&mut self) {
        self.band = None;
        self.scan |= self.active;
    }

    pub(super) fn laid(&mut self, needs_scan: bool) {
        self.band = None;
        self.scan = self.tight || needs_scan;
    }

    pub(super) fn inherit(&mut self) {
        // A smaller snapshot can still have deferred images.
        self.active = true;
        self.changed();
    }

    pub(super) fn cancel(&mut self) {
        self.retry_after = None;
        self.scan = false;
    }
}

impl Pictures {
    pub(super) fn needs_viewport(&self) -> bool {
        let icons = usize::from(self.inbox.icon_origin.is_some());
        self.window.active
            || self.entries.len() > td_page::inline::MAX_PICTURES
            || self.backdrops.len().saturating_sub(icons) > EAGER_BACKGROUNDS
    }

    /// Reconcile after scrolling or a change of layout, choices or
    /// answers. One viewport ahead and behind, none under pressure.
    pub fn viewport(&mut self, laid: &Laid, scroll: i64, mut let_go: impl FnMut(Dropped)) -> bool {
        self.window.scan = false;
        if self.inbox.stopped() {
            return false;
        }
        let origin = (scroll, laid.scroll_revision());
        let moved = self.window.origin != origin;
        self.window.origin = origin;
        let used = self.term.used();
        if used > self.term.limit() / 2 {
            self.window.tight = true;
        } else if moved && used < self.term.limit() / 4 {
            self.window.tight = false;
        }
        let icons = usize::from(self.inbox.icon_origin.is_some());
        self.window.active = self.needs_viewport() || (moved && self.window.tight);
        if !self.window.active {
            return false;
        }
        let band = (origin, laid.want.pictures, self.window.tight);
        if self.window.band == Some(band) {
            return false;
        }
        self.window.band = Some(band);
        let retry = self
            .window
            .retry_after
            .is_some_and(|n| laid.want.pictures >= n);
        if retry {
            self.window.retry_after = None;
        }
        let y = scroll as f64 / laid.want.density();
        let ahead = if self.window.tight {
            0.0
        } else {
            laid.want.height
        };
        let (top, bottom) = (y - ahead, y + laid.want.height + ahead);
        for entry in self.entries.iter_mut() {
            entry.near = None;
        }
        for (node, rect, fixed) in laid.replaced_rects() {
            let Some(at) = self.picture_index(laid.tree(), node) else {
                continue;
            };
            if let Some(entry) = self.entries.get_mut(at) {
                let near = fixed || (rect.y <= bottom && rect.y + rect.height >= top);
                entry.near = Some(near || entry.near == Some(true));
            }
        }

        let mut complete = true;
        if self.backdrops.len() > icons {
            for background in self.backdrops.iter_mut().skip(icons) {
                background.near = false;
            }
            let mut work = MAX_URL_WORK;
            laid.background_urls_in(top, bottom, |sheet, _, text| {
                let Ok(sheet) = sheet.map(u16::try_from).transpose() else {
                    return true;
                };
                match self.named(sheet, text, &mut work) {
                    Some(Named::Before(Some(at))) => {
                        if let Some(b) = self.backdrops.get_mut(at) {
                            b.near = true;
                        }
                    }
                    None => complete = false,
                    _ => {}
                }
                complete
            });
        }

        let pending = |at: usize, entry: &Entry| {
            entry.event == Some(true)
                || self.repaint_at == Some(at)
                || self
                    .choices
                    .get(at)
                    .is_some_and(|c| c.out() || c.arrived.is_some())
                || self.agains.get(at).is_some_and(|a| a.arrived.is_some())
        };
        let releasable =
            |state: &State| matches!(state, State::Shown {inline,..} if !inline.is_painted());
        let mut releases = self
            .entries
            .iter()
            .enumerate()
            .filter(|(at, entry)| {
                entry.near != Some(true) && releasable(&entry.state) && !pending(*at, entry)
            })
            .count();
        if complete {
            releases += self
                .backdrops
                .iter()
                .skip(icons)
                .filter(|b| !b.near && releasable(&b.state))
                .count();
        }
        // A jump can move hundreds of pictures at once. Send one item
        // down the renderer lane even when the release list won't fit.
        let mut batch = if releases > 1 {
            td_alloc::BudgetVec::with_capacity(&self.term, releases).ok()
        } else {
            None
        };
        let mut removed = 0;
        let mut reconcile =
            |state: &mut State,
             near: bool,
             size: Option<&mut Option<td_page::inline::NaturalSize>>| {
                if near {
                    if matches!(state, State::Refused(Why::Away))
                        || (retry && matches!(state, State::Refused(Why::Room)))
                    {
                        *state = State::Wanted;
                        return true;
                    }
                    return false;
                }
                match state {
                    State::Wanted | State::Refused(Why::Room) => {
                        *state = State::Refused(Why::Away);
                    }
                    // Do not charge the lifetime SVG read and paint
                    // allowances again on each return to the same drawing.
                    State::Shown { inline, .. }
                        if !inline.is_painted() && (batch.is_some() || removed == 0) =>
                    {
                        if let Some(size) = size {
                            *size = Some(inline.natural_size());
                        }
                        if let State::Shown { inline, .. } =
                            std::mem::replace(state, State::Refused(Why::Away))
                        {
                            let alone = match batch.as_mut() {
                                Some(all) => all.push_within_capacity(inline).err(),
                                None => Some(inline),
                            };
                            if let Some(one) = alone {
                                let_go(Dropped::Inline(one));
                            }
                            removed += 1;
                        }
                    }
                    _ => {}
                }
                false
            };
        let mut changed = false;
        for (at, entry) in self.entries.iter_mut().enumerate() {
            if pending(at, entry) {
                continue;
            }
            if reconcile(
                &mut entry.state,
                entry.near == Some(true),
                Some(&mut entry.size),
            ) {
                self.next = self.next.min(at);
                changed = true;
            }
        }
        if complete {
            for (at, b) in self.backdrops.iter_mut().enumerate().skip(icons) {
                if reconcile(&mut b.state, b.near, None) {
                    self.backdrop_next = self.backdrop_next.min(at);
                    changed = true;
                }
            }
        }
        if let Some(all) = batch.filter(|a| !a.is_empty()) {
            let_go(Dropped::Inlines(all));
        }
        if removed != 0 {
            // The old layout may still hold fitted copies while the
            // newly visible pictures decode. Retry once on its successor.
            self.came = self.came.saturating_add(1);
            self.window.retry_after = Some(self.came);
        }
        changed || removed != 0
    }
}
