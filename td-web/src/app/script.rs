//! Only a direct navigation with one explicit HTML media type can run
//! script. Held markup, reader pages and pages of our own bypass this path.
use super::{measure_of, App, Click, Cow, Dropped, NodeId, Renderer, Target};
use crate::{
    document::script::{Event, Grant, Pending, Update},
    fetch::Reply,
};
use td_page::{page::Laid, pipeline::Page};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Download(usize),
    Socket(usize),
    Request,
    Timer,
    Image,
    Sheet,
}

fn turn(
    next: &mut usize,
    download: Option<usize>,
    socket: Option<usize>,
    request: bool,
    timer: bool,
    image: bool,
    sheet: bool,
) -> Option<Turn> {
    let ready = [
        download.map(Turn::Download),
        socket.map(Turn::Socket),
        request.then_some(Turn::Request),
        timer.then_some(Turn::Timer),
        image.then_some(Turn::Image),
        sheet.then_some(Turn::Sheet),
    ];
    for offset in 0..ready.len() {
        let index = (*next + offset) % ready.len();
        if let Some(&Some(event)) = ready.get(index) {
            *next = (index + 1) % ready.len();
            return Some(event);
        }
    }
    None
}

pub(super) fn cancel_request(doc: &super::Document) {
    if let Some(script) = doc.script.as_ref() {
        script.sockets.cancel();
        script.downloads.cancel();
        if let Some(sheet) = &script.sheet {
            sheet.cancel();
        }
        if let Some(request) = &script.request {
            request.cancel();
        }
    }
}

mod destinations;
mod edits;
mod forms;
mod history;
mod keys;
mod ui;
mod window;
pub(super) use edits::edit_queue_full;
use edits::{Edit, Edits};
use keys::Keys;
pub(super) use ui::{Ui, MAX_WAITING};

pub(super) fn admit(reply: &Reply, budget: &td_alloc::Budget, mut grant: Grant) -> Option<Grant> {
    if reply.status != 200 {
        return None;
    }
    let mut html = false;
    for (name, value) in &reply.headers {
        if name.eq_ignore_ascii_case("content-range") {
            return None;
        }
        if name.eq_ignore_ascii_case("content-type") {
            if html
                || !value
                    .split(';')
                    .next()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/html"))
            {
                return None;
            }
            html = true;
        }
    }
    if !html {
        return None;
    }
    for (name, value) in &reply.headers {
        if name.eq_ignore_ascii_case("content-security-policy") {
            if grant.policy.is_none() {
                grant.policy = Some(td_js_web::script::Policy::new(budget).ok()?);
            }
            // One that does not read stays refused, and so does the page.
            // Its markup is parsed all the same, to say so if it has a script.
            if !grant.policy.as_mut()?.header(value) {
                break;
            }
        }
    }
    Some(grant)
}

pub(super) struct PageTask {
    allow_window_requests: bool,
    task: Pending,
    origin: Origin,
}

impl super::Field {
    pub(super) fn changed(&self) -> bool {
        self.before_edit
            .as_ref()
            .is_some_and(|start| start.as_str() != self.entry.text())
    }
}

enum Origin {
    Click(Hit),
    Reset(NodeId),
    // A timer, worker reply or keydown can finish after more input.
    Background(Follow),
}

#[derive(Default)]
struct Follow {
    click: Option<Hit>,
    keys: Keys,
    edits: Edits,
}

struct Hit {
    data: td_js_web::UiEvent,
    before: usize,
    driven: bool,
    // Keep this even if a timer cancels the control's default action.
    hold_input: bool,
    target: NodeId,
    action: Action,
    x: i64,
    y: i64,
}

impl PageTask {
    // A later gesture cannot authorize a request from a superseded click.
    fn background(&mut self) -> Option<&mut Follow> {
        if matches!(self.origin, Origin::Click(_)) {
            self.origin = Origin::Background(Follow::default());
        }
        match &mut self.origin {
            Origin::Background(next) => Some(next),
            _ => None,
        }
    }

    pub(super) fn cancel(self, renderer: &Renderer) {
        self.task.cancel(renderer);
    }
}

