//! A Location request spends only the document's authority. Leave form
//! bodies, local network access and the person's reload gesture out of it.
use super::{on_path, Action, App, Hit};
use crate::app::{Chooser, Focus, Motion};
use std::borrow::Cow;
use td_js_web::{Navigation, NavigationKind};
use td_url::Reference;

impl App {
    fn location_ready(&self) -> bool {
        self.live_edit()
            && self.focus == Focus::Page
            && !self.window_blurred
            && self.menu.is_none()
            && self.switcher.is_none()
            && !self.gesture.held()
            && self.pressed.is_none()
            && self
                .current
                .field
                .as_ref()
                .is_none_or(|field| field.draft.is_none())
    }

    pub(super) fn location_available(&self) -> bool {
        self.location_ready()
            && self.current.field.as_ref().is_none_or(|field| {
                !field.password
                    && self
                        .current
                        .doc
                        .page()
                        .is_some_and(|page| page.tree.public(field.node).is_some())
            })
    }

    // A canceled click never runs the default action that would leave
    // the editor. Accept only the explicit link or button under the hit.
    pub(super) fn location_click(&self, hit: &Hit) -> bool {
        use td_page::controls;
        let Action::Link(node, false) = hit.action else {
            return false;
        };
        let Some(laid) = self.current.laid() else {
            return false;
        };
        let tree = laid.tree();
        self.location_ready()
            && self.current.view.index_of(laid, node).is_some()
            && on_path(laid, hit.target, node)
            && (tree.href(node).is_some()
                || controls::press(tree.document(), node).is_some()
                    && !controls::disabled(tree, node))
    }

    pub(in crate::app) fn script_navigate(&mut self, destination: Navigation) {
        if self.location_available() {
            self.load_location(destination);
        }
    }

    pub(super) fn load_location(&mut self, destination: Navigation) {
        if !self.allow_location {
            return;
        }
        let Some(history) = self
            .current
            .doc
            .script
            .as_ref()
            .and_then(|s| s.history.as_ref())
        else {
            return;
        };
        let text = destination.url.as_str();
        if text.len() > crate::address::MAX_URL || history.queued.is_some() {
            return;
        }
        let (absolute, fragment) = text
            .split_once('#')
            .map_or((text, None), |(u, f)| (u, Some(f)));
        let Ok(url) = crate::address::parse(&self.window_budget, absolute) else {
            return;
        };
        if absolute.strip_prefix(url.origin()) != Some(url.path_and_query())
            || destination.kind == NavigationKind::Reload
                && (*url != history.position.current.url
                    || fragment != self.current.fragment.as_deref())
        {
            return;
        }
        let Ok(fragment) = fragment
            .map(|name| td_alloc::string_in(&self.window_budget, name))
            .transpose()
        else {
            self.message = Some(Cow::Borrowed("page navigation omitted: out of memory"));
            self.redraw = true;
            return;
        };
        let (url, _room) = url.into_charged();
        let Some(Reference::Fetch { url, fragment }) =
            self.form_target(Reference::Fetch { url, fragment })
        else {
            self.message = Some(Cow::Borrowed(
                "page navigation blocked by content security policy",
            ));
            self.redraw = true;
            return;
        };
        let motion = match destination.kind {
            NavigationKind::Assign => Motion::New,
            NavigationKind::Replace | NavigationKind::Reload => Motion::Replace,
        };
        let mut request = self.navigation_request(&url, Chooser::Script);
        request.forms = self.form_rules();
        self.load(url, fragment, motion, request);
        if self.loading.is_some() {
            // Escape must also stop a timer that would restart the chain.
            self.stop_script();
        }
    }
}
