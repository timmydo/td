//! Only a direct navigation with one explicit HTML media type can run
//! script. Held markup, reader pages and pages of our own bypass this path.
use super::{measure_of, App, Click, Cow, Dropped, NodeId, Renderer, Target};
use crate::{document::script::Pending, fetch::Reply};
use td_page::{page::Laid, pipeline::Page};

pub(super) fn admit(reply: &Reply) -> bool {
    let mut html = false;
    for (name, value) in &reply.headers {
        if name.eq_ignore_ascii_case("content-security-policy")
            || name.eq_ignore_ascii_case("content-security-policy-report-only")
            || name.eq_ignore_ascii_case("content-range")
        {
            return false;
        }
        if name.eq_ignore_ascii_case("content-type") {
            if html
                || !value
                    .split(';')
                    .next()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/html"))
            {
                return false;
            }
            html = true;
        }
    }
    html
}

pub(super) struct ClickTask {
    task: Pending,
    action: Action,
    x: i64,
    y: i64,
}

impl ClickTask {
    pub(super) fn cancel(self, renderer: &Renderer) {
        self.task.cancel(renderer);
    }
}

enum Action {
    Link(NodeId, bool),
    Plain,
    None,
}

// A link or control under an overlay is never the default action of
// a click on that overlay, even when link_at found it by its text.
fn on_path(laid: &Laid, mut target: NodeId, link: NodeId) -> bool {
    let doc = laid.tree().document();
    loop {
        if target == link {
            return true;
        }
        let Some(parent) = doc.node(target).and_then(|n| n.parent()) else {
            return false;
        };
        target = parent;
    }
}

impl App {
    fn script_hit(&mut self, x: i64, y: i64) -> Option<NodeId> {
        let pane = self.pane();
        let (laid, measure) =
            measure_of(&self.current.doc, &mut self.current.measure, &self.renderer)?;
        if !pane.rect.contains(x, y) {
            return None;
        }
        self.current
            .view
            .node_at(&laid, measure, &pane, x, y)
            .or_else(|| Some(laid.tree().document().root()))
    }

    pub(super) fn link_on_path(&mut self, at: usize, x: i64, y: i64) -> bool {
        let Some(hit) = self.script_hit(x, y) else {
            return false;
        };
        let Some(laid) = self.current.laid() else {
            return false;
        };
        self.current
            .view
            .ring(laid)
            .get(at)
            .is_some_and(|(node, _)| on_path(laid, hit, *node))
    }

    pub(super) fn script_click(&mut self, click: Click<Target>, x: i64, y: i64) {
        if self.current.click.is_some() {
            return;
        }
        let Some(hit) = self.script_hit(x, y) else {
            return;
        };
        let Some(laid) = self.current.laid() else {
            return;
        };
        let action = match click {
            Click::Plain => Action::Plain,
            Click::Activate(Target::Link(at, behind)) => self
                .current
                .view
                .ring(laid)
                .get(at)
                .filter(|(node, _)| on_path(laid, hit, *node))
                .map_or(Action::None, |(node, _)| Action::Link(*node, behind)),
            Click::Activate(Target::Image(..)) => Action::None,
        };
        let Some(script) = self.current.doc.script.as_ref() else {
            return;
        };
        if !script.running() {
            self.script_default(action, x, y);
            return;
        }
        if self.loading.is_some() {
            return;
        }
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let Some(task) = script.dispatch(&self.renderer, page, self.want(), hit) else {
            self.message = Some(Cow::Borrowed("script busy or out of memory"));
            return;
        };
        if let Some(relayout) = self.current.relayout.take() {
            self.cancel_relayout(relayout);
            self.current.again = true;
        }
        self.current.click = Some(ClickTask { task, action, x, y });
    }

    fn script_default(&mut self, action: Action, x: i64, y: i64) {
        let click = match action {
            Action::Plain => Click::Plain,
            Action::None => return,
            Action::Link(node, behind) => {
                let Some(hit) = self.script_hit(x, y) else {
                    return;
                };
                let Some(laid) = self.current.laid() else {
                    return;
                };
                if !on_path(laid, hit, node) {
                    return;
                }
                let Some(at) = self.current.view.index_of(laid, node) else {
                    return;
                };
                Click::Activate(Target::Link(at, behind))
            }
        };
        self.activate(click, x, y);
    }

    pub(super) fn stop_click(&mut self) -> bool {
        let Some(click) = self.current.click.take() else {
            return false;
        };
        click.cancel(&self.renderer);
        if let Some(script) = self.current.doc.script.as_mut() {
            script.stop(&self.renderer)
        }
        true
    }

    pub(super) fn settle_click(&mut self) {
        let Some(made) = self
            .current
            .click
            .as_ref()
            .and_then(|click| click.task.take())
        else {
            return;
        };
        self.redraw = true;
        let Ok((page, prevented)) = made else {
            self.stop_click();
            self.message = Some(Cow::Borrowed("script stopped"));
            return;
        };
        let Some(ClickTask { action, x, y, .. }) = self.current.click.take() else {
            return;
        };
        let safe = match page {
            Some(page) => self.publish(page, &action),
            None => true,
        };
        if safe && !prevented {
            self.script_default(action, x, y)
        }
    }

    fn publish(&mut self, page: Page, action: &Action) -> bool {
        let pane = self.pane();
        let Some(old) = self.current.doc.page_mut() else {
            self.renderer.let_go(Dropped::Page(page));
            return false;
        };
        // A changed form or base URL must not redirect a person's action.
        // A control press on a changed tree requires a new gesture.
        let safe = old.tree.base() == page.tree.base()
            && match action {
                Action::Link(node, _) => old.tree.href(*node).is_some(),
                _ => true,
            };
        let title = page.tree.title();
        let title = (!title.is_empty())
            .then(|| td_alloc::string_in(&page.budget, title).ok())
            .flatten();
        self.renderer
            .let_go(Dropped::Page(std::mem::replace(old, page)));
        self.current.doc.title = title;
        self.current.kept = false;
        self.current.measure = None;
        self.current.field = None;
        self.current.forms.edit(None);
        self.current.picking = None;
        self.current.find_refused = false;
        self.gesture.cancel();
        let view = &mut self.current.view;
        view.focus = None;
        view.selection = None;
        view.hits = None;
        view.at = 0;
        if let Some(laid) = self.current.doc.page().and_then(|page| page.laid.as_ref()) {
            view.clamp(laid, &pane);
        }
        self.show_title();
        self.refresh_hover();
        safe
    }
}