enum Action {
    Link(NodeId, bool),
    // Keep the pointer hit fixed while the control receives its own click.
    Label(NodeId),
    Forwarded(NodeId),
    Plain,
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
            .node_at(self.current.inner.over(&laid), measure, &pane, x, y)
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
        let (data, suppress_default) = self.take_click((x, y));
        if self.window_blurred || self.menu.is_some() || self.switcher.is_some() {
            return;
        }
        let Some(hit) = self.script_hit(x, y) else {
            return;
        };
        let Some(laid) = self.current.laid() else {
            return;
        };
        let click = if suppress_default {
            Click::Plain
        } else {
            click
        };
        let action = match click {
            Click::Plain => Action::Plain,
            Click::Activate(Target::Link(at, behind)) => self
                .current
                .view
                .ring(laid)
                .get(at)
                .filter(|(node, _)| on_path(laid, hit, *node))
                .map_or(Action::Plain, |(node, _)| Action::Link(*node, behind)),
            Click::Activate(Target::Label(id)) if self.label_target(hit) == Some(id) => {
                Action::Label(id)
            }
            Click::Activate(Target::Image(..) | Target::Label(_)) => Action::Plain,
        };
        let intended = match action {
            Action::Link(node, _) | Action::Label(node) | Action::Forwarded(node) => node,
            Action::Plain => hit,
        };
        let click = Hit {
            data,
            before: self.current.ui.waiting(),
            driven: self.driven,
            hold_input: td_page::controls::ringed(laid.tree().document(), intended),
            target: hit,
            action,
            x,
            y,
        };
        if let Some(running) = self.current.task.as_mut() {
            if let Origin::Background(queued) = &mut running.origin {
                queued.click = Some(click);
            }
            return;
        }
        self.post_click(click)
    }

    fn label_target(&self, hit: NodeId) -> Option<NodeId> {
        let laid = self.current.laid()?;
        let id = crate::forms::labelled(laid.tree(), hit)?;
        self.current.view.index_of(laid, id)?;
        Some(id)
    }

    fn post_click(&mut self, click: Hit) {
        if self.blocked_by_prompt() {
            return;
        }
        let Some(script) = self.current.doc.script.as_ref() else {
            return;
        };
        if !script.running() {
            self.script_default(click);
            return;
        }
        if self.loading.is_some() {
            return;
        }
        if let Some(field) = self
            .current
            .field
            .as_mut()
            .filter(|f| f.changed() && f.node != click.target)
        {
            field.before_edit = None;
            let node = field.node;
            self.post_background(
                Event::Change(node),
                Follow {
                    click: Some(click),
                    ..Follow::default()
                },
            );
            return;
        }
        self.allow_location = self.location_available() || self.location_click(&click);
        let Some(page) = self.current.doc.page() else {
            return;
        };
        // Form activation also validates and dispatches submit.
        let form = match click.action {
            Action::Link(id, _) | Action::Forwarded(id) => {
                td_page::controls::ringed(page.tree.document(), id)
            }
            _ => false,
        };
        if !form && !self.listens(td_js_web::UiKind::Click) {
            return self.script_default(click);
        }
        let Some(task) = script.dispatch(
            &self.renderer,
            page,
            (self.current.pictures.as_ref(), self.current.fonts.as_ref()),
            self.want(),
            (
                self.current.view.frame(&self.pane()).scroll(),
                self.window_state(),
                self.current.inner.shown.as_ref(),
            ),
            Event::Click(
                match click.action {
                    Action::Forwarded(id) => id,
                    _ => click.target,
                },
                match click.action {
                    Action::Link(id, _) | Action::Forwarded(id) => Some(id),
                    Action::Label(_) | Action::Plain => None,
                },
                click.data,
            ),
        ) else {
            self.redraw = true;
            self.message = Some(Cow::Borrowed("script busy or out of memory"));
            return;
        };
        if let Some(relayout) = self.current.relayout.take() {
            self.cancel_relayout(relayout);
            self.current.again = true;
        }
        self.current.task = Some(PageTask {
            allow_window_requests: self.window_available(),
            task,
            origin: Origin::Click(click),
        });
    }

    fn script_default(&mut self, hit: Hit) {
        let driven = hit.driven;
        let (x, y) = (hit.x, hit.y);
        let click = match hit.action {
            Action::Plain => Click::Plain,
            Action::Label(node) | Action::Forwarded(node) => {
                if self.script_hit(x, y) != Some(hit.target)
                    || self.label_target(hit.target) != Some(node)
                {
                    return;
                }
                if matches!(hit.action, Action::Label(_)) && self.live_edit() {
                    return self.post_click(Hit {
                        action: Action::Forwarded(node),
                        ..hit
                    });
                }
                Click::Activate(Target::Label(node))
            }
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
        // A script can end after the seam's turn: the click stays the seam's.
        let was = std::mem::replace(&mut self.driven, driven);
        self.activate(click, x, y);
        self.driven = was;
    }

    // Ordinary input overtakes an old click. Finish background tasks
    // without replaying obsolete input or default actions.
    pub(super) fn discard_page_keys(&mut self) {
        self.current.ui.down = keys::Down::default();
        if let Some(PageTask {
            origin: Origin::Background(follow),
            ..
        }) = self.current.task.as_mut()
        {
            follow.keys = Keys::default();
        }
    }

    pub(super) fn supersede_click(&mut self) {
        self.current.ui.down = keys::Down::default();
        if let Some(queued) = self.current.task.as_mut().and_then(PageTask::background) {
            queued.click = None;
            queued.keys = Keys::default();
        }
    }

    pub(super) fn stop_task(&mut self) -> bool {
        let Some(task) = self.current.task.take() else {
            return false;
        };
        task.cancel(&self.renderer);
        self.stop_script();
        true
    }

    pub(super) fn stop_script(&mut self) {
        self.current.ui = Ui::default();
        if let Some(script) = self.current.doc.script.as_mut() {
            script.stop(&self.renderer)
        }
    }

    fn blocked_by_prompt(&self) -> bool {
        self.passkey.is_some()
            || self.current.pending.is_some()
            || self.current.picking.is_some()
            || self.importing.is_some()
    }

    pub(super) fn warn_script(&self) -> bool {
        if !self.script
            || self.blocked_by_prompt()
            || !matches!(self.focus, super::Focus::Page | super::Focus::Address)
        {
            return false;
        }
        self.script_activity()
            .is_some_and(|watch| watch.slow(self.clock.now()))
    }

    pub(super) fn script_activity(&self) -> Option<&crate::document::script::Activity> {
        if let Some(loading) = &self.loading {
            loading.activity.as_deref()
        } else if self.current.task.is_some() {
            self.current.doc.script.as_ref().map(|s| &*s.activity)
        } else {
            None
        }
    }

    fn observation_wait(&self) -> Option<u64> {
        let script = self.current.doc.script.as_ref()?;
        if !script.watch.active {
            return None;
        }
        script.observation_wait(
            self.want(),
            self.current.view.frame(&self.pane()).scroll(),
            self.current
                .inner
                .shown
                .as_ref()
                .map_or(0, Laid::scroll_revision),
        )
    }

    fn image_ready(&self) -> bool {
        self.current
            .doc
            .script
            .as_ref()
            .is_some_and(|s| s.watch.images && s.running())
            && self
                .current
                .pictures
                .as_ref()
                .is_some_and(super::Pictures::has_event)
    }

    pub(super) fn timer_wait(&self) -> Option<u64> {
        let script = self.current.doc.script.as_ref()?;
        if self.current.task.is_some()
            || self.current.relayout.is_some()
            || self.current.again
            || self.blocked_by_prompt()
            || self.loading.is_some()
            || self.gesture.held()
            || self.pressed.is_some()
            || self.current.laid().is_none()
        {
            return None;
        }
        if self.image_ready()
            || script.running() && script.history.as_ref().is_some_and(|h| h.queued.is_some())
        {
            return Some(0);
        }
        let next = script
            .timer_wait()
            .into_iter()
            .chain(self.observation_wait())
            .min();
        if script.request.is_some()
            || script.sheet.is_some()
            || script.sockets.active()
            || script.downloads.active()
        {
            Some(next.unwrap_or(u64::MAX).min(super::LOADING_WAIT_MS))
        } else {
            next
        }
    }

    pub(super) fn schedule_timer(&mut self) {
        let Some(_) = self.timer_wait() else {
            return;
        };
        let observe = self.observation_wait() == Some(0);
        let image = self.image_ready();
        let doc = &mut self.current.doc;
        let Some(script) = doc.script.as_mut() else {
            return;
        };
        if let Some(step) = script.history.as_mut().and_then(|h| h.queued.take()) {
            self.run_step(step);
            return;
        }
        if observe && !script.watch.last {
            self.post_background(Event::Observe, Follow::default());
            return;
        }
        let timer = script.timer_wait() == Some(0);
        let socket = script.sockets.poll(
            &self.slots,
            doc.url.as_ref(),
            &self.fetcher,
            &self.blocking,
            self.current.tally.as_ref(),
        );
        let request_ready = script.request.as_mut().is_some_and(|request| {
            request.ready(
                &self.renderer,
                doc.url.as_ref(),
                &self.slots,
                &self.fetcher,
                &self.blocking,
                self.current.tally.as_ref(),
                &self.cookies,
            )
        });
        let sheet_ready = script.sheet.as_mut().is_some_and(|sheet| {
            sheet.ready(
                &self.renderer,
                doc.url.as_ref(),
                script.resources.as_ref(),
                &self.slots,
                &self.fetcher,
                &self.blocking,
                self.current.tally.as_ref(),
                &self.cookies,
            )
        });
        let event = match turn(
            &mut script.next_turn,
            script.downloads.poll(),
            socket,
            request_ready,
            timer,
            image,
            sheet_ready,
        ) {
            Some(Turn::Download(i)) => Event::Download(i),
            Some(Turn::Socket(i)) => Event::Socket(i),
            Some(Turn::Request) => {
                let Some(request) = script.request.take() else {
                    return;
                };
                request.handoff(&mut script.downloads);
                Event::Request(request)
            }
            Some(Turn::Timer) => Event::Timer,
            Some(Turn::Sheet) => {
                let Some(sheet) = script.sheet.take() else {
                    return;
                };
                Event::Sheet(sheet)
            }
            Some(Turn::Image) => {
                let Some((node, loaded)) = self
                    .current
                    .pictures
                    .as_mut()
                    .and_then(super::Pictures::take_event)
                else {
                    return;
                };
                Event::Image(node, loaded)
            }
            None if observe => Event::Observe,
            None => return,
        };
        if let Event::Socket(i) = &event {
            self.redraw |= script.sockets.blocked(*i);
        }
        self.post_background(event, Follow::default())
    }

    pub(super) fn finish_key_prompt(
        &mut self,
        answer: Option<td_alloc::BudgetShared<super::passkey::Answer>>,
    ) {
        self.passkey = None;
        self.redraw = true;
        self.post_background(Event::Passkey(answer), Follow::default());
    }

    fn post_background(&mut self, event: Event, follow: Follow) {
        let Some(script) = self.current.doc.script.as_ref() else {
            return;
        };
        let Some(page) = self.current.doc.page() else {
            return;
        };
        self.allow_location = self.location_available()
            && follow.click.is_none()
            && !matches!(event, Event::Reset(..));
        let origin = match &event {
            Event::Reset(form, _) => Origin::Reset(*form),
            _ => Origin::Background(follow),
        };
        let scroll = self.current.view.frame(&self.pane()).scroll();
        if let Some(task) = script.dispatch(
            &self.renderer,
            page,
            (self.current.pictures.as_ref(), self.current.fonts.as_ref()),
            self.want(),
            (
                scroll,
                self.window_state(),
                self.current.inner.shown.as_ref(),
            ),
            event,
        ) {
            if let Some(relayout) = self.current.relayout.take() {
                self.cancel_relayout(relayout);
                self.current.again = true;
            }
            let allow_window_requests = self.window_available()
                && matches!(&origin,
                Origin::Background(next) if next.click.is_none());
            self.current.task = Some(PageTask {
                task,
                origin,
                allow_window_requests,
            });
        } else {
            self.stop_script();
            self.message = Some(Cow::Borrowed("script stopped: render queue or memory full"));
            self.redraw = true;
        }
    }

    fn same_display(&self, page: &Page) -> bool {
        let current = &self.current;
        let view = &current.view;
        let Some(old) = current.doc.page() else {
            return false;
        };
        let (Some(before), Some(after)) = (current.shown(), &page.laid) else {
            return false;
        };
        !current.inner.refused
            && old.rung == page.rung
            && old.notes == page.notes
            && page.tree.title().is_empty()
            && current.doc.title.is_none()
            && current.field.is_none()
            && !current.find_refused
            && view.focus.is_none()
            && view.selection.is_none()
            && view.hits.is_none()
            && self.hover.is_none()
            && self.hover_image.is_none()
            && td_page::paint::same_text_in_frame(before, after, &view.frame(&self.pane()))
    }

    pub(super) fn settle_task(&mut self) {
        if self.current.task.is_some() && self.blocked_by_prompt() {
            self.stop_task();
            return;
        }
        let Some(made) = self
            .current
            .task
            .as_ref()
            .and_then(|running| running.task.take())
        else {
            return;
        };
        let Ok(Update {
            window,
            controls_only,
            submission,
            passkey,
            direct,
            watch,
            history,
            navigation,
            sockets,
            downloads,
            page,
            images_changed,
            sheets_changed,
            sheet,
            prevented,
            next,
            request,
        }) = made
        else {
            self.stop_task();
            self.redraw = true;
            // The tally names a terminal memory failure and the site panel.
            self.message = if self
                .current
                .tally
                .as_ref()
                .is_some_and(|t| t.scripts().out_of_memory())
            {
                None
            } else {
                Some(Cow::Borrowed("script stopped"))
            };
            return;
        };
        let Some(PageTask {
            origin,
            allow_window_requests,
            ..
        }) = self.current.task.take()
        else {
            return;
        };
        if let Some(script) = self.current.doc.script.as_mut() {
            script.sockets = sockets;
            script.watch = watch;
            script.downloads = downloads;
            script.schedule(next);
            use crate::subresource::late::Change;
            match sheet {
                Change::Keep => (),
                Change::Cancel => script.sheet = None,
                Change::Ask(next) => script.sheet = Some(next),
            }
            if request.is_some() {
                script.request = request;
            }
        }
        let background = !matches!(origin, Origin::Click(_));
        if !self.redraw {
            self.redraw = !background
                || page.as_ref().is_some_and(|updated| {
                    history.is_some()
                        || !matches!(origin, Origin::Background(_))
                        || !self.same_display(updated)
                });
        }
        // Publication can drop an editor. Remember when navigation
        // depended on the click and recheck its hit on the new layout.
        let leaving_editor = navigation.is_some() && !self.location_available();
        let navigation = navigation.filter(|_| {
            self.allow_location
                && (!leaving_editor
                    || matches!(&origin, Origin::Click(c) if self.location_click(c)))
                && submission.is_none()
                && passkey.is_none()
                && direct.is_none()
        });
        let submission = submission.filter(|_| !background && history.is_none());
        let stable = history.is_none();
        // Public writes cannot remove the editor. Keep it during a
        // direct request so a synthetic blur cannot consume the click.
        let keep_editor = controls_only
            && submission.is_some()
            && self.current.field.as_ref().is_some_and(
                |field| matches!(&origin, Origin::Click(hit) if field.node == hit.target),
            );
        let (mut follow, blur) = match origin {
            Origin::Reset(form) => {
                self.finish_reset(form);
                (Follow::default(), None)
            }
            Origin::Click(c) => {
                // A click that replaces the layout also drops the editor.
                // Commit its edit without dispatching that click again.
                let blur = self
                    .current
                    .field
                    .as_ref()
                    .filter(|_| !keep_editor)
                    .and_then(|f| {
                        let start = f.before_edit.as_ref()?;
                        let td_page::controls::Public::Text(value) =
                            page.as_ref()?.tree.public(f.node)?
                        else {
                            return None;
                        };
                        (start.as_str() != value).then_some(f.node)
                    });
                (
                    Follow {
                        click: blur.is_none().then_some(c),
                        ..Follow::default()
                    },
                    blur,
                )
            }
            Origin::Background(queued) => (queued, None),
        };
        let permit = allow_window_requests
            && stable
            && self.window_available()
            && blur.is_none()
            && follow
                .click
                .as_ref()
                .is_none_or(|click| self.allows_click_request(click, prevented))
            && submission.is_none()
            && direct.is_none()
            && passkey.is_none();
        let mut click = follow.click.take();
        let move_to = history.map(|p| {
            let top = crate::document::script::history::Scroll {
                anchor: self.anchor(),
                x: self.current.view.x,
                y: self.current.view.y,
            };
            (p, top)
        });
        let mut safe = page.is_none_or(|page| {
            if images_changed {
                self.replace_pictures(&page);
            }
            if sheets_changed {
                self.let_go_fonts();
                self.current.fonts_asked = false;
            }
            let action = click.as_ref().map_or(&Action::Plain, |c| &c.action);
            // A public value write leaves ownership and destination
            // unchanged. Preserve the live hit check for form clicks.
            let form_click = controls_only
                && match action {
                    Action::Link(node, _) | Action::Label(node) | Action::Forwarded(node) => {
                        submission.is_some()
                            || td_page::controls::submits(page.tree.document(), *node)
                            || matches!(
                                page.tree.public(*node),
                                Some(td_page::controls::Public::Checkbox(_))
                            )
                    }
                    Action::Plain => false,
                };
            // Only the link's default action uses document authority.
            // A form requested during the same click keeps its own checks.
            let follow_link = !background
                && submission.is_none()
                && direct.is_none()
                && passkey.is_none()
                && !prevented;
            // Location supplies its own destination. Preserve the base
            // check and recheck the live button or link after publication.
            let check_base = form_click
                || !background && passkey.is_some()
                || leaving_editor && navigation.is_some();
            let safe = self.publish(
                page,
                if check_base { &Action::Plain } else { action },
                background || keep_editor,
                follow_link,
                &follow.edits,
            );
            if !images_changed {
                // A style edit can reveal a previously skipped drawing.
                if let (Some(pictures), Some(laid)) = (
                    self.current.pictures.as_mut(),
                    self.current.doc.page().and_then(|page| page.laid.as_ref()),
                ) {
                    pictures.looked(laid);
                }
                // A task can supersede a resize before its layout arrives.
                self.rechoose();
            }
            safe
        });
        if let Some((position, top)) = move_to {
            // A changed fallback base cannot redirect a pending link.
            if self.current.visible_url() != Some(&position.current.url) {
                self.current.ui.changed_address();
                if click
                    .as_ref()
                    .is_some_and(|c| !matches!(c.action, Action::Plain))
                {
                    safe = false;
                }
            }
            self.publish_history(position, top);
        }
        let traversing = self
            .current
            .doc
            .script
            .as_ref()
            .and_then(|s| s.history.as_ref())
            .is_some_and(|h| h.queued.is_some());
        if traversing {
            self.current.ui.changed_address();
            click = None;
            follow.keys = Keys::default();
        }
        if !safe && background {
            if let Some(c) = click.as_mut() {
                c.action = Action::Plain;
            }
        }
        if let Some(request) = passkey {
            let offer = click
                .as_ref()
                .filter(|c| !background && !c.driven && safe && stable && submission.is_none())
                .filter(|c| self.script_hit(c.x, c.y) == Some(c.target))
                .and_then(|c| self.offer_key(request, c.target));
            if offer.is_none() {
                if background {
                    follow.click = click;
                }
                self.post_background(Event::Passkey(None), follow);
            }
            return;
        }
        if let Some((form, answer)) = direct {
            // The one-shot response is independent of other editors.
            if !traversing && safe && stable && self.key_post(form, &answer).is_some() {
                return;
            }
        }
        if let Some(event) = self
            .current
            .doc
            .page()
            .and_then(|page| follow.edits.next(&page.tree))
        {
            follow.click = click;
            return self.post_background(event, follow);
        }
        if !traversing {
            if let Some(destination) = navigation {
                if leaving_editor {
                    if safe
                        && stable
                        && click.as_ref().is_some_and(|c| {
                            self.location_click(c) && self.script_hit(c.x, c.y) == Some(c.target)
                        })
                    {
                        self.load_location(destination);
                    }
                    return;
                }
                return self.script_navigate(destination);
            }
        }
        if let Some(node) = blur {
            return self.post_background(Event::Change(node), follow);
        }
        if traversing {
            return;
        }
        if let Some(mut click) = click {
            if background {
                if !self.accepts_ui() {
                    return;
                }
                if let Some(event) = self.next_notice(&mut click.before) {
                    follow.click = Some(click);
                    return self.post_background(event, follow);
                }
                if self.script_hit(click.x, click.y) == Some(click.target) {
                    self.post_click(click);
                }
            } else if let Some(request) = submission {
                if safe && self.script_hit(click.x, click.y) == Some(click.target) {
                    self.request_submit(request, &click.action);
                }
            } else {
                if safe && !prevented {
                    self.script_default(click);
                }
                if permit && self.current.task.is_none() {
                    self.apply_window_requests(window);
                }
            }
        } else {
            self.finish_key(follow.keys, prevented, permit.then_some(window));
        }
    }

    fn publish(
        &mut self,
        page: Page,
        action: &Action,
        background: bool,
        follow_link: bool,
        edits: &Edits,
    ) -> bool {
        self.discard_draft();
        let focused = self.focused().filter(|_| background);
        let Some(old) = self.current.doc.page_mut() else {
            self.renderer.let_go(Dropped::Page(page));
            return false;
        };
        if !self
            .current
            .ui
            .publish_press(old, &page, &self.current.view)
        {
            self.gesture.cancel();
        }
        self.redraw |= self.desktop.links_changed(&old.tree, &page.tree);
        self.redraw |= self.current.excerpt.take().is_some();
        // A changed form or base URL must not redirect a person's action.
        // A control press on a changed tree requires a new gesture.
        let safe = match action {
            // Recheck the hit path after publication. A changed destination
            // can proceed only with the document's authority.
            Action::Link(node, _) => {
                old.tree.href(*node).is_some()
                    && page.tree.href(*node).is_some()
                    && (follow_link && page.tree.document().edited_link(*node)
                        || old.tree.same_base(&page.tree)
                            && old.tree.href(*node) == page.tree.href(*node))
            }
            Action::Label(_) | Action::Forwarded(_) => false,
            Action::Plain => old.tree.same_base(&page.tree),
        };
        // Compare markup to markup. The editor can filter or truncate it.
        let refresh_area = self.current.field.as_ref().is_some_and(|field| {
            use td_page::controls::{control, Control, State};
            if !field.area || self.current.forms.typed(field.node).is_some() {
                return false;
            }
            let before = control(old.tree.document(), field.node);
            let after = control(page.tree.document(), field.node);
            matches!(
                (before, after),
                (Some(Control::Area { text: a, .. }), Some(Control::Area { text: b, .. })) if a != b
            )
        });
        // The old tree cannot replace this publication. Remember its
        // input until any queued click, edit or key tasks settle.
        self.current.pending_hit_test |= self.current.pending_style.take().is_some();
        self.current
            .forms
            .published(&old.tree, &page.tree, |id| edits.pending(id));
        let mut refreshed = false;
        if let Some(field) = self
            .current
            .field
            .as_mut()
            .filter(|f| !edits.pending(f.node))
        {
            if let Some(td_page::controls::Public::Text(value)) = page.tree.public(field.node) {
                if field.entry.text() != value {
                    super::refill(&mut field.entry, value, false);
                    refreshed = true;
                }
                if !field.changed() {
                    field.before_edit = None;
                }
            }
        }
        let title = page.tree.title();
        let title = (!title.is_empty())
            .then(|| td_alloc::string_in(&page.budget, title).ok())
            .flatten();
        self.current.inner.update(&page, &self.window_budget);
        self.renderer
            .let_go(Dropped::Page(std::mem::replace(old, page)));
        self.current.doc.title = title;
        self.current.kept = false;
        self.current.measure = None;
        if !background || refresh_area {
            self.current.field = None;
            self.current.forms.edit(None);
            self.current.picking = None;
        }
        self.current.find_refused = false;
        let pane = self.pane();
        let view = &mut self.current.view;
        let old_scroll = (view.x, view.y);
        view.focus = None;
        view.selection = None;
        view.hits = None;
        view.at = 0;
        if let Some(laid) = self.current.doc.page().and_then(|page| page.laid.as_ref()) {
            view.focus = focused.and_then(|node| view.index_of(laid, node));
            view.clamp(self.current.inner.over(laid), &pane);
            self.redraw |= old_scroll != (view.x, view.y);
        }
        if refreshed {
            self.sync_field(false);
        }
        self.show_title();
        self.refresh_hover();
        safe
    }
}

