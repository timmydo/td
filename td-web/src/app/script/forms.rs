//! A page may request one same-origin GET during a live click. Resolve
//! only from the final published document, never from renderer strings.
use super::{Action, App, Cow, NodeId};
use crate::app::{Chooser, Motion, FORM_BLOCKED};
use td_page::{
    controls,
    tree::{Tree, NONE},
};
use td_url::Reference;

fn public_get(tree: &Tree, form: NodeId, button: Option<NodeId>) -> bool {
    let html = |id, name: &str| {
        tree.document()
            .node(id)
            .and_then(|n| n.element())
            .is_some_and(|e| {
                e.namespace == td_html::document::Namespace::Html && e.name.as_str() == name
            })
    };
    if tree.rank(form) == NONE || tree.document().in_shadow_tree(form) || !html(form, "form") {
        return false;
    }
    let from = |key: &str, fallback: &str| {
        button
            .and_then(|b| tree.attribute(b, key))
            .or_else(|| tree.attribute(form, fallback))
    };
    if from("formmethod", "method").is_some_and(|v| !v.eq_ignore_ascii_case("get"))
        || from("formtarget", "target")
            .is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("_self"))
    {
        return false;
    }
    let mut found = button.is_none();
    for (node, barred) in controls::owned(tree, form) {
        if Some(node) == button {
            if barred || controls::disabled(tree, node) || !controls::submits(tree.document(), node)
            {
                return false;
            }
            found = true;
        }
        // An input submitter's value is private even in the markup.
        if tree.public(node).is_none()
            && !html(node, "button")
            && !(controls::submits(tree.document(), node) && tree.attribute(node, "name").is_none())
        {
            return false;
        }
    }
    found
}

impl App {
    fn report_invalid(&mut self, form: NodeId, button: NodeId, invalid: NodeId) {
        let Some(page) = self.current.doc.page() else {
            return;
        };
        let tree = &page.tree;
        let owns = |id| {
            controls::owned(tree, form)
                .any(|(n, barred)| n == id && !barred && !controls::disabled(tree, id))
        };
        if !controls::submits(tree.document(), button)
            || controls::form_owner(tree, button) != Some(form)
            || !owns(button)
            || !owns(invalid)
            || (tree.public(invalid).is_none() && !controls::submits(tree.document(), invalid))
            || td_page::validity::skips_validation(tree, form, Some(button))
        {
            return;
        }
        let state = self.current.forms.displayed(tree);
        let fallback = "the form is not sent: check this field";
        self.message = Some(
            match td_page::validity::public_error(tree, invalid, &state) {
                Some(why) => super::super::status_message(
                    self.renderer.budget(),
                    format_args!("the form is not sent: {why}"),
                    fallback,
                ),
                None => super::Cow::Borrowed(fallback),
            },
        );
        self.focus_control(invalid);
    }
    pub(super) fn request_submit(&mut self, request: td_js_web::FormRequest, action: &Action) {
        let td_js_web::FormRequest {
            form,
            button,
            invalid,
        } = request;
        if self.loading.is_some() || self.blocked_by_prompt() {
            return;
        }
        if let Some(invalid) = invalid {
            if let Action::Link(node, _) | Action::Forwarded(node) = action {
                if Some(*node) == button {
                    self.report_invalid(form, *node, invalid);
                }
            }
            return;
        }
        if !self
            .current
            .doc
            .page()
            .is_some_and(|p| public_get(&p.tree, form, button))
            || self.refuse_invalid(form, button)
        {
            return;
        }
        let (Some(page), Some(base), Some(url)) = (
            self.current.doc.page(),
            self.base(),
            self.current.doc.url.as_ref(),
        ) else {
            return;
        };
        let Ok(crate::submit::Submission::Get(reference, entries)) = crate::submit::submission(
            &page.tree,
            form,
            button,
            &self.current.forms.displayed(&page.tree),
            (url, &base),
            (self.renderer.budget(), &()),
        ) else {
            return;
        };
        let own = |to: &Reference| matches!(to, Reference::Fetch { url: to, .. } if to.origin() == url.origin());
        let was_own = own(&reference);
        if entries.password || entries.chosen {
            return;
        }
        let (reference, _room) = reference.into_charged();
        match self.form_target(reference) {
            Some(to) if was_own || own(&to) => self.follow_as(to, Chooser::Page, Motion::Form),
            Some(_) => {}
            None => self.message = Some(Cow::Borrowed(FORM_BLOCKED)),
        }
    }
}
