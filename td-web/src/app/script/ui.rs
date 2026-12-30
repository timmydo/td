//! Nonblocking notifications for a single document. Only the click and
//! key paths can run browser actions.
use super::{keys, App, Cow, Event, Follow, NodeId};
use td_alloc::BudgetVec;
use td_js_web::{UiEvent as Data, UiInterest, UiKind as Kind};

pub(in crate::app) const MAX_WAITING: usize = 64;

#[derive(Clone, Copy)]
struct Notice {
    target: NodeId,
    kind: Kind,
    data: Data,
}

#[derive(Default)]
pub(in crate::app) struct Ui {
    queue: Option<BudgetVec<Notice>>,
    pub(super) down: keys::Down,
    focused: Option<NodeId>,
    scroll: (i64, i64),
    hover: Option<(NodeId, (i64, i64))>,
    press: Option<NodeId>,
    modifiers: (bool, bool),
    pressed_link: Option<(usize, NodeId)>,
    changed: bool,
    suppress_default: bool,
}

impl Ui {
    // Never let the index captured by a press point to a different link.
    pub(super) fn publish_press(
        &mut self,
        old: &td_page::pipeline::Page,
        new: &td_page::pipeline::Page,
        view: &td_page::view::View,
    ) -> bool {
        if self.press.is_none() {
            return false;
        }
        self.changed = true;
        self.suppress_default |= !self.pressed_link.is_some_and(|(at, id)| {
            old.tree.href(id).is_some()
                && old.tree.href(id) == new.tree.href(id)
                && old.tree.same_base(&new.tree)
                && new
                    .laid
                    .as_ref()
                    .and_then(|laid| view.ring(laid).get(at))
                    .is_some_and(|(node, _)| *node == id)
        });
        true
    }

    pub(super) fn changed_address(&mut self) {
        self.suppress_default |= self.press.is_some();
    }

    pub(in crate::app) fn old_anchor(&self) -> bool {
        self.press.is_some() && self.changed
    }

    pub(super) fn waiting(&self) -> usize {
        self.queue.as_ref().map_or(0, |q| q.len())
    }
}

impl App {
    fn interest(&self) -> UiInterest {
        self.current
            .doc
            .script
            .as_ref()
            .map_or_else(UiInterest::default, |script| script.watch.ui)
    }

    pub(super) fn listens(&self, kind: Kind) -> bool {
        self.interest().has(kind)
    }

    pub(super) fn accepts_ui(&self) -> bool {
        self.live_edit() && !self.window_blurred && self.menu.is_none() && self.switcher.is_none()
    }

    fn notice(&mut self, target: NodeId, kind: Kind, data: Data) {
        if !self.listens(kind) || !self.accepts_ui() {
            return;
        }
        let queue = &mut self.current.ui.queue;
        if queue.is_none() {
            *queue = BudgetVec::new(&self.window_budget).ok();
        }
        let notice = Notice { target, kind, data };
        let queued = queue.as_mut().is_some_and(|queue| {
            if kind == Kind::Scroll
                && queue
                    .iter()
                    .any(|n| n.kind == Kind::Scroll && n.target == target)
            {
                return true;
            }
            if matches!(kind, Kind::MouseMove | Kind::PointerMove) {
                if let Some(old) = queue
                    .iter_mut()
                    .rev()
                    .take_while(|n| {
                        n.target == target && matches!(n.kind, Kind::MouseMove | Kind::PointerMove)
                    })
                    .find(|n| n.kind == kind)
                {
                    *old = notice;
                    return true;
                }
            }
            queue.len() < MAX_WAITING && queue.try_push(notice).is_ok()
        });
        if !queued {
            self.notice_omitted();
        }
    }

    fn notice_omitted(&mut self) {
        self.message = Some(Cow::Borrowed("page busy: some input events omitted"));
        self.redraw = true;
    }

    pub(super) fn next_notice(&mut self, before: &mut usize) -> Option<Event> {
        let interest = self.interest();
        let queue = self.current.ui.queue.as_mut()?;
        while *before > 0 {
            let notice = queue.remove(0)?;
            *before -= 1;
            if interest.has(notice.kind) {
                return Some(Event::Ui(notice.target, notice.kind, notice.data));
            }
        }
        None
    }

