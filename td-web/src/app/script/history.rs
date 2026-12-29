//! The window decides when a local step takes precedence over a network
//! history entry. The renderer owns traversal and the event handlers.
use super::{App, Cow, Event, Follow};
use crate::app::{Focus, Motion};
use crate::document::script::history::{Position, Scroll, Step};
use td_page::text;

impl App {
    // Let the active renderer task finish before a local step. Cancelling
    // a click here would also discard the session that owns the entries.
    pub(in crate::app) fn queue_history_key(&mut self, chord: &str) -> bool {
        let motion = match chord {
            "M-Left" => Motion::Back,
            "M-Right" => Motion::Forward,
            _ => return false,
        };
        if self.current.task.is_none() || self.blocked_by_prompt() || !self.script_step(motion) {
            return false;
        }
        self.message = None;
        true
    }

    pub(in crate::app) fn script_delta(&self, motion: Motion) -> Option<i32> {
        let shown = self
            .reading
            .as_ref()
            .map_or(&self.current, |(page, _)| page);
        let history = shown
            .doc
            .script
            .as_ref()
            .filter(|s| s.running())
            .and_then(|s| s.history.as_ref())?;
        match motion {
            Motion::Back if history.position.current.back != 0 => Some(-1),
            Motion::Forward if history.position.current.forward != 0 => Some(1),
            _ => None,
        }
    }

    pub(in crate::app) fn script_step(&mut self, motion: Motion) -> bool {
        let Some(delta) = self.script_delta(motion) else {
            return false;
        };
        if self.current.picking.is_some() || self.importing.is_some() {
            return true;
        }
        self.let_pending_go();
        self.end_loading();
        self.leave_reader();
        self.focus = Focus::Page;
        self.let_suggestions_go();
        self.show_address();
        self.post_step(Step::Traverse(delta));
        true
    }

    pub(in crate::app) fn script_fragment(&mut self, fragment: &str) -> bool {
        let Some(history) = self
            .current
            .doc
            .script
            .as_ref()
            .filter(|s| s.running())
            .and_then(|s| s.history.as_ref())
        else {
            return false;
        };
        let address = &history.position.current;
        let url = &address.url;
        let name = td_js_web::escaped_fragment(fragment, self.renderer.budget())
            .ok()
            .flatten()
            .filter(|name| {
                url.origin().len() + url.path_and_query().len() + 1 + name.len()
                    <= crate::address::MAX_URL
            });
        if let Some((cursor, name)) = address.try_clone().ok().zip(name) {
            self.post_step(Step::Fragment(cursor, name));
        } else {
            self.message = Some(Cow::Borrowed("fragment not opened"));
            self.show_address();
        }
        true
    }

    fn post_step(&mut self, step: Step) {
        if self.current.task.is_some() {
            if let Some(history) = self
                .current
                .doc
                .script
                .as_mut()
                .and_then(|s| s.history.as_mut())
            {
                history.queued = Some(step);
            }
        } else {
            self.run_step(step);
        }
    }

    pub(super) fn run_step(&mut self, step: Step) {
        let event = match step {
            Step::Traverse(delta) => Event::Traverse(delta),
            Step::Fragment(cursor, name) => {
                if self.current.visible_url() != Some(&cursor.url) {
                    self.message = Some(Cow::Borrowed("fragment not opened"));
                    self.redraw = true;
                    return;
                }
                if self.current.fragment.as_deref() == Some(name.as_str()) {
                    self.show_fragment();
                    self.show_address();
                    self.redraw = true;
                    return;
                }
                Event::Fragment(name)
            }
        };
        self.post_background(event, Follow::default())
    }

    pub(super) fn publish_history(&mut self, mut position: Position, top: Scroll) {
        self.discard_draft();
        self.menu = None;
        self.current.excerpt = None;
        let Some(history) = self
            .current
            .doc
            .script
            .as_mut()
            .and_then(|s| s.history.as_mut())
        else {
            return;
        };
        let pushed = position.current.pushes != history.position.current.pushes;
        let moved = position.current.entry != history.position.current.entry;
        let hash = position.current.fragment_entry
            && (moved || position.fragment != self.current.fragment);
        if pushed {
            self.forward.clear();
        }
        self.current.fragment = position.fragment.take();
        let saved = history.advance(position, top);
        if saved.is_some() || moved && !pushed {
            self.current.inner.wheel = Default::default();
        }
        if let Some(spot) = saved {
            let pane = self.pane();
            if let Some((laid, view)) = self.current.shown_view() {
                view.x = spot.x;
                view.y = spot.y;
                if let Some(anchor) = spot.anchor.and_then(|a| {
                    Some(td_page::view::Anchor {
                        place: text::revive(laid, a.place)?,
                        ..a
                    })
                }) {
                    view.restore(laid, &pane, anchor);
                } else {
                    view.clamp(laid, &pane);
                }
            }
        } else if hash {
            self.show_fragment();
        } else if moved && !pushed {
            self.current.view.home();
        }
        if self.focus != Focus::Address {
            self.show_address();
        }
        self.show_title();
        self.refresh_hover();
        self.redraw = true;
    }
}
