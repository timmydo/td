//! Context-sensitive parsing, binding admission and HTML serialization.
use super::*;
use td_html::document::{Element, Node, NodeKind, ParseOptions};

const BAD: Termination = Termination::Fault(Fault::Corrupt);
const READ_ONLY: BindingError = BindingError::Type("NoModificationAllowedError");
const LIMIT: BindingError = BindingError::Range("HTML exceeds document limit");

enum Change {
    Children,
    Replace(NodeId),
    Insert(Option<NodeId>),
}

struct Placement {
    parent: NodeId,
    context: Option<NodeId>,
    change: Change,
}

// HTML §8.5. A fragment parent, or the html context of insertAdjacentHTML,
// needs a separate body as parsing context, never as the insertion parent.
fn placement(
    tree: &MutableDocument,
    id: NodeId,
    position: StrView<'_>,
) -> Result<Option<Placement>, BindingError> {
    let node = tree.node(id).ok_or(BAD)?;
    let element = node.element().ok_or(BAD)?;
    let is = |name: &[u8]| position.same(StrView::Latin1(name));
    if is(b"innerHTML") {
        return Ok(Some(Placement {
            parent: element.template_contents.unwrap_or(id),
            context: Some(id),
            change: Change::Children,
        }));
    }
    let outer = is(b"outerHTML");
    let (parent, change) = if is(b"afterbegin") {
        (id, Change::Insert(node.first_child()))
    } else if is(b"beforeend") {
        (id, Change::Insert(None))
    } else {
        let Some(parent) = node.parent() else {
            return if outer { Ok(None) } else { Err(READ_ONLY) };
        };
        let change = if outer {
            Change::Replace(id)
        } else if is(b"beforebegin") {
            Change::Insert(Some(id))
        } else if is(b"afterend") {
            Change::Insert(node.next_sibling())
        } else {
            return Err(BAD.into());
        };
        (parent, change)
    };
    let context = match tree.node(parent).ok_or(BAD)?.kind() {
        NodeKind::Document => return Err(READ_ONLY),
        NodeKind::DocumentFragment => None,
        NodeKind::Element(e) if !outer && e.namespace == Namespace::Html && e.name == "html" => {
            None
        }
        NodeKind::Element(_) => Some(parent),
        _ => return Err(BAD.into()),
    };
    Ok(Some(Placement {
        parent,
        context,
        change,
    }))
}

// Only HTML anchors can introduce navigation attributes.
// The host checks style imports at startup. Handlers and script are inert.
pub(super) fn allowed(e: &Element) -> bool {
    if e.namespace == Namespace::Html && e.name == "form" {
        return false;
    }
    e.attributes
        .iter()
        .all(|a| anchor(e, &a.name) || !routes(a.name.as_str()))
}

pub(super) fn anchor(e: &Element, name: &str) -> bool {
    e.namespace == Namespace::Html && e.name == "a" && matches!(name, "href" | "target" | "rel")
}

pub(super) fn routes(name: &str) -> bool {
    matches!(
        name,
        "action"
            | "archive"
            | "background"
            | "base"
            | "cite"
            | "classid"
            | "code"
            | "codebase"
            | "data"
            | "download"
            | "dynsrc"
            | "enctype"
            | "form"
            | "formaction"
            | "formenctype"
            | "formmethod"
            | "formnovalidate"
            | "formtarget"
            | "href"
            | "http-equiv"
            | "imagesrcset"
            | "longdesc"
            | "lowsrc"
            | "manifest"
            | "method"
            | "ping"
            | "poster"
            | "profile"
            | "src"
            | "srcdoc"
            | "srcset"
            | "target"
            | "usemap"
            | "xlink:href"
            | "xml:base"
    )
}