    fn pump_ui(&mut self) {
        if self.current.task.is_none() && self.accepts_ui() {
            let mut count = self.current.ui.waiting();
            if let Some(event) = self.next_notice(&mut count) {
                self.post_background(event, Follow::default());
            }
        }
    }

    pub(in crate::app) fn observe_input(&mut self) {
        use Kind::*;
        if !self.accepts_ui() {
            self.current.ui.down = keys::Down::default();
            return;
        }
        if self.current.laid().is_some() {
            if std::mem::take(&mut self.current.inner.omitted) && self.listens(Scroll) {
                self.notice_omitted();
            }
            while let Some(id) = self.current.inner.take_element_scroll() {
                self.notice(id, Scroll, Data::default());
            }
        }
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let root = page.tree.document().root();
        let focus = self.public_focus();
        let old = core::mem::replace(&mut self.current.ui.focused, focus);
        if old != focus {
            self.current.ui.down = keys::Down::default();
            if let Some(previous) = old {
                self.notice(previous, Blur, Data::default());
                self.notice(previous, FocusOut, Data::default());
            }
            if let Some(current) = focus {
                self.notice(current, Focus, Data::default());
                self.notice(current, FocusIn, Data::default());
            }
        }
        let pos = (self.current.view.x, self.current.view.y);
        if self.current.ui.scroll != pos {
            self.current.ui.scroll = pos;
            self.notice(root, Scroll, Data::default());
        }
        if self.current.ui.hover.is_none() && self.watches_motion() {
            self.current.ui.hover = self
                .pointer
                .and_then(|p| self.event_target(p).map(|id| (id, p)));
        }
        self.pump_ui();
    }

    fn position(&self, (x, y): (i64, i64)) -> Data {
        let pane = self.pane();
        let frame = pane.frame(0, 0);
        let (page_x, page_y) = self.current.view.point(&pane, x, y);
        Data {
            client_x: x.saturating_sub(frame.x) as f64 / pane.density(),
            client_y: y.saturating_sub(frame.y) as f64 / pane.density(),
            page_x,
            page_y,
            ..Data::default()
        }
    }

    fn event_target(&mut self, at: (i64, i64)) -> Option<NodeId> {
        let target = self.script_hit(at.0, at.1)?;
        let doc = self.current.doc.page()?.tree.document();
        let node = doc.node(target)?;
        if node.element().is_some() || target == doc.root() {
            Some(target)
        } else {
            node.parent()
        }
    }

    pub(in crate::app) fn page_wheel(&mut self, rows: isize, columns: isize) {
        if !self.listens(Kind::Wheel) || !self.accepts_ui() {
            return;
        }
        let Some(at) = self
            .pointer
            .or_else(|| self.current.ui.hover.map(|(_, at)| at))
        else {
            return;
        };
        let Some(target) = self.event_target(at) else {
            return;
        };
        let data = Data {
            delta_y: rows as f64,
            delta_x: columns as f64,
            ..self.position(at)
        };
        self.notice(target, Kind::Wheel, data);
        self.pump_ui();
    }

    // Keep the most recent position even while the toolkit's hover signal
    // is suspended by a drag.
    pub(in crate::app) fn mouse_moved(&mut self, at: Option<(i64, i64)>, drag: bool) {
        if !self.accepts_ui() {
            return;
        }
        let press = self.current.ui.press;
        if drag && (press.is_none() || !self.gesture.held())
            || press.is_some() && !drag && at.is_none()
        {
            return;
        }
        if !self.watches_motion() {
            self.current.ui.hover = None;
            return;
        }
        self.track_motion(at, drag);
    }

    fn watches_motion(&self) -> bool {
        use Kind::*;
        let interest = self.interest();
        [
            MouseMove,
            PointerMove,
            PointerOver,
            PointerEnter,
            MouseOver,
            MouseEnter,
            PointerOut,
            MouseOut,
            PointerLeave,
            MouseLeave,
            Wheel,
        ]
        .into_iter()
        .any(|k| interest.has(k))
    }

