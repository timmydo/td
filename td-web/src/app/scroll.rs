//! A private view of the displayed layout. The render lane, printing
//! and reader extraction continue to use the immutable original.
use super::*;
use td_page::page::{BoxPosition, ScrollPort};

pub(super) type Saved = BudgetShared<td_alloc::BudgetVec<BoxPosition>>;

#[derive(Default)]
pub(super) struct Inner {
    pub(super) wheel: Wheel,
    pub(super) shown: Option<Laid>,
    held: Option<Saved>,
    changed: Option<td_alloc::BudgetVec<NodeId>>,
    pub(super) omitted: bool,
    save_failed: bool,
    pub(super) refused: bool,
}

impl Inner {
    pub(super) fn over<'a>(&'a self, base: &'a Laid) -> &'a Laid {
        self.shown.as_ref().unwrap_or(base)
    }

    pub(super) fn save(&self, budget: &Budget) -> Result<Option<Saved>, td_alloc::BudgetError> {
        let Some(view) = self.shown.as_ref() else {
            return self.held.as_ref().map(BudgetShared::try_clone).transpose();
        };
        let moved = view.box_positions(budget)?;
        if moved.is_empty() {
            Ok(None)
        } else {
            Ok(Some(BudgetShared::new(budget, moved)?))
        }
    }

    // A low-memory relayout drops the old page before the new one.
    // Release our references before handing it to the render lane.
    pub(super) fn suspend(&mut self, memory: &Budget) {
        match self.save(memory) {
            Ok(held) => self.held = held,
            Err(_) => self.save_failed = true,
        }
        // Only a layout replacement needs storage outside the ports.
        while let Some(id) = self.shown.as_mut().and_then(Laid::take_element_scroll) {
            if self.changed.is_none() {
                self.changed = td_alloc::BudgetVec::new(memory).ok();
            }
            if !self.changed.as_mut().is_some_and(|ids| {
                ids.contains(&id) || ids.len() < script::MAX_WAITING && ids.try_push(id).is_ok()
            }) {
                self.omitted = true;
                break;
            }
        }
        self.shown = None;
    }

    pub(super) fn take_element_scroll(&mut self) -> Option<NodeId> {
        self.changed
            .as_mut()
            .and_then(|ids| ids.pop())
            .or_else(|| self.shown.as_mut()?.take_element_scroll())
    }

    pub(super) fn install(&mut self, page: &pipeline::Page, saved: Option<Saved>, window: &Budget) {
        self.held = saved;
        self.update(page, window);
    }

    pub(super) fn update(&mut self, page: &pipeline::Page, window: &Budget) {
        let Some(base) = page.laid.as_ref() else {
            return;
        };
        if self.shown.is_some() {
            self.suspend(window);
        }
        if std::mem::take(&mut self.save_failed) {
            self.refused = true;
            return;
        }
        let positions = self.held.as_ref().map_or(&[][..], |s| s.as_slice());
        match base.with_box_scrolling(&page.budget, positions, None) {
            Ok(view) => {
                self.held = None;
                self.refused = false;
                self.shown = view.box_scrolling().then_some(view);
            }
            Err(_) => self.refused = true,
        }
    }

    pub(super) fn reveal<'a>(
        &'a mut self,
        base: &'a Laid,
        measure: &mut Measure,
        place: text::Place,
    ) -> &'a Laid {
        if let Some(view) = self.shown.as_mut() {
            view.reveal_in_boxes(measure, place);
        }
        self.over(base)
    }

    pub(super) fn focus(
        &mut self,
        view: &mut View,
        measure: &mut Measure,
        pane: &Pane,
        before: (i64, i64),
    ) {
        let (Some(laid), Some(at)) = (self.shown.as_mut(), view.focus) else {
            return;
        };
        let Some(&(link, line)) = view.ring(laid).get(at) else {
            return;
        };
        if let Some(place) = view::first_place(laid, link, line as usize) {
            laid.reveal_in_boxes(measure, place);
        } else {
            laid.reveal_element(link);
        }
        (view.x, view.y) = before;
        view.focus_entry(laid, measure, pane, at);
    }

    pub(super) fn match_found(
        &mut self,
        view: &mut View,
        measure: &mut Measure,
        pane: &Pane,
        before: (i64, i64),
    ) {
        let Some(laid) = self.shown.as_mut() else {
            return;
        };
        if let Some(hit) = view.hits().get(view.at).copied() {
            laid.reveal_in_boxes(measure, hit.end);
            laid.reveal_in_boxes(measure, hit.start);
            (view.x, view.y) = before;
            view.show_hit(laid, measure, pane);
        }
    }
}

impl App {
    pub(super) fn scroll_inside(&mut self, dx: i64, dy: i64, keyboard: bool) -> Option<ScrollPort> {
        if self.current.inner.shown.is_none() || (dx == 0 && dy == 0) {
            return None;
        }
        let pane = self.pane();
        let view = &self.current.view;
        let focus = if keyboard { self.focused() } else { None };
        let at = self
            .pointer
            .filter(|&(x, y)| pane.rect.contains(x, y))
            .map(|(x, y)| view.point(&pane, x, y));
        let laid = self.current.inner.shown.as_mut()?;
        let scale = pane.density();
        let port = laid.scroll_from(
            focus,
            at,
            view.frame(&pane).scroll(),
            dx as f64 / scale,
            dy as f64 / scale,
        );
        if keyboard && port.is_some() {
            self.redraw = true;
            self.refresh_hover();
        }
        port
    }
}

