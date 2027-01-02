//! Live navigation, wrapper admission and DOM mutation.
use super::*;
use td_html::document::{Node, NodeKind};

#[derive(Clone, Copy)]
pub(super) enum Action {
    Kind,
    Name,
    LocalName,
    NamespaceUri,
    TemplateContent,
    Parent,
    ParentElement,
    First,
    Last,
    Previous,
    Next,
    Read,
    AttributeAt,
    ValueAt,
    Write,
    Toggle,
    RemoveAttribute,
    Text,
    SetText,
    SetInnerText,
    CreateElement,
    CreateNamespaced,
    CreateText,
    CreateComment,
    CreateFragment,
    CreateShadow,
    Insert,
    Remove,
    Contents(Position),
}

#[derive(Clone, Copy)]
pub(super) enum Position {
    Before,
    ReplaceChild,
    Start,
    End,
    Replace,
}

impl Action {
    pub(super) fn parse(name: StrView<'_>) -> Result<Self, BindingError> {
        use Action::*;
        const OPS: &[(&[u8], Action)] = &[
            (b"kind", Kind),
            (b"name", Name),
            (b"localName", LocalName),
            (b"namespaceURI", NamespaceUri),
            (b"templateContent", TemplateContent),
            (b"parent", Parent),
            (b"parentElement", ParentElement),
            (b"firstChild", First),
            (b"lastChild", Last),
            (b"previous", Previous),
            (b"next", Next),
            (b"getAttribute", Read),
            (b"attributeAt", AttributeAt),
            (b"valueAt", ValueAt),
            (b"setAttribute", Write),
            (b"toggleAttribute", Toggle),
            (b"removeAttribute", RemoveAttribute),
            (b"text", Text),
            (b"setText", SetText),
            (b"setInnerText", SetInnerText),
            (b"element", CreateElement),
            (b"elementNS", CreateNamespaced),
            (b"newText", CreateText),
            (b"newComment", CreateComment),
            (b"newFragment", CreateFragment),
            (b"newShadow", CreateShadow),
            (b"insert", Insert),
            (b"remove", Remove),
            (b"textBefore", Contents(Position::Before)),
            (b"replaceChild", Contents(Position::ReplaceChild)),
            (b"prepend", Contents(Position::Start)),
            (b"append", Contents(Position::End)),
            (b"replace", Contents(Position::Replace)),
        ];
        OPS.iter()
            .find_map(|&(key, action)| name.same(StrView::Latin1(key)).then_some(action))
            .ok_or(BindingError::Type("Unknown DOM operation"))
    }
}

// DOM §1.4 valid element local name. HTML case folding follows validation.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        None => false,
        Some(c) if c.is_ascii_alphabetic() => {
            !chars.any(|c| matches!(c, '\0' | '\t' | '\n' | '\x0c' | '\r' | ' ' | '/' | '>'))
        }
        Some(c) if !c.is_ascii() || matches!(c, ':' | '_') => chars.all(|c| {
            !c.is_ascii() || c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '_')
        }),
        _ => false,
    }
}

