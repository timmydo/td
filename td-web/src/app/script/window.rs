//! Only the window moves focus or the viewport. A task can ask once for
//! each, and loses its turn as soon as the person acts again.
use super::{measure_of, App, NodeId};
use crate::app::Focus;
use td_js_web::{FocusRequest, WindowRequests, WindowState};
use td_page::controls;

mod scroll;

impl App {
    pub(in crate::app) fn revoke_window_requests(&mut self) {
        if let Some(task) = self.current.task.as_mut() {
            task.allow_window_requests = false;
        }
        if let Some(load) = self.loading.as_mut() {
            load.allow_window_requests = false;
        }
    }

    pub(super) fn public_focus(&self) -> Option<NodeId> {
        if self.focus != Focus::Page || self.window_blurred || self.blocked_by_prompt() {
            return None;
        }
        let node = self.focused()?;
        let tree = &self.current.doc.page()?.tree;
        (self.focused_control().is_none() || tree.public(node).is_some()).then_some(node)
    }

    pub(super) fn window_state(&self) -> WindowState {
        let scale = self.pane().density();
        WindowState {
            active: self.public_focus(),
            x: self.current.view.x as f64 / scale,
            y: self.current.view.y as f64 / scale,
        }
    }

    fn button_without_default(&self, id: NodeId, prevented: bool) -> bool {
        self.current.doc.page().is_some_and(|page| {
            let tree = &page.tree;
            controls::press(tree.document(), id).is_some_and(|press| {
                !controls::disabled(tree, id)
                    && (prevented
                        || press == controls::Press::Nothing
                        || controls::form_owner(tree, id).is_none())
            })
        })
    }

    // Check the original target once cancellation is known, before a
    // handler that removes or disables itself publishes the new tree.
    pub(super) fn allows_click_request(&self, click: &super::Hit, prevented: bool) -> bool {
        match click.action {
            super::Action::Plain => !click.hold_input,
            super::Action::Link(id, false) | super::Action::Forwarded(id) => {
                self.button_without_default(id, prevented)
                    || prevented
                        && self
                            .current
                            .doc
                            .page()
                            .is_some_and(|p| p.tree.href(id).is_some())
            }
            super::Action::Link(_, true) => false,
            super::Action::Label(_) => false,
        }
    }

    pub(super) fn window_available(&self) -> bool {
        self.live_edit()
            && self.focus == Focus::Page
            && !self.window_blurred
            && self.menu.is_none()
            && self.switcher.is_none()
            && !self.gesture.held()
            && self.pressed.is_none()
            && (self.current.view.focus.is_none()
                || self.public_focus().is_some()
                || self
                    .focused()
                    .is_some_and(|id| self.button_without_default(id, false)))
            && self.current.field.as_ref().is_none_or(|field| {
                field.draft.is_none() && !field.password && Some(field.node) == self.public_focus()
            })
    }

    pub(in crate::app) fn apply_window_requests(&mut self, requests: WindowRequests) {
        if requests == WindowRequests::default() || !self.window_available() {
            return;
        }
        let old = (self.current.view.x, self.current.view.y);
        let focus = self.focused();
        if let Some(request) = requests.focus {
            self.request_focus(request);
        }
        let after_focus = (self.current.view.x, self.current.view.y);
        if old != after_focus || requests.scroll.is_some() {
            self.current.inner.wheel = Default::default();
        }
        if let Some(request) = requests.scroll {
            if old != after_focus {
                self.position_sticky_boxes();
            }
            self.request_scroll(request);
        }
        if focus != self.focused() {
            self.discard_page_keys();
            self.current.keyboard_focus = false;
            self.track_field();
            self.redraw = true;
        }
        if old != after_focus || after_focus != (self.current.view.x, self.current.view.y) {
            self.refresh_hover();
            self.redraw = true;
        }
    }

    fn request_focus(&mut self, request: FocusRequest) {
        let (node, prevent_scroll) = match request {
            FocusRequest::Blur(id) => {
                if self.public_focus() == Some(id) {
                    self.current.view.focus = None;
                }
                return;
            }
            FocusRequest::Focus(id, prevent) => (id, prevent),
        };
        let pane = self.pane();
        let Some((laid, measure)) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)
        else {
            return;
        };
        let laid = self.current.inner.over(&laid);
        let tree = laid.tree();
        if tree.href(node).is_none()
            && (tree.public(node).is_none() || controls::disabled(tree, node))
        {
            return;
        }
        let view = &mut self.current.view;
        let Some(at) = view.index_of(laid, node) else {
            return;
        };
        if view.focus == Some(at) {
            return;
        }
        view.selection = None;
        if prevent_scroll {
            view.focus = Some(at);
        } else {
            view.focus_entry(laid, measure, &pane, at);
            view.clamp(laid, &pane);
        }
    }
}