impl App {
    fn live_edit(&self) -> bool {
        self.current
            .doc
            .script
            .as_ref()
            .is_some_and(|s| s.running())
            && self.loading.is_none()
            && !self.blocked_by_prompt()
    }
    pub(super) fn commit_public(&mut self, node: NodeId) {
        if !self.live_edit() {
            return;
        }
        self.send_edit(Edit::Change(node));
    }

    pub(super) fn changed_text(&mut self, inserted: Option<char>) {
        use td_page::controls::{Public, State};
        let (Some(field), Some(page)) = (self.current.field.as_mut(), self.current.doc.page())
        else {
            return;
        };
        let Some(Public::Text(_)) = page.tree.public(field.node) else {
            return;
        };
        let Some(value) = self.current.forms.typed(field.node) else {
            return;
        };
        if !self
            .current
            .doc
            .script
            .as_ref()
            .is_some_and(|s| s.running())
        {
            return;
        }
        if field.before_edit.is_none() {
            self.stop_task();
            self.stop_script();
            self.message = Some(Cow::Borrowed("script stopped: no memory for edit"));
            return;
        }
        let node = field.node;
        let Ok(copy) = td_alloc::BudgetString::copy(&page.budget, value) else {
            self.stop_task();
            self.stop_script();
            self.message = Some(Cow::Borrowed("script stopped: no memory for edit"));
            return;
        };
        self.send_edit(Edit::Text(node, copy, inserted));
    }