// The first eighth moves with the input. Ease the rest to a stop.
const FRAME_MS: u64 = 16;
const GLIDE_MS: u64 = 112;

#[derive(Default)]
pub(super) struct Wheel {
    vertical: Glide,
    horizontal: Glide,
}

#[derive(Default)]
struct Glide {
    port: Option<ScrollPort>,
    pending: i64,
    remaining: i64,
    time: u64,
    last: u64,
}

impl Glide {
    fn add(&mut self, port: Option<ScrollPort>, pixels: i64) {
        let distance = self.remaining.saturating_add(self.pending);
        if self.port != port || distance.signum() != pixels.signum() {
            *self = Self::default();
        }
        self.port = port;
        self.pending = self.pending.saturating_add(pixels);
    }

    fn wait(&self, now: u64) -> Option<u64> {
        if self.pending != 0 {
            return Some(1);
        }
        (self.remaining != 0).then(|| {
            let elapsed = now.saturating_sub(self.last);
            FRAME_MS.min(self.time).saturating_sub(elapsed)
        })
    }

    fn step(&mut self, now: u64) -> i64 {
        // Only travel already pending at the last poll can be overdue.
        let pixels = self.advance(now);
        if self.pending != 0 {
            if self.remaining == 0 {
                self.last = now;
            }
            self.remaining = self
                .remaining
                .saturating_add(std::mem::take(&mut self.pending));
            self.time = GLIDE_MS;
        }
        pixels
    }

    fn advance(&mut self, now: u64) -> i64 {
        if self.remaining == 0 {
            return 0;
        }
        let elapsed = now.saturating_sub(self.last);
        if elapsed < FRAME_MS.min(self.time) {
            return 0;
        }
        self.last = now;
        // Distance left follows the square of time left. A late turn
        // catches up in one paint, including the last whole pixel.
        let left = self.time.saturating_sub(elapsed);
        let next = (i128::from(self.remaining) * i128::from(left).pow(2)
            / i128::from(self.time).pow(2)) as i64;
        self.time = left;
        std::mem::replace(&mut self.remaining, next) - next
    }
}

impl Wheel {
    pub(super) fn wait(&self, now: u64) -> Option<u64> {
        self.vertical
            .wait(now)
            .into_iter()
            .chain(self.horizontal.wait(now))
            .min()
    }

    fn axis(&mut self, vertical: bool) -> &mut Glide {
        if vertical {
            &mut self.vertical
        } else {
            &mut self.horizontal
        }
    }
}

impl App {
    fn move_pixels(&mut self, port: Option<ScrollPort>, dx: i64, dy: i64) -> bool {
        let pane = self.pane();
        if let Some(at) = port {
            let scale = pane.density();
            return self
                .current
                .inner
                .shown
                .as_mut()
                .is_some_and(|laid| laid.scroll_port(at, dx as f64 / scale, dy as f64 / scale));
        }
        let Some((laid, view)) = self.current.shown_view() else {
            return false;
        };
        let before = (view.x, view.y);
        view.scroll(laid, &pane, dy, dx);
        before != (view.x, view.y)
    }

    pub(super) fn wheel_scroll(&mut self, rows: isize, columns: isize) {
        let pane = self.pane();
        let down = (rows as i64).saturating_mul(pane.line);
        let across = (columns as i64)
            .saturating_mul(ACROSS)
            .saturating_mul(pane.inset);
        for (vertical, pixels) in [(true, down), (false, across)] {
            if pixels == 0 {
                continue;
            }
            let first = if self.gesture.held() || pixels.unsigned_abs() < 8 {
                pixels
            } else {
                pixels / 8
            };
            let (dx, dy) = if vertical { (0, first) } else { (first, 0) };
            let port = self.scroll_inside(dx, dy, false);
            let moved = port.is_some() || self.move_pixels(None, dx, dy);
            let glide = self.current.inner.wheel.axis(vertical);
            if moved && first != pixels {
                glide.add(port, pixels - first);
            } else {
                *glide = Glide::default();
            }
            self.position_sticky_boxes();
        }
        self.refresh_hover();
        self.reselect();
    }

    pub(super) fn advance_wheel(&mut self, now: u64) {
        if self.current.laid().is_none() {
            return;
        }
        let mut changed = false;
        for vertical in [true, false] {
            let glide = self.current.inner.wheel.axis(vertical);
            let pixels = glide.step(now);
            if pixels == 0 {
                continue;
            }
            let port = glide.port;
            let (dx, dy) = if vertical { (0, pixels) } else { (pixels, 0) };
            if self.move_pixels(port, dx, dy) {
                changed = true;
            } else {
                *self.current.inner.wheel.axis(vertical) = Glide::default();
            }
        }
        if changed {
            self.refresh_hover();
            self.interaction_changed();
            self.redraw = true;
        }
    }
}