// Validate the qualified name before applying the subset (DOM §1.4).
fn element_namespace(name: &str, uri: StrView<'_>) -> Result<Namespace, BindingError> {
    let (prefix, local) = match name.split_once(':') {
        Some((prefix, local)) => (Some(prefix), local),
        None => (None, name),
    };
    if prefix.is_some_and(|p| {
        p.is_empty()
            || p.bytes()
                .any(|c| matches!(c, 0 | b'\t' | b'\n' | b'\r' | 12 | b' ' | b'/' | b'>'))
    }) || !valid_name(local)
    {
        return Err(BindingError::Type("InvalidCharacterError"));
    }
    let is = |s: &[u8]| uri.same(StrView::Latin1(s));
    if (prefix.is_some() && is(b""))
        || (prefix == Some("xml") && !is(b"http://www.w3.org/XML/1998/namespace"))
        || ((name == "xmlns" || prefix == Some("xmlns")) != is(b"http://www.w3.org/2000/xmlns/"))
    {
        return Err(BindingError::Type("NamespaceError"));
    }
    let mut bytes = local.bytes();
    if prefix.is_some()
        || !bytes
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        || bytes.any(|c| !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-')))
    {
        return Err(BindingError::Type("Unsupported element name"));
    }
    if is(b"http://www.w3.org/2000/svg") {
        Ok(Namespace::Svg)
    } else if is(b"http://www.w3.org/1999/xhtml") && !local.bytes().any(|c| c.is_ascii_uppercase())
    {
        // HTML storage requires normalized names. createElementNS cannot fold case.
        Ok(Namespace::Html)
    } else {
        Err(BindingError::Type("Unsupported element name or namespace"))
    }
}

// Names are folded only on HTML elements (DOM §4.9).
fn valid_attribute(name: &str) -> bool {
    !name.is_empty()
        && !name.bytes().any(|c| {
            matches!(
                c,
                0 | b'\t' | b'\n' | b'\r' | 12 | b' ' | b'/' | b'=' | b'>'
            )
        })
}

fn policy_name(name: &str) -> bool {
    let name = name.trim_ascii();
    name.eq_ignore_ascii_case("referrer") || name.eq_ignore_ascii_case("viewport")
}

fn icon_link(rel: &str) -> bool {
    if rel.len() > 128 {
        return false;
    }
    let mut icon = false;
    for token in rel.split_ascii_whitespace() {
        if token.eq_ignore_ascii_case("icon") {
            icon = true;
        } else if !token.eq_ignore_ascii_case("shortcut")
            && !token.eq_ignore_ascii_case("alternate")
        {
            return false;
        }
    }
    icon
}

fn writable(
    e: &td_html::document::Element,
    name: &str,
    public_input: bool,
    call: &mut Binding<'_>,
) -> bool {
    if e.namespace == Namespace::Html {
        if e.name.as_str() == "meta" && matches!(name, "name" | "content") {
            return lookup(e, "http-equiv", call).is_none()
                && lookup(e, "charset", call).is_none()
                && lookup(e, "name", call).is_none_or(|s| {
                    call.charge(s.len() as u32);
                    !policy_name(s)
                });
        }
        if e.name.as_str() == "link" && name == "href" {
            return lookup(e, "rel", call).is_some_and(|rel| {
                call.charge(rel.len().min(128) as u32);
                icon_link(rel)
            });
        }
        if super::markup::anchor(e, name) {
            return true;
        }
        if (e.name.as_str() == "img" && matches!(name, "src" | "srcset"))
            || (e.name.as_str() == "source" && name == "srcset")
        {
            return true;
        }
        if name == "form" {
            return public_input || e.name.as_str() == "button";
        }
        if super::markup::routes(name) {
            return false;
        }
        let tag = e.name.as_str();
        return match name {
            // Keep navigation, policy and resource selection fixed.
            "rel" | "referrerpolicy" | "nonce" | "integrity" | "crossorigin" | "attributionsrc"
            | "charset" | "sandbox" | "allow" | "allowfullscreen" => false,
            "as" | "media" | "sizes" | "imagesizes" | "blocking" | "fetchpriority" | "loading"
            | "decoding" | "preload" | "ismap" | "autoplay" => false,
            "type" => !matches!(
                tag,
                "input" | "link" | "style" | "source" | "object" | "embed"
            ),
            "name" => match tag {
                "input" => public_input,
                "textarea" | "select" | "iframe" => false,
                _ => true,
            },
            // Controls and canvas have their own mutation paths.
            "inputmode" => !matches!(tag, "input" | "textarea"),
            "autocomplete" | "accept-charset" | "novalidate" | "disabled" | "open" => false,
            "value" | "checked" | "selected" | "multiple" | "readonly" | "required" => {
                !matches!(tag, "input" | "textarea" | "select" | "option" | "button")
            }
            "width" | "height" => tag != "canvas",
            _ => true,
        };
    }
    matches!(
        name,
        "class" | "id" | "title" | "hidden" | "lang" | "dir" | "role" | "style" | "v-cloak"
    ) || name.starts_with("data-")
        || name.starts_with("aria-")
}

// td-html keeps the namespace when a qualified-name edit updates
// an existing, parsed xmlns attribute.
fn readable_name(element: &td_html::document::Element, a: &td_html::document::Attribute) -> bool {
    use td_html::document::AttributeNamespace;
    a.namespace == AttributeNamespace::None
        || (element.namespace == Namespace::Svg
            && a.namespace == AttributeNamespace::Xmlns
            && a.prefix.is_none()
            && a.name == "xmlns")
}

fn lookup<'a>(
    e: &'a td_html::document::Element,
    name: &str,
    call: &mut Binding<'_>,
) -> Option<&'a str> {
    for a in e.attributes.iter() {
        call.charge((a.name.len().min(name.len()) as u32).saturating_add(1));
        if readable_name(e, a) && a.name == name {
            return Some(a.value.as_str());
        }
    }
    None
}