impl Dom {
    pub(super) fn set_html(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        id: NodeId,
        scripting: bool,
    ) -> Result<Reply<'static>, BindingError> {
        let location = call.text(2)?;
        let place =
            if let Some((owner, _)) = self.shadows.iter().find(|(_, fragment)| *fragment == id) {
                if !location.same(StrView::Latin1(b"innerHTML")) {
                    return Err(READ_ONLY);
                }
                Some(Placement {
                    parent: id,
                    context: Some(*owner),
                    change: Change::Children,
                })
            } else {
                placement(&self.tree, id, location)?
            };
        let Some(place) = place else {
            return Ok(Reply::Undefined);
        };
        if !bounded_string(
            host,
            &mut self.scratch,
            call.text(3)?,
            self.tree.limits().input,
        )? {
            return Err(LIMIT);
        }
        let mut fuel = Fuel::new(MAX_WORK);
        let result = self.fragment(host, call, place, scripting, &mut fuel);
        call.charge((MAX_WORK - fuel.left()) as u32);
        self.trim();
        result?;
        Ok(Reply::Undefined)
    }

    fn fragment(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        place: Placement,
        scripting: bool,
        fuel: &mut Fuel,
    ) -> Result<(), BindingError> {
        check(host)?;
        let before = self.tree.live_nodes();
        let context = match place.context {
            Some(id) => id,
            None => self
                .tree
                .create_element("body", Namespace::Html, fuel)
                .map_err(edit)?,
        };
        let parsed = self.tree.parse_fragment(
            context,
            self.scratch.as_str(),
            ParseOptions { scripting },
            fuel,
        );
        if place.context.is_none() {
            self.free_node(context).map_err(refusal)?;
        }
        let fragment = parsed.map_err(edit)?;
        // Inspect every parsed node before committing, including nested
        // template contents. Keep the ids for registration or rollback.
        let count = self.tree.live_nodes().checked_sub(before).ok_or(BAD)?;
        let mut fresh = td_alloc::BudgetVec::with_capacity(self.tree.budget(), count)
            .map_err(Termination::from)?;
        fresh.try_push(fragment).map_err(Termination::from)?;
        let mut accepted = true;
        let mut inputs = 0;
        let mut i = 0;
        while let Some(&id) = fresh.get(i) {
            i += 1;
            check(host)?;
            let node = self.tree.node(id).ok_or(BAD)?;
            call.charge(3);
            if let Some(e) = node.element() {
                call.charge(e.attributes.len() as u32);
                accepted &= allowed(e);
                inputs += usize::from(e.namespace == Namespace::Html && e.name == "input");
                if let Some(contents) = e.template_contents {
                    fresh.try_push(contents).map_err(Termination::from)?;
                }
            }
            for (child, _) in self.tree.document().children(id) {
                check(host)?;
                fresh.try_push(child).map_err(Termination::from)?;
            }
        }
        if fresh.len() != count {
            return Err(BAD.into());
        }
        let result = if !accepted {
            Err(BindingError::Type("Unsupported fragment"))
        } else {
            match place.change {
                Change::Children => self
                    .tree
                    .replace_children(place.parent, Some(fragment), fuel),
                Change::Replace(old) => self.tree.replace_child(place.parent, fragment, old, fuel),
                Change::Insert(before) => {
                    self.tree
                        .insert_before(place.parent, fragment, before, fuel)
                }
            }
            .map_err(edit)
        };
        if let Err(error) = result {
            // No wrapper or mutation record can refer to these nodes.
            while let Some(id) = fresh.pop() {
                check(host)?;
                self.free_node(id).map_err(refusal)?;
            }
            return Err(error);
        }
        self.free_node(fragment).map_err(refusal)?;
        // Parse order can differ from traversal order. Visit slots in
        // order to append new controls to the sorted input table.
        let added = fresh.get_mut(1..).ok_or(BAD)?;
        if inputs > 1 {
            call.charge((added.len() as u32).saturating_mul(20));
            added.sort_unstable_by_key(|id| id.index());
        }
        for &id in added.iter() {
            check(host)?;
            if let Some(e) = self.tree.node(id).ok_or(BAD)?.element() {
                if e.namespace == Namespace::Html && e.name == "input" {
                    call.charge(self.controls.len() as u32);
                    call.charge(e.attribute("value").map_or(0, |s| s.len() as u32));
                    self.controls.register(id, e, false)?;
                }
                self.lookups.identified(&self.tree, id, call);
                self.expose(id)?;
            }
        }
        Ok(())
    }
}

// HTML §13.3. Foreign elements with the same local names are ordinary
// containers and their text is escaped normally.
fn void(e: &Element) -> bool {
    e.namespace == Namespace::Html
        && matches!(
            e.name.as_str(),
            "area"
                | "base"
                | "basefont"
                | "bgsound"
                | "br"
                | "col"
                | "embed"
                | "frame"
                | "hr"
                | "img"
                | "input"
                | "keygen"
                | "link"
                | "meta"
                | "param"
                | "source"
                | "track"
                | "wbr"
        )
}

fn raw(e: &Element) -> bool {
    e.namespace == Namespace::Html
        && matches!(
            e.name.as_str(),
            "style"
                | "script"
                | "xmp"
                | "iframe"
                | "noembed"
                | "noframes"
                | "plaintext"
                | "noscript"
        )
}

struct Writer<'a> {
    out: &'a mut BudgetString,
    limit: usize,
    host: &'a mut dyn Host,
}