    pub(super) fn changed_checkbox(&mut self, node: NodeId, checked: bool) {
        if self
            .current
            .doc
            .script
            .as_ref()
            .is_some_and(|s| s.running())
        {
            self.send_edit(Edit::Check(node, checked));
        }
    }

    fn send_edit(&mut self, edit: Edit) {
        if !self.live_edit() {
            self.stop_script();
            return;
        }
        let Some(task) = self.current.task.as_mut() else {
            return self.post_background(edit.event(), Follow::default());
        };
        let Some(next) = task.background() else {
            return;
        };
        match next.edits.enqueue(edit, &self.window_budget) {
            Some(false) => {}
            Some(true) => {
                self.message = Some(Cow::Borrowed("page busy: successive edits combined"))
            }
            None => {
                self.stop_task();
                self.message = Some(Cow::Borrowed("script stopped: no memory for edit"));
            }
        }
    }
}

impl App {
    pub(super) fn disclose(&mut self, owner: NodeId) {
        if !self.live_edit() || self.current.task.is_some() {
            self.message = Some(Cow::Borrowed(
                "disclosure unchanged: script stopped or busy",
            ));
            return;
        }
        self.current.view.selection = None;
        self.post_background(Event::Disclose(owner), Follow::default());
    }

    pub(super) fn reset_public(&mut self, form: NodeId) {
        if !self.live_edit() || self.current.task.is_some() {
            self.message = Some(Cow::Borrowed("form not reset: script stopped or busy"));
            return;
        }
        let Some(tree) = self
            .current
            .doc
            .page()
            .and_then(|page| page.tree.try_clone().ok())
        else {
            self.message = Some(Cow::Borrowed("form not reset: no memory"));
            return;
        };
        self.post_background(Event::Reset(form, tree), Follow::default());
    }
}

#[test]
fn continuous_downloads_and_ready_requests_leave_due_timer_turns() {
    let mut next = 0;
    assert_eq!(
        turn(&mut next, None, None, false, false, false, false),
        None
    );
    for _ in 0..2 {
        for expected in [
            Turn::Download(2),
            Turn::Socket(3),
            Turn::Request,
            Turn::Timer,
            Turn::Image,
            Turn::Sheet,
        ] {
            assert_eq!(
                turn(&mut next, Some(2), Some(3), true, true, true, true),
                Some(expected)
            );
        }
    }
    // A new request starts while a frame is delivered and answers
    // before the next poll. The due timer still gets a turn.
    for _ in 0..2 {
        assert_eq!(
            turn(&mut next, Some(0), None, false, true, false, false),
            Some(Turn::Download(0))
        );
        assert_eq!(
            turn(&mut next, Some(0), None, true, true, false, false),
            Some(Turn::Request)
        );
        assert_eq!(
            turn(&mut next, Some(0), None, false, true, false, false),
            Some(Turn::Timer)
        );
    }
}