impl Controls {
    pub(super) fn visible(&self, id: NodeId, e: &td_html::document::Element, name: &str) -> bool {
        name != "nonce"
            && (name != "value"
                || e.namespace != Namespace::Html
                || e.name.as_str() != "input"
                || self.read(id).is_some())
    }
}

impl Dom {
    pub(super) fn expose(&mut self, id: NodeId) -> Result<Reply<'static>, BindingError> {
        while self.ids.len() <= id.index() {
            self.ids.try_push(None).map_err(Termination::from)?;
        }
        let slot = self
            .ids
            .get_mut(id.index())
            .ok_or(Termination::Fault(Fault::Corrupt))?;
        if slot.is_some_and(|known| known != id) {
            return Err(Termination::Fault(Fault::Corrupt).into());
        }
        *slot = Some(id);
        Ok(Reply::Number(id.index() as f64))
    }

    pub(super) fn record_field(
        &mut self,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'_>, BindingError> {
        use td_html::document::mutable::RecordKind;
        let index = call.number(1)? as usize;
        let r = self
            .tree
            .record(index)
            .ok_or(Termination::Fault(Fault::Corrupt))?;
        let field = call.text(2)?;
        let is = |s: &[u8]| field.same(StrView::Latin1(s));
        let node = if is(b"ownerTarget") {
            if !matches!(r.kind, RecordKind::ChildList) {
                return Ok(Reply::Number(-1.0));
            }
            (!r.removed.is_empty()).then_some(r.target)
        } else if is(b"target") {
            Some(r.target)
        } else if is(b"previous") {
            r.previous_sibling
        } else if is(b"next") {
            r.next_sibling
        } else if is(b"addedElement") || is(b"removedElement") {
            // Lifecycle inspection must not expose reusable text slots.
            let nodes = if is(b"addedElement") {
                r.added
            } else {
                r.removed
            };
            let Some(&child) = nodes.get(call.number(3)? as usize) else {
                return Ok(Reply::Null);
            };
            if self.tree.node(child).and_then(Node::element).is_none() {
                return Ok(Reply::Number(-1.0));
            }
            Some(child)
        } else if is(b"knownAdded") {
            // Looking up an owner must not make fresh text slots observable.
            let Some(&child) = r.added.get(call.number(3)? as usize) else {
                return Ok(Reply::Null);
            };
            let known = self.ids.get(child.index()).copied().flatten() == Some(child);
            return Ok(Reply::Number(if known {
                child.index() as f64
            } else {
                -1.0
            }));
        } else if is(b"added") || is(b"removed") {
            let nodes = if is(b"added") { r.added } else { r.removed };
            nodes.get(call.number(3)? as usize).copied()
        } else {
            // Return borrowed text only after the last possible mutable use.
            let r = self
                .tree
                .record(index)
                .ok_or(Termination::Fault(Fault::Corrupt))?;
            let text = if is(b"type") {
                Some(match r.kind {
                    RecordKind::ChildList => "childList",
                    RecordKind::CharacterData => "characterData",
                    RecordKind::Attributes => "attributes",
                })
            } else if is(b"name") {
                r.attribute_name
            } else if is(b"old") {
                r.old_value.filter(|_| {
                    r.attribute_name.is_none_or(|name| {
                        self.tree
                            .node(r.target)
                            .and_then(Node::element)
                            .is_some_and(|e| self.controls.visible(r.target, e, name))
                    })
                })
            } else {
                return Err(Termination::Fault(Fault::Corrupt).into());
            };
            return Ok(text.map_or(Reply::Null, Reply::Text));
        };
        // A variadic edit may already have discarded its private fragment.
        match node.filter(|&n| self.tree.node(n).is_some()) {
            Some(id) => self.expose(id),
            None => Ok(Reply::Null),
        }
    }

    pub(super) fn node_call(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        action: Action,
    ) -> Result<Reply<'_>, BindingError> {
        use Action::*;
        let id = self.resolve(call.number(1)?)?;
        if matches!(action, Read | Write | Toggle | RemoveAttribute) {
            let e = self
                .tree
                .node(id)
                .and_then(Node::element)
                .ok_or(BindingError::Type("Expected an element"))?;
            if !bounded_string(
                host,
                &mut self.attribute_name,
                call.text(2)?,
                self.tree.limits().name_bytes,
            )? {
                return match action {
                    Read => Ok(Reply::Null),
                    RemoveAttribute => Ok(Reply::Undefined),
                    _ => Err(BindingError::Range("Attribute name byte limit exceeded")),
                };
            }
            call.charge((self.attribute_name.len() as u32).saturating_mul(3));
            if e.namespace == Namespace::Html {
                self.attribute_name.make_ascii_lowercase();
            }
        }
        if matches!(
            action,
            Write
                | Toggle
                | RemoveAttribute
                | SetText
                | SetInnerText
                | CreateElement
                | CreateNamespaced
                | CreateText
                | CreateComment
                | CreateFragment
                | CreateShadow
                | Insert
                | Remove
                | Contents(_)
        ) {
            let mut fuel = Fuel::new(MAX_WORK);
            let result = self.change(host, call, action, id, &mut fuel);
            call.charge((MAX_WORK - fuel.left()) as u32);
            self.trim();
            return edit_reply(result);
        }
        let node = self
            .tree
            .node(id)
            .ok_or(Termination::Fault(Fault::Corrupt))?;
        if matches!(action, TemplateContent) {
            let fragment = node
                .element()
                .and_then(|e| e.template_contents)
                .ok_or(BindingError::Type("Expected an HTML template"))?;
            return self.expose(fragment);
        }
        if matches!(
            action,
            Parent | ParentElement | First | Last | Previous | Next
        ) {
            let mut neighbor = match action {
                Parent => node.parent(),
                ParentElement => node
                    .parent()
                    .filter(|&p| self.tree.node(p).and_then(Node::element).is_some()),
                First => node.first_child(),
                Last => node.last_child(),
                Previous => node.previous_sibling(),
                _ => node.next_sibling(),
            };
            if !matches!(action, Parent | ParentElement) && call.number(2)? != 0.0 {
                while let Some(id) = neighbor {
                    call.charge(1);
                    check(host)?;
                    let n = self
                        .tree
                        .node(id)
                        .ok_or(Termination::Fault(Fault::Corrupt))?;
                    if n.element().is_some() {
                        break;
                    }
                    neighbor = if matches!(action, First | Next) {
                        n.next_sibling()
                    } else {
                        n.previous_sibling()
                    };
                }
            }
            return match neighbor {
                Some(next) => self.expose(next),
                None => Ok(Reply::Null),
            };
        }
        let node = self
            .tree
            .node(id)
            .ok_or(Termination::Fault(Fault::Corrupt))?;
        match action {
            Kind => Ok(Reply::Number(match node.kind() {
                NodeKind::Element(_) => 1.0,
                NodeKind::Text(_) => 3.0,
                NodeKind::Comment(_) => 8.0,
                NodeKind::Document => 9.0,
                NodeKind::Doctype(_) => 10.0,
                NodeKind::DocumentFragment => 11.0,
            })),
            NamespaceUri => Ok(match node.element().map(|e| e.namespace) {
                Some(Namespace::Html) => Reply::Text("http://www.w3.org/1999/xhtml"),
                Some(Namespace::Svg) => Reply::Text("http://www.w3.org/2000/svg"),
                Some(Namespace::MathMl) => Reply::Text("http://www.w3.org/1998/Math/MathML"),
                None => Reply::Null,
            }),
            Name | LocalName => Ok(Reply::Text(match node.kind() {
                NodeKind::Element(e)
                    if matches!(action, Name) && e.namespace == Namespace::Html =>
                {
                    self.scratch.clear();
                    for c in e.name.chars() {
                        self.scratch
                            .try_push(c.to_ascii_uppercase())
                            .map_err(Termination::from)?;
                    }
                    self.scratch.as_str()
                }
                NodeKind::Element(e) => e.name.as_str(),
                NodeKind::Text(_) => "#text",
                NodeKind::Comment(_) => "#comment",
                NodeKind::Document => "#document",
                NodeKind::Doctype(d) => d.name.as_str(),
                NodeKind::DocumentFragment => "#document-fragment",
            })),
            Read | AttributeAt | ValueAt => {
                let e = node
                    .element()
                    .ok_or(BindingError::Type("Expected an element"))?;
                if matches!(action, AttributeAt | ValueAt) {
                    let Some(a) = e.attributes.get(call.number(2)? as usize) else {
                        return Ok(Reply::Null);
                    };
                    let name = a.name.as_str();
                    return Ok(Reply::Text(
                        if readable_name(e, a) && self.controls.visible(id, e, name) {
                            if matches!(action, ValueAt) {
                                a.value.as_str()
                            } else {
                                name
                            }
                        } else {
                            ""
                        },
                    ));
                }
                let name = self.attribute_name.as_str();
                if !self.controls.visible(id, e, name) {
                    return Ok(Reply::Null);
                }
                let value = lookup(e, name, call);
                Ok(value.map_or(Reply::Null, Reply::Text))
            }
            Text => {
                match node.kind() {
                    NodeKind::Text(s) | NodeKind::Comment(s) => return Ok(Reply::Text(s.as_str())),
                    NodeKind::Document | NodeKind::Doctype(_) => return Ok(Reply::Null),
                    _ => {}
                }
                self.scratch.clear();
                for (_, n) in descendants(self.tree.document(), id) {
                    call.charge(1);
                    check(host)?;
                    if let Some(s) = n.text() {
                        self.scratch.try_push_str(s).map_err(Termination::from)?;
                    }
                }
                Ok(Reply::Text(self.scratch.as_str()))
            }
            _ => Err(Termination::Fault(Fault::Corrupt).into()),
        }
    }

    fn change(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        action: Action,
        id: NodeId,
        fuel: &mut Fuel,
    ) -> Result<Reply<'static>, BindingError> {
        use Action::*;
        if matches!(
            action,
            SetText | SetInnerText | CreateElement | CreateNamespaced | CreateText | CreateComment
        ) {
            string(host, &mut self.scratch, call.text(2)?)?;
        }
        match action {
            CreateShadow => {
                call.charge(self.shadows.len() as u32);
                if self.shadows.iter().any(|&(host, _)| host == id) {
                    return Err(BindingError::Type("NotSupportedError"));
                }
                if self.shadows.len() >= 64 {
                    self.collect_shadows = 64;
                    return Err(BindingError::Range("Shadow root limit"));
                }
                BudgetVec::try_reserve(&mut self.shadows, 1).map_err(Termination::from)?;
                let fresh = self.tree.create_hosted_fragment(id, fuel).map_err(edit)?;
                self.shadows
                    .try_push((id, fresh))
                    .map_err(Termination::from)?;
                self.shadow_dirty = true;
                self.epoch = self.epoch.saturating_add(1);
                self.layout_reset = self.epoch;
                return self.expose(fresh);
            }
            CreateFragment => {
                let fresh = self.tree.create_fragment(fuel).map_err(edit)?;
                return self.expose(fresh);
            }
            CreateNamespaced | CreateElement | CreateText | CreateComment => {
                let fresh = if matches!(action, CreateNamespaced) {
                    let name = self.scratch.as_str();
                    call.charge((name.len() as u32).saturating_mul(3));
                    let ns = element_namespace(name, call.text(3)?)?;
                    self.tree.create_element(name, ns, fuel)
                } else if matches!(action, CreateElement) {
                    // Binding::text already charged decoding. Charge validation too.
                    call.charge(self.scratch.len() as u32);
                    if !valid_name(self.scratch.as_str()) {
                        return Err(BindingError::Type("InvalidCharacterError"));
                    }
                    self.scratch.make_ascii_lowercase();
                    self.tree
                        .create_element(self.scratch.as_str(), Namespace::Html, fuel)
                } else if matches!(action, CreateComment) {
                    self.tree.create_comment(self.scratch.as_str(), fuel)
                } else {
                    self.tree.create_text(self.scratch.as_str(), fuel)
                };
                let fresh = fresh.map_err(edit)?;
                if self
                    .tree
                    .node(fresh)
                    .and_then(Node::element)
                    .is_some_and(|e| e.namespace == Namespace::Html && e.name.as_str() == "script")
                {
                    if let Some(added) = &mut self.added_scripts {
                        added.created(fresh)?;
                    }
                }
                if let Some(e) = self
                    .tree
                    .node(fresh)
                    .and_then(Node::element)
                    .filter(|e| e.namespace == Namespace::Html && e.name.as_str() == "input")
                {
                    call.charge(self.controls.len() as u32);
                    self.controls.register(fresh, e, true)?;
                }
                return self.expose(fresh);
            }
            Write | Toggle | RemoveAttribute => {
                let name = self.attribute_name.as_str();
                if !matches!(action, RemoveAttribute) && !valid_attribute(name) {
                    return Err(BindingError::Type("InvalidCharacterError"));
                }
                let e = self
                    .tree
                    .node(id)
                    .and_then(Node::element)
                    .ok_or(BindingError::Type("Expected an element"))?;
                let html = |tag: &str| e.namespace == Namespace::Html && e.name.as_str() == tag;
                if html("input")
                    && name == "type"
                    && matches!(action, Write)
                    && self.controls.uninitialized(id)
                    && self.tree.node(id).is_some_and(|n| n.parent().is_none())
                {
                    let value = call.text(3)?;
                    if value.len() == 5
                        && bounded_string(host, &mut self.scratch, value, 5)?
                        && self.scratch.as_str().eq_ignore_ascii_case("range")
                    {
                        call.charge(self.controls.len() as u32);
                        self.tree
                            .set_attribute(id, name, self.scratch.as_str(), fuel)
                            .map_err(edit)?;
                        // Range inputs have no public key or text-edit channel.
                        self.controls.remove_uninitialized(id);
                        return Ok(Reply::Undefined);
                    }
                }
                let canvas_size =
                    matches!(name, "width" | "height") && self.canvases.is_some() && html("canvas");
                let drawing = e.namespace == Namespace::Svg
                    && matches!(
                        name,
                        "width"
                            | "height"
                            | "viewBox"
                            | "preserveAspectRatio"
                            | "x"
                            | "y"
                            | "x1"
                            | "x2"
                            | "y1"
                            | "y2"
                            | "rx"
                            | "ry"
                            | "r"
                            | "cx"
                            | "cy"
                            | "d"
                            | "points"
                            | "transform"
                            | "fill"
                            | "fill-rule"
                            | "fill-opacity"
                            | "opacity"
                            | "stroke"
                            | "stroke-width"
                            | "stroke-linecap"
                            | "stroke-linejoin"
                            | "stroke-opacity"
                            | "stroke-dasharray"
                            | "stroke-dashoffset"
                            | "vector-effect"
                            | "offset"
                            | "stop-color"
                            | "stop-opacity"
                            | "display"
                            | "visibility"
                            | "overflow"
                            | "clip-path"
                            | "clip-rule"
                            | "clipPathUnits"
                            | "transform-origin"
                            | "text-align"
                            | "text-anchor"
                            | "font-size"
                            | "dx"
                            | "dy"
                            | "filter"
                            | "filterUnits"
                            | "stdDeviation"
                            | "flood-color"
                            | "flood-opacity"
                            | "focusable"
                            | "tabindex"
                            | "version"
                            | "xmlns"
                    );
                let public_input = self.controls.read(id).is_some();
                let disabled = name == "disabled" && (public_input || html("button"));
                let open = name == "open" && html("details");
                // The host's parser queue has already frozen every source.
                let script = html("script")
                    && matches!(
                        name,
                        "src" | "type" | "async" | "defer" | "integrity" | "crossorigin"
                    );
                // Complete each field once, before publishing the link.
                let sheet = html("link")
                    && matches!(action, Write)
                    && matches!(name, "rel" | "href" | "crossorigin")
                    && self
                        .tree
                        .node(id)
                        .is_some_and(|node| node.parent().is_none())
                    && lookup(e, name, call).is_none()
                    && if name == "rel" {
                        lookup(e, "href", call).is_none()
                    } else {
                        lookup(e, "rel", call).is_some_and(|v| v.eq_ignore_ascii_case("stylesheet"))
                    };
                if !writable(e, name, public_input, call)
                    && !sheet
                    && !canvas_size
                    && !drawing
                    && !disabled
                    && !open
                    && !script
                {
                    return Err(BindingError::Type("Unsupported attribute mutation"));
                }
                match name {
                    "class" => self.class_edits = self.class_edits.saturating_add(1),
                    "name" => self.name_edits = self.name_edits.saturating_add(1),
                    "form" => self.lookups.forget_form(),
                    _ => {}
                }
                let identity = name == "id";
                if matches!(action, RemoveAttribute) {
                    let removed = self.tree.remove_attribute(id, name, fuel).map_err(edit)?;
                    if canvas_size && removed {
                        self.canvases
                            .as_mut()
                            .ok_or(Termination::Fault(Fault::Corrupt))?
                            .forget(id);
                    }
                    if identity {
                        self.lookups.identified(&self.tree, id, call);
                    }
                    Ok(())
                } else if matches!(action, Toggle) {
                    let e = self
                        .tree
                        .node(id)
                        .and_then(Node::element)
                        .ok_or(BindingError::Type("Expected an element"))?;
                    let had = lookup(e, name, call).is_some();
                    let force = call.number(3)?;
                    let want = if force < 0.0 { !had } else { force != 0.0 };
                    if !had && want {
                        self.tree.set_attribute(id, name, "", fuel).map_err(edit)?;
                    }
                    if had && !want {
                        self.tree.remove_attribute(id, name, fuel).map_err(edit)?;
                    }
                    if canvas_size && had != want {
                        self.canvases
                            .as_mut()
                            .ok_or(Termination::Fault(Fault::Corrupt))?
                            .forget(id);
                    }
                    if identity {
                        self.lookups.identified(&self.tree, id, call);
                    }
                    return Ok(Reply::Bool(want));
                } else {
                    if !bounded_string(
                        host,
                        &mut self.scratch,
                        call.text(3)?,
                        self.tree.limits().attribute_bytes,
                    )? {
                        return Err(BindingError::Range("Attribute value byte limit exceeded"));
                    }
                    call.charge(self.scratch.len() as u32);
                    if sheet
                        && ((name == "rel" && !self.scratch.eq_ignore_ascii_case("stylesheet"))
                            || (name == "crossorigin"
                                && !self.scratch.is_empty()
                                && !self.scratch.eq_ignore_ascii_case("anonymous")))
                    {
                        return Err(BindingError::Type("Unsupported stylesheet attribute"));
                    }
                    if html("meta") && name == "name" && policy_name(&self.scratch) {
                        return Err(BindingError::Type("Unsupported metadata name"));
                    }
                    self.tree
                        .set_attribute(id, name, self.scratch.as_str(), fuel)
                        .map_err(edit)?;
                    if canvas_size {
                        self.canvases
                            .as_mut()
                            .ok_or(Termination::Fault(Fault::Corrupt))?
                            .forget(id);
                    }
                    if identity {
                        self.lookups.identified(&self.tree, id, call);
                    }
                    Ok(())
                }
            }
            SetInnerText => {
                self.tree
                    .set_inner_text(id, self.scratch.as_str(), fuel)
                    .map_err(edit)?;
                // Selectors and live lists use element slots without a
                // wrapper traversal. Register the fresh br nodes now.
                let mut next = self.tree.node(id).and_then(Node::first_child);
                while let Some(child) = next {
                    check(host)?;
                    call.charge(1);
                    let node = self
                        .tree
                        .node(child)
                        .ok_or(Termination::Fault(Fault::Corrupt))?;
                    next = node.next_sibling();
                    if node.element().is_some() {
                        self.expose(child)?;
                    }
                }
                Ok(())
            }
            SetText => match self.tree.node(id).map(Node::kind) {
                Some(NodeKind::Document | NodeKind::Doctype(_)) => Ok(()),
                Some(NodeKind::Text(_) | NodeKind::Comment(_)) => {
                    self.tree.set_data(id, self.scratch.as_str(), fuel)
                }
                _ => self.set_text(id, fuel),
            },
            Insert => {
                let node = self.resolve(call.number(2)?)?;
                let reference = call.number(3)?;
                let before = if reference == -1.0 {
                    None
                } else {
                    Some(self.resolve(reference)?)
                };
                let done = self.tree.insert_before(id, node, before, fuel);
                if done.is_ok() {
                    self.moved_base(node);
                }
                done
            }
            Remove => {
                let child = self.resolve(call.number(2)?)?;
                self.tree.remove_child(id, child, fuel)
            }
            Contents(position) => {
                self.insert_contents(host, call, id, position, fuel)?;
                Ok(())
            }
            _ => return Err(Termination::Fault(Fault::Corrupt).into()),
        }
        .map_err(edit)?;
        Ok(Reply::Undefined)
    }

    // DOM §4.2.6 converts strings before moving any nodes. An exception
    // while moving nodes can leave their new fragment parent observable.
    fn insert_contents(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        parent: NodeId,
        position: Position,
        fuel: &mut Fuel,
    ) -> Result<(), BindingError> {
        let count = call.number(2)? as u32;
        if count == 0 {
            return match position {
                Position::Replace => self.tree.replace_children(parent, None, fuel).map_err(edit),
                _ => Ok(()),
            };
        }
        let mut items = td_alloc::BudgetVec::with_capacity(self.tree.budget(), count as usize)
            .map_err(Termination::from)?;
        let mut fragment = None;
        let clean = self.tree.dropped_records() == 0 && self.tree.records().next().is_none();
        let mut moved = false;
        let result = (|| {
            for i in 0..count {
                check(host)?;
                let index = i.checked_add(3).ok_or(Termination::Fault(Fault::Corrupt))?;
                let item = match call.number(index) {
                    Ok(value) => (self.resolve(value)?, false),
                    Err(BindingError::Type(_)) => {
                        string(host, &mut self.scratch, call.text(index)?)?;
                        (
                            self.tree
                                .create_text(self.scratch.as_str(), fuel)
                                .map_err(edit)?,
                            true,
                        )
                    }
                    Err(e) => return Err(e),
                };
                items
                    .push_within_capacity(item)
                    .map_err(|_| Termination::Fault(Fault::Corrupt))?;
            }
            let node = if let [(id, _)] = items.as_slice() {
                *id
            } else {
                let root = self.tree.create_fragment(fuel).map_err(edit)?;
                fragment = Some(root);
                for &(id, fresh) in &items {
                    check(host)?;
                    let empty = self.tree.node(id).is_some_and(|n| {
                        matches!(n.kind(), NodeKind::DocumentFragment) && n.first_child().is_none()
                    });
                    self.tree.append_child(root, id, fuel).map_err(edit)?;
                    self.moved_base(id);
                    moved |= !fresh && !empty;
                }
                root
            };
            match position {
                Position::Replace => self.tree.replace_children(parent, Some(node), fuel),
                Position::End => self.tree.append_child(parent, node, fuel),
                Position::Before => {
                    let before = self.resolve(call.number(count.saturating_add(3))?)?;
                    self.tree.insert_before(parent, node, Some(before), fuel)
                }
                Position::ReplaceChild => {
                    let old = self.resolve(call.number(count.saturating_add(3))?)?;
                    self.tree.replace_child(parent, node, old, fuel)
                }
                Position::Start => {
                    // Building the fragment may already have moved the first child.
                    let first = self.tree.node(parent).and_then(Node::first_child);
                    self.tree.insert_before(parent, node, first, fuel)
                }
            }
            .map_err(edit)?;
            self.moved_base(node);
            Ok(())
        })();
        if result.is_err() {
            call.charge(count);
            // If only fresh text moved, the fragment was private and
            // its records need not force a rendering update.
            if !moved && clean {
                self.clear_records();
            }
            for &(id, fresh) in &items {
                if fresh && (!moved || self.tree.node(id).is_some_and(|n| n.parent().is_none())) {
                    self.free_node(id).map_err(edit)?;
                }
            }
        }
        if let Some(id) =
            fragment.filter(|&f| self.tree.node(f).is_some_and(|n| n.first_child().is_none()))
        {
            self.free_node(id).map_err(edit)?;
        }
        result
    }
}