impl Writer<'_> {
    fn write(&mut self, s: &str) -> Result<(), BindingError> {
        if s.len() > self.limit.saturating_sub(self.out.len()) {
            return Err(LIMIT);
        }
        self.out.try_push_str(s).map_err(Termination::from)?;
        Ok(())
    }
    fn escape(&mut self, text: &str, attribute: bool) -> Result<(), BindingError> {
        if text.len() > self.limit.saturating_sub(self.out.len()) {
            return Err(LIMIT);
        }
        let mut start = 0;
        for (i, (at, c)) in text.char_indices().enumerate() {
            if i % 1024 == 0 {
                check(self.host)?;
            }
            let entity = match c {
                '&' => "&amp;",
                '\u{a0}' => "&nbsp;",
                '"' if attribute => "&quot;",
                '<' => "&lt;",
                '>' => "&gt;",
                _ => continue,
            };
            self.write(text.get(start..at).ok_or(BAD)?)?;
            self.write(entity)?;
            start = at + c.len_utf8();
        }
        self.write(text.get(start..).ok_or(BAD)?)
    }

    fn open(
        &mut self,
        id: NodeId,
        e: &Element,
        controls: &Controls,
        call: &mut Binding<'_>,
    ) -> Result<(), BindingError> {
        self.write("<")?;
        self.write(e.name.as_str())?;
        for a in &e.attributes {
            let name = a.name.as_str();
            call.charge(1);
            if a.namespace == td_html::document::AttributeNamespace::None
                && !controls.visible(id, e, name)
            {
                continue;
            }
            self.write(" ")?;
            if let Some(prefix) = a.prefix {
                self.write(prefix.as_str())?;
                self.write(":")?;
            }
            self.write(name)?;
            self.write("=\"")?;
            call.charge(a.value.len() as u32);
            self.escape(a.value.as_str(), true)?;
            self.write("\"")?;
        }
        self.write(">")
    }

    fn serialize(
        &mut self,
        doc: &Document,
        controls: &Controls,
        call: &mut Binding<'_>,
        root: NodeId,
        outer: bool,
    ) -> Result<(), BindingError> {
        // A template's contents are a separate root. Nested hosts can
        // outgrow the document's parent-chain bound.
        let mut stack = BudgetVec::new(doc.budget()).map_err(Termination::from)?;
        stack.try_push((root, false)).map_err(Termination::from)?;
        while let Some((id, close)) = stack.pop() {
            check(self.host)?;
            call.charge(1);
            let node = doc.node(id).ok_or(BAD)?;
            if close {
                self.write("</")?;
                self.write(node.element().ok_or(BAD)?.name.as_str())?;
                self.write(">")?;
                continue;
            }
            if let Some(next) = node.next_sibling().filter(|_| id != root) {
                stack.try_push((next, false)).map_err(Termination::from)?;
            }
            match node.kind() {
                NodeKind::Element(e) => {
                    let tags = outer || id != root;
                    if tags {
                        self.open(id, e, controls, call)?;
                    }
                    if void(e) {
                        continue;
                    }
                    if tags {
                        stack.try_push((id, true)).map_err(Termination::from)?;
                    }
                    let parent = e.template_contents.unwrap_or(id);
                    if let Some(child) = doc.node(parent).ok_or(BAD)?.first_child() {
                        stack.try_push((child, false)).map_err(Termination::from)?;
                    }
                }
                NodeKind::DocumentFragment if id == root && !outer => {
                    if let Some(first) = node.first_child() {
                        stack.try_push((first, false)).map_err(Termination::from)?;
                    }
                }
                NodeKind::Text(s) => {
                    call.charge(s.len() as u32);
                    if node
                        .parent()
                        .and_then(|p| doc.node(p))
                        .and_then(Node::element)
                        .is_some_and(raw)
                    {
                        self.write(s.as_str())?;
                    } else {
                        self.escape(s.as_str(), false)?;
                    }
                }
                NodeKind::Comment(s) => {
                    self.write("<!--")?;
                    self.write(s.as_str())?;
                    self.write("-->")?;
                }
                _ => return Err(BAD.into()),
            }
        }
        Ok(())
    }
}

impl Dom {
    pub(super) fn html(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        id: NodeId,
    ) -> Result<Reply<'_>, BindingError> {
        let outer = call.number(2)? != 0.0;
        self.scratch.clear();
        let result = Writer {
            out: &mut self.scratch,
            limit: self.tree.limits().input,
            host,
        }
        .serialize(self.tree.document(), &self.controls, call, id, outer);
        call.charge(self.scratch.len() as u32);
        if let Err(err) = result {
            self.trim();
            return Err(err);
        }
        Ok(Reply::Text(self.scratch.as_str()))
    }
}
