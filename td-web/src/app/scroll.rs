//! A private view of the displayed layout. The render lane, printing
//! and reader extraction continue to use the immutable original.
use super::*;
use td_page::page::BoxPosition;

pub(super) type Saved = BudgetShared<td_alloc::BudgetVec<BoxPosition>>;

#[derive(Default)]
pub(super) struct Inner {
    pub(super) shown: Option<Laid>,
    held: Option<Saved>,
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
        self.shown = None;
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
    pub(super) fn scroll_inside(&mut self, dx: i64, dy: i64, keyboard: bool) -> bool {
        if self.current.inner.shown.is_none() || (dx == 0 && dy == 0) {
            return false;
        }
        let pane = self.pane();
        let view = &self.current.view;
        let focus = if keyboard { self.focused() } else { None };
        let at = self
            .pointer
            .filter(|&(x, y)| pane.rect.contains(x, y))
            .map(|(x, y)| view.point(&pane, x, y));
        let Some(laid) = self.current.inner.shown.as_mut() else {
            return false;
        };
        let scale = pane.density();
        let changed = laid.scroll_from(
            focus,
            at,
            view.frame(&pane).scroll(),
            dx as f64 / scale,
            dy as f64 / scale,
        );
        if changed {
            self.redraw = true;
            self.refresh_hover();
        }
        changed
    }
}