    fn track_motion(&mut self, at: Option<(i64, i64)>, drag: bool) {
        use Kind::*;
        let old = self.current.ui.hover;
        if !drag && at.is_some() && at == old.map(|(_, p)| p) {
            return;
        }
        let new = at.and_then(|p| self.event_target(p).map(|node| (node, p)));
        self.current.ui.hover = new;
        let Some(pos) = at.or_else(|| old.map(|(_, point)| point)) else {
            return;
        };
        let mut data = self.position(pos);
        if self.current.ui.press.is_some() {
            let (shift, ctrl) = self.current.ui.modifiers;
            data.buttons = 1;
            data.shift = shift;
            data.ctrl = ctrl;
        }
        let previous = old.map(|(id, _)| id);
        let next = new.map(|(id, _)| id);
        if previous != next {
            if let Some(id) = previous {
                self.pair(id, PointerOut, MouseOut, data);
                self.crossed(id, next, false, data);
            }
            if let Some(id) = next {
                self.pair(id, PointerOver, MouseOver, data);
                self.crossed(id, previous, true, data);
            }
        }
        if let Some(id) = next {
            self.pair(id, PointerMove, MouseMove, data);
        }
        self.pump_ui();
    }

    fn pair(&mut self, id: NodeId, pointer: Kind, mouse: Kind, data: Data) {
        self.notice(id, pointer, Data { button: -1, ..data });
        self.notice(id, mouse, data);
    }

    fn crossed(&mut self, id: NodeId, other: Option<NodeId>, entering: bool, data: Data) {
        use Kind::*;
        let (pointer, mouse) = if entering {
            (PointerEnter, MouseEnter)
        } else {
            (PointerLeave, MouseLeave)
        };
        if !self.listens(pointer) && !self.listens(mouse) {
            return;
        }
        let Some(laid) = self.current.laid() else {
            return;
        };
        let doc = laid.tree().document();
        let mut path = [id; MAX_WAITING];
        let mut n = 0;
        let mut cursor = Some(id);
        while let Some(node) = cursor {
            if node == doc.root() || other.is_some_and(|other| super::on_path(laid, other, node)) {
                break;
            }
            let Some(slot) = path.get_mut(n) else {
                self.message = Some(Cow::Borrowed("page busy: some input events omitted"));
                self.redraw = true;
                break;
            };
            *slot = node;
            n += 1;
            cursor = doc.node(node).and_then(|n| n.parent());
        }
        let Some(path) = path.get_mut(..n) else {
            return;
        };
        if entering {
            path.reverse();
        }
        for &id in path.iter() {
            self.pair(id, pointer, mouse, data);
        }
    }

    pub(in crate::app) fn mouse_pressed(
        &mut self,
        at: (i64, i64),
        shift: bool,
        ctrl: bool,
        link: Option<usize>,
    ) {
        // The compositor may send focus only after the press.
        let ui = &mut self.current.ui;
        ui.down = keys::Down::default();
        ui.press = None;
        ui.pressed_link = None;
        ui.suppress_default = false;
        ui.changed = false;
        ui.modifiers = (shift, ctrl);
        if !self.accepts_ui() {
            return;
        }
        let Some(target) = self.event_target(at) else {
            return;
        };
        self.current.ui.pressed_link = link.and_then(|at| {
            let laid = self.current.laid()?;
            let node = self.current.view.ring(laid).get(at)?.0;
            Some((at, node))
        });
        self.current.ui.press = Some(target);
        let data = Data {
            buttons: 1,
            shift,
            ctrl,
            ..self.position(at)
        };
        self.notice(target, Kind::PointerDown, data);
        self.notice(target, Kind::MouseDown, data);
        self.pump_ui();
    }

    pub(super) fn take_click(&mut self, at: (i64, i64)) -> (Data, bool) {
        let (shift, ctrl) = std::mem::take(&mut self.current.ui.modifiers);
        let suppress = std::mem::take(&mut self.current.ui.suppress_default);
        (
            Data {
                shift,
                ctrl,
                ..self.position(at)
            },
            suppress,
        )
    }

    pub(in crate::app) fn mouse_released(&mut self, at: Option<(i64, i64)>) {
        let Some(target) = self.current.ui.press.take() else {
            return;
        };
        if let Some((id, pos)) = at.and_then(|pos| self.event_target(pos).map(|id| (id, pos))) {
            let (shift, ctrl) = self.current.ui.modifiers;
            let data = Data {
                shift,
                ctrl,
                ..self.position(pos)
            };
            if self.current.ui.changed && id != target {
                self.gesture.cancel();
            }
            self.notice(id, Kind::PointerUp, data);
            self.notice(id, Kind::MouseUp, data);
        } else {
            self.gesture.cancel();
            self.notice(target, Kind::PointerCancel, Data::default());
        }
        self.pump_ui();
    }
}
