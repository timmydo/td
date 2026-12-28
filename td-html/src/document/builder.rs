use super::*;
use crate::html5::{Tag, TextMode, BYTE_CHARGE, NODE_CHARGE};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Initial,
    BeforeHtml,
    BeforeHead,
    Head,
    HeadNoscript,
    AfterHead,
    Body,
    Text,
    Table,
    TableText,
    Caption,
    ColumnGroup,
    TableBody,
    Row,
    Cell,
    Select,
    SelectTable,
    Template,
    AfterBody,
    AfterAfterBody,
}
pub(super) struct Builder<'a> {
    pub tok: Tokenizer<'a>,
    pub doc: Document,
    pub open: BudgetVec<NodeId>,
    pub active: BudgetVec<Option<NodeId>>,
    pub templates: BudgetVec<Mode>,
    pub mode: Mode,
    pub original: Mode,
    pub table_original: Mode,
    pub pending_table: BudgetString,
    names: BudgetVec<BudgetShared<BudgetString>>,
    #[cfg(test)]
    pub scalar_text: bool,
    pub foster: bool,
    pub head: Option<NodeId>,
    pub form: Option<NodeId>,
    pub ignore_lf: bool,
    // HTML's scripting flag: `noscript` holds raw text when it is on.
    pub scripting: bool,
    // The fragment case's context element, in no tree of this parse.
    context: Option<Element>,
    // Template insertion modes the context pushed, not a template on the
    // stack of open elements.
    context_templates: usize,
    // The fragment case's root html element, whose children are the result.
    root: Option<NodeId>,
}
/// The fragment parsing algorithm's inputs from the context element's
/// document (HTML's "Parsing HTML fragments").
pub(super) struct FragmentContext {
    pub element: Element,
    /// A form element is the context or one of its ancestors.
    pub form: bool,
    pub quirks: QuirksMode,
}
impl<'a> Builder<'a> {
    pub fn new(
        input: &'a str,
        limits: ParseLimits,
        memory: &td_alloc::Budget,
        scripting: bool,
    ) -> Result<Self, ParseError> {
        let tok = Tokenizer::with_budget(input, limits, memory)?;
        let root = NodeId::new(0)?;
        let mut b = Self {
            tok,
            doc: Document {
                blocks: None,
                projection: None,
                edited_base: false,
                nodes: BudgetVec::new(memory)?,
                generations: BudgetVec::new(memory)?,
                root,
                quirks: QuirksMode::NoQuirks,
                errors: 0,
                work: 0,
                charged_bytes: 0,
            },
            open: BudgetVec::new(memory)?,
            active: BudgetVec::new(memory)?,
            templates: BudgetVec::new(memory)?,
            mode: Mode::Initial,
            original: Mode::Body,
            table_original: Mode::Table,
            pending_table: BudgetString::new(memory)?,
            names: BudgetVec::new(memory)?,
            #[cfg(test)]
            scalar_text: false,
            foster: false,
            head: None,
            form: None,
            ignore_lf: false,
            scripting,
            context: None,
            context_templates: 0,
            root: None,
        };
        b.allocate(NodeKind::Document)?;
        Ok(b)
    }
    /// The fragment parsing algorithm's steps 1 to 11 for `context`; its
    /// result is the children of the root html element, the open stack's
    /// first entry.
    pub fn fragment(
        input: &'a str,
        limits: ParseLimits,
        memory: &td_alloc::Budget,
        scripting: bool,
        context: FragmentContext,
    ) -> Result<Self, ParseError> {
        let mut b = Self::new(input, limits, memory, scripting)?;
        // The markup is a string: a leading U+FEFF is its first character.
        b.tok.keep_leading_feff();
        // Step 2: the context's document's quirks mode.
        b.doc.quirks = context.quirks;
        let element = context.element;
        // Step 4: the tokenizer state for the context element.
        if element.namespace == Namespace::Html {
            let mode = match element.name.as_str() {
                "title" | "textarea" => TextMode::Rcdata,
                "style" | "xmp" | "iframe" | "noembed" | "noframes" => TextMode::Rawtext,
                "script" => TextMode::Script,
                "noscript" if scripting => TextMode::Rawtext,
                "plaintext" => TextMode::Plaintext,
                _ => TextMode::Data,
            };
            b.tok.set_text_mode(mode);
            // Step 8: a template context pushes "in template".
            if element.name == "template" {
                b.templates.try_push(Mode::Template)?;
                b.context_templates = 1;
            }
        }
        // Steps 5 to 7: a root html element, alone on the open stack. It
        // is left out of the document node, so the result's depths below
        // it are those it will have below its new parent.
        let tag = b.synthetic("html", false)?;
        let root = b.new_element(&tag, Namespace::Html)?;
        // The root is at depth 0, inside any bound.
        b.open.try_push(root)?;
        b.root = Some(root);
        b.context = Some(element);
        // Step 10.
        b.reset_mode()?;
        // Step 11: the form element pointer names a form outside this
        // parse, which no open element is (the document node never is).
        if context.form {
            b.form = Some(b.doc.root);
        }
        b.tok.set_foreign(
            b.adjusted_current_element()
                .is_some_and(|e| e.namespace != Namespace::Html),
        );
        Ok(b)
    }
    /// The root html element of a fragment parse.
    pub fn fragment_root(&self) -> Option<NodeId> {
        self.root
    }
    // HTML's "adjusted current node": the context element while only the
    // root is open in the fragment case, else the current node.
    pub fn adjusted_current_element(&self) -> Option<&Element> {
        match &self.context {
            Some(context) if self.open.len() == 1 => Some(context),
            _ => self.current_element(),
        }
    }
    // Whether a template element is on the stack of open elements: each
    // pushed a template insertion mode, which a template context's own
    // mode does not count as.
    pub fn template_open(&self) -> bool {
        self.templates.len() > self.context_templates
    }
    pub fn fragment_case(&self) -> bool {
        self.context.is_some()
    }
    #[cfg(test)]
    pub fn parse(mut self) -> Result<Document, ParseError> {
        self.run()?;
        Ok(self.finish())
    }
    /// The steps taken, `ParseLimits::work`'s units, refused or not: each
    /// is taken before the work it pays for.
    pub fn work(&self) -> usize {
        self.tok.work()
    }
    pub fn run(&mut self) -> Result<(), ParseError> {
        while let Some(token) = self.tok.next_token()? {
            if let Token::Text(s) = token {
                if self.bulk_text(&s) {
                    self.text_token(s)?;
                    continue;
                }
                for c in s.chars() {
                    if self.ignore_lf {
                        self.ignore_lf = false;
                        if c == '\n' {
                            continue;
                        }
                    }
                    self.character(c)?;
                }
            } else {
                self.ignore_lf = false;
                self.flush_table()?;
                self.process(&token)?;
                self.tok.recycle(token);
            }
            self.tok.set_foreign(
                self.adjusted_current_element()
                    .is_some_and(|e| e.namespace != Namespace::Html),
            );
        }
        self.flush_table()?;
        loop {
            self.step()?;
            match self.mode {
                Mode::Initial => {
                    self.doc.quirks = QuirksMode::Quirks;
                    self.mode = Mode::BeforeHtml;
                }
                Mode::BeforeHtml => {
                    self.insert_named("html")?;
                    self.mode = Mode::BeforeHead;
                }
                Mode::BeforeHead => {
                    self.head = Some(self.insert_named("head")?);
                    self.mode = Mode::Head;
                }
                Mode::Head | Mode::HeadNoscript => {
                    self.open.pop();
                    self.mode = if self.mode == Mode::Head {
                        Mode::AfterHead
                    } else {
                        Mode::Head
                    };
                }
                Mode::AfterHead => {
                    self.insert_named("body")?;
                    self.mode = Mode::Body;
                }
                Mode::Text => {
                    self.error();
                    self.open.pop();
                    self.mode = self.original;
                }
                _ if self.template_open() => {
                    self.close_template()?;
                }
                _ => break,
            }
        }
        Ok(())
    }
    pub fn finish(mut self) -> Document {
        self.doc.errors = self.doc.errors.saturating_add(self.tok.errors());
        self.doc.work = self.tok.work();
        self.doc.charged_bytes = self.tok.charged_bytes();
        self.doc
    }
    fn bulk_text(&self, text: &str) -> bool {
        #[cfg(test)]
        if self.scalar_text {
            return false;
        }
        !text.is_empty()
            && self.mode == Mode::Body
            && !self.ignore_lf
            && !self.foster
            && self.active.is_empty()
            && !self.foreign_text()
            && !text.contains('\0')
    }
    // In this state every scalar has the same insertion point and no repair,
    // preprocessing or formatting effect. Preserve its work/admission charges
    // while transferring a new token's owned backing directly into the arena.
    fn text_token(&mut self, text: BudgetString) -> Result<(), ParseError> {
        self.tok.budget.steps(text.chars().count())?;
        self.tok
            .budget
            .charge(text.len().saturating_mul(BYTE_CHARGE))?;
        let (parent, before) = self.location(None)?;
        let previous = match before {
            Some(id) => self.node(id)?.previous,
            None => self.node(parent)?.last,
        };
        if let Some(previous) = previous {
            if let NodeKind::Text(existing) = &mut self.node_mut(previous)?.kind {
                existing.try_push_str(&text)?;
                return Ok(());
            }
        }
        let id = self.allocate(NodeKind::Text(text))?;
        self.attach(id, parent, before)
    }
    pub fn step(&mut self) -> Result<(), ParseError> {
        self.tok.budget.step()
    }
    pub fn error(&mut self) {
        self.doc.errors = self.doc.errors.saturating_add(1);
    }
    pub fn node(&self, id: NodeId) -> Result<&Node, ParseError> {
        self.doc.node(id).ok_or(ParseError::State)
    }
    pub fn node_mut(&mut self, id: NodeId) -> Result<&mut Node, ParseError> {
        self.doc.nodes.get_mut(id.index()).ok_or(ParseError::State)
    }
    pub fn current(&self) -> NodeId {
        self.open.last().copied().unwrap_or(self.doc.root)
    }
    pub fn current_element(&self) -> Option<&Element> {
        self.doc.node(self.current()).and_then(Node::element)
    }
    pub fn is(&self, id: NodeId, name: &str) -> bool {
        self.doc
            .node(id)
            .and_then(Node::element)
            .is_some_and(|e| e.namespace == Namespace::Html && e.name == name)
    }
    pub fn current_is(&self, name: &str) -> bool {
        self.is(self.current(), name)
    }
    pub fn allocate(&mut self, kind: NodeKind) -> Result<NodeId, ParseError> {
        if self.doc.nodes.len() >= self.tok.budget.limits.nodes {
            return Err(ParseError::Nodes);
        }
        self.tok.budget.charge(NODE_CHARGE)?;
        let id = NodeId::new(self.doc.nodes.len())?;
        self.doc.nodes.try_push(Node {
            kind,
            parent: None,
            first: None,
            last: None,
            previous: None,
            next: None,
        })?;
        Ok(id)
    }
    pub fn intern(&mut self, text: &str) -> Result<BudgetShared<BudgetString>, ParseError> {
        self.tok
            .budget
            .charge(text.len().saturating_mul(BYTE_CHARGE))?;
        let mut low = 0;
        let mut high = self.names.len();
        while low < high {
            let mid = low + (high - low) / 2;
            let name = self.names.get(mid).ok_or(ParseError::State)?;
            self.tok
                .budget
                .steps(name.len().min(text.len()).saturating_add(1))?;
            match name.as_str().cmp(text) {
                core::cmp::Ordering::Equal => return Ok(name.try_clone()?),
                core::cmp::Ordering::Less => low = mid + 1,
                core::cmp::Ordering::Greater => high = mid,
            }
        }
        self.tok.budget.steps(self.names.len() - low)?;
        let name = BudgetShared::new(
            &self.tok.budget.memory,
            BudgetString::copy(&self.tok.budget.memory, text)?,
        )?;
        self.names.try_push(name.try_clone()?)?;
        self.names
            .get_mut(low..)
            .ok_or(ParseError::State)?
            .rotate_right(1);
        Ok(name)
    }
    pub fn owned(&mut self, s: &str) -> Result<BudgetString, ParseError> {
        self.tok
            .budget
            .charge(s.len().saturating_mul(BYTE_CHARGE))?;
        Ok(BudgetString::copy(&self.tok.budget.memory, s)?)
    }
    pub fn depth(&mut self, id: NodeId) -> Result<usize, ParseError> {
        let mut n = 0;
        let mut current = Some(id);
        while let Some(id) = current {
            self.step()?;
            current = self.node(id)?.parent;
            if current.is_some() {
                n += 1;
            }
            if n > self.tok.budget.limits.depth {
                return Err(ParseError::Depth);
            }
        }
        Ok(n)
    }
    pub fn attach(
        &mut self,
        id: NodeId,
        parent: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), ParseError> {
        let mut ancestor = Some(parent);
        while let Some(a) = ancestor {
            self.step()?;
            if a == id {
                return Err(ParseError::State);
            }
            ancestor = self.node(a)?.parent;
        }
        let base = self.depth(parent)?.saturating_add(1);
        let mut cursor = id;
        let mut depth = base;
        loop {
            self.step()?;
            if depth > self.tok.budget.limits.depth {
                return Err(ParseError::Depth);
            }
            if let Some(child) = self.node(cursor)?.first {
                cursor = child;
                depth += 1;
                continue;
            }
            loop {
                if cursor == id {
                    break;
                }
                if let Some(next) = self.node(cursor)?.next {
                    cursor = next;
                    break;
                }
                cursor = self.node(cursor)?.parent.ok_or(ParseError::State)?;
                depth = depth.saturating_sub(1);
            }
            if cursor == id {
                break;
            }
        }
        if let Some(before) = before {
            if self.node(before)?.parent != Some(parent) || before == id {
                return Err(ParseError::State);
            }
        }
        self.detach(id)?;
        let previous = if let Some(before) = before {
            self.node(before)?.previous
        } else {
            self.node(parent)?.last
        };
        {
            let n = self.node_mut(id)?;
            n.parent = Some(parent);
            n.previous = previous;
            n.next = before;
        }
        if let Some(previous) = previous {
            self.node_mut(previous)?.next = Some(id);
        } else {
            self.node_mut(parent)?.first = Some(id);
        }
        if let Some(before) = before {
            self.node_mut(before)?.previous = Some(id);
        } else {
            self.node_mut(parent)?.last = Some(id);
        }
        Ok(())
    }
    pub fn detach(&mut self, id: NodeId) -> Result<(), ParseError> {
        let n = self.node(id)?;
        let (parent, previous, next) = (n.parent, n.previous, n.next);
        if let Some(parent) = parent {
            if let Some(p) = previous {
                self.node_mut(p)?.next = next;
            } else {
                self.node_mut(parent)?.first = next;
            }
            if let Some(n) = next {
                self.node_mut(n)?.previous = previous;
            } else {
                self.node_mut(parent)?.last = previous;
            }
        }
        let n = self.node_mut(id)?;
        n.parent = None;
        n.previous = None;
        n.next = None;
        Ok(())
    }
    pub fn location(
        &mut self,
        target: Option<NodeId>,
    ) -> Result<(NodeId, Option<NodeId>), ParseError> {
        let mut parent = target.unwrap_or_else(|| self.current());
        let mut before = None;
        if self.foster
            && ["table", "tbody", "tfoot", "thead", "tr"]
                .iter()
                .any(|n| self.is(parent, n))
        {
            let mut table = None;
            let mut template = None;
            for i in (0..self.open.len()).rev() {
                self.step()?;
                let id = *self.open.get(i).ok_or(ParseError::State)?;
                if template.is_none() && self.is(id, "template") {
                    template = Some((i, id));
                }
                if table.is_none() && self.is(id, "table") {
                    table = Some((i, id));
                }
            }
            if let Some((ti, id)) = template.filter(|(ti, _)| table.is_none_or(|(i, _)| *ti > i)) {
                let _ = ti;
                parent = id;
            } else if let Some((i, id)) = table {
                if let Some(p) = self.node(id)?.parent {
                    parent = p;
                    before = Some(id);
                } else {
                    parent = *self
                        .open
                        .get(i.saturating_sub(1))
                        .ok_or(ParseError::State)?;
                }
            } else {
                parent = self.open.first().copied().unwrap_or(self.doc.root);
            }
        }
        if let Some(fragment) = self
            .node(parent)?
            .element()
            .and_then(|e| e.template_contents)
        {
            parent = fragment;
        }
        Ok((parent, before))
    }
    pub fn push_open(&mut self, id: NodeId) -> Result<(), ParseError> {
        self.open_room()?;
        self.open.try_push(id)?;
        Ok(())
    }
    // Whether another element may open within `limits.depth`. A
    // document's html element is at depth 1, a fragment's root at depth
    // 0, so the root does not count against the bound.
    pub fn open_room(&self) -> Result<(), ParseError> {
        let open = self
            .open
            .len()
            .saturating_sub(usize::from(self.root.is_some()));
        if open >= self.tok.budget.limits.depth {
            return Err(ParseError::Depth);
        }
        Ok(())
    }
    pub fn new_element(&mut self, tag: &Tag, namespace: Namespace) -> Result<NodeId, ParseError> {
        let name = self.intern(super::foreign::element_name(&tag.name, namespace))?;
        let mut html_integration = namespace == Namespace::Svg
            && matches!(name.as_str(), "foreignObject" | "desc" | "title");
        let mut attributes =
            td_alloc::BudgetVec::with_capacity(&self.tok.budget.memory, tag.attributes.len())?;
        for a in &tag.attributes {
            self.step()?;
            if namespace == Namespace::MathMl && name == "annotation-xml" && a.name == "encoding" {
                html_integration = a.value.eq_ignore_ascii_case("text/html")
                    || a.value.eq_ignore_ascii_case("application/xhtml+xml");
            }
            attributes.try_push(self.convert_attribute(a, namespace)?)?;
        }
        self.allocate(NodeKind::Element(Element {
            edited_link: self.fragment_case() && namespace == Namespace::Html && name == "a",
            name,
            namespace,
            attributes,
            template_contents: None,
            html_integration,
            duplicate_attributes: tag.duplicate_attributes,
        }))
    }
    pub fn insert_element(
        &mut self,
        tag: &Tag,
        namespace: Namespace,
        push: bool,
    ) -> Result<NodeId, ParseError> {
        let id = self.new_element(tag, namespace)?;
        let (parent, before) = self.location(None)?;
        self.attach(id, parent, before)?;
        if push {
            self.push_open(id)?;
        }
        Ok(id)
    }
    pub fn insert_named(&mut self, name: &str) -> Result<NodeId, ParseError> {
        let tag = self.synthetic(name, false)?;
        self.insert_element(&tag, Namespace::Html, true)
    }
    pub fn synthetic(&mut self, name: &str, end: bool) -> Result<Tag, ParseError> {
        Ok(Tag {
            name: self.owned(name)?,
            attributes: BudgetVec::new(&self.tok.budget.memory)?,
            duplicate_attributes: false,
            self_closing: false,
            end,
        })
    }
    pub fn merge_attributes(&mut self, id: NodeId, tag: &Tag) -> Result<(), ParseError> {
        for a in &tag.attributes {
            let count = self
                .node(id)?
                .element()
                .ok_or(ParseError::State)?
                .attributes
                .len();
            let mut found = false;
            for i in 0..count {
                self.step()?;
                if self
                    .node(id)?
                    .element()
                    .and_then(|e| e.attributes.get(i))
                    .is_some_and(|old| {
                        old.namespace == AttributeNamespace::None
                            && old.name.as_str() == a.name.as_str()
                    })
                {
                    found = true;
                    break;
                }
            }
            if found {
                continue;
            }
            if count >= self.tok.budget.limits.attributes_per_tag {
                return Err(ParseError::AttributesPerTag);
            }
            let attr = self.convert_attribute(a, Namespace::Html)?;
            if let NodeKind::Element(e) = &mut self.node_mut(id)?.kind {
                e.attributes.try_push(attr)?;
            }
        }
        Ok(())
    }
    pub fn text(&mut self, c: char) -> Result<(), ParseError> {
        let (parent, before) = self.location(None)?;
        let previous = if let Some(before) = before {
            self.node(before)?.previous
        } else {
            self.node(parent)?.last
        };
        self.tok.budget.charge(c.len_utf8() * BYTE_CHARGE)?;
        if let Some(previous) = previous {
            if let NodeKind::Text(s) = &mut self.node_mut(previous)?.kind {
                s.try_push(c)?;
                return Ok(());
            }
        }
        let mut s = BudgetString::new(&self.tok.budget.memory)?;
        s.try_push(c)?;
        let id = self.allocate(NodeKind::Text(s))?;
        self.attach(id, parent, before)
    }
    pub fn comment(&mut self, s: &str, parent: NodeId) -> Result<(), ParseError> {
        let parent = self
            .node(parent)?
            .element()
            .and_then(|e| e.template_contents)
            .unwrap_or(parent);
        let text = self.owned(s)?;
        let id = self.allocate(NodeKind::Comment(text))?;
        self.attach(id, parent, None)
    }
    pub fn open_position(&mut self, id: NodeId) -> Result<Option<usize>, ParseError> {
        for i in (0..self.open.len()).rev() {
            self.step()?;
            if self.open.get(i) == Some(&id) {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }
    pub fn find_open(&mut self, name: &str) -> Result<Option<usize>, ParseError> {
        for i in (0..self.open.len()).rev() {
            self.step()?;
            if self.open.get(i).is_some_and(|id| self.is(*id, name)) {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }
    pub fn pop_through(&mut self, name: &str) -> Result<(), ParseError> {
        if let Some(i) = self.find_open(name)? {
            self.open.truncate(i);
        }
        Ok(())
    }
    pub fn scoped(&mut self, name: &str, kind: &str) -> Result<bool, ParseError> {
        for i in (0..self.open.len()).rev() {
            self.step()?;
            let id = *self.open.get(i).ok_or(ParseError::State)?;
            if self.is(id, name) {
                return Ok(true);
            }
            let e = self.node(id)?.element().ok_or(ParseError::State)?;
            if kind == "select" {
                if e.namespace != Namespace::Html
                    || !matches!(e.name.as_str(), "option" | "optgroup")
                {
                    return Ok(false);
                }
                continue;
            }
            let stop = if kind == "table" {
                e.namespace == Namespace::Html
                    && matches!(e.name.as_str(), "html" | "table" | "template")
            } else {
                super::foreign::scope_boundary(e)
                    || (kind == "button" && self.is(id, "button"))
                    || (kind == "list" && (self.is(id, "ol") || self.is(id, "ul")))
            };
            if stop {
                return Ok(false);
            }
        }
        Ok(false)
    }
    pub fn implied(&mut self, except: &str, thorough: bool) -> Result<(), ParseError> {
        loop {
            self.step()?;
            let pop = self.current_element().is_some_and(|e| {
                e.namespace == Namespace::Html
                    && e.name != except
                    && (matches!(
                        e.name.as_str(),
                        "dd" | "dt"
                            | "li"
                            | "optgroup"
                            | "option"
                            | "p"
                            | "rb"
                            | "rp"
                            | "rt"
                            | "rtc"
                    ) || (thorough
                        && matches!(
                            e.name.as_str(),
                            "caption"
                                | "colgroup"
                                | "tbody"
                                | "td"
                                | "tfoot"
                                | "th"
                                | "thead"
                                | "tr"
                        )))
            });
            if !pop {
                break;
            }
            self.open.pop();
        }
        Ok(())
    }
    pub fn close_p(&mut self) -> Result<(), ParseError> {
        if !self.scoped("p", "button")? {
            self.insert_named("p")?;
        }
        self.implied("p", false)?;
        self.pop_through("p")
    }
    // HTML's "reset the insertion mode appropriately"; at the first open
    // element `last` is set, and in the fragment case that node is the
    // context element.
    pub fn reset_mode(&mut self) -> Result<(), ParseError> {
        for i in (0..self.open.len()).rev() {
            self.step()?;
            let last = i == 0;
            let id = *self.open.get(i).ok_or(ParseError::State)?;
            let e = match (&self.context, last) {
                (Some(context), true) => context,
                _ => match self.node(id)?.element() {
                    Some(e) => e,
                    None => continue,
                },
            };
            if e.namespace != Namespace::Html {
                continue;
            }
            let mode = match e.name.as_str() {
                "select" => {
                    let mut table = false;
                    for j in (0..i).rev() {
                        self.step()?;
                        let id = *self.open.get(j).ok_or(ParseError::State)?;
                        if self.is(id, "template") {
                            break;
                        }
                        if self.is(id, "table") {
                            table = true;
                            break;
                        }
                    }
                    if table {
                        Mode::SelectTable
                    } else {
                        Mode::Select
                    }
                }
                "td" | "th" if !last => Mode::Cell,
                "tr" => Mode::Row,
                "tbody" | "thead" | "tfoot" => Mode::TableBody,
                "caption" => Mode::Caption,
                "colgroup" => Mode::ColumnGroup,
                "table" => Mode::Table,
                "template" => self.templates.last().copied().unwrap_or(Mode::Template),
                "head" if !last => Mode::Head,
                "body" => Mode::Body,
                "html" => {
                    if self.head.is_some() {
                        Mode::AfterHead
                    } else {
                        Mode::BeforeHead
                    }
                }
                _ => continue,
            };
            self.mode = mode;
            return Ok(());
        }
        self.mode = Mode::Body;
        Ok(())
    }
    pub fn clear_to(&mut self, names: &[&str]) -> Result<(), ParseError> {
        loop {
            self.step()?;
            if self.open.is_empty() || names.iter().any(|n| self.current_is(n)) {
                return Ok(());
            }
            self.open.pop();
        }
    }
    pub fn clear_active(&mut self) -> Result<(), ParseError> {
        while let Some(x) = self.active.pop() {
            self.step()?;
            if x.is_none() {
                break;
            }
        }
        Ok(())
    }
    pub fn close_template(&mut self) -> Result<(), ParseError> {
        if self.find_open("template")?.is_none() {
            self.error();
            return Ok(());
        }
        self.implied("", true)?;
        self.pop_through("template")?;
        self.clear_active()?;
        self.templates.pop();
        self.reset_mode()
    }
    pub fn start_text(&mut self, tag: &Tag, mode: TextMode) -> Result<(), ParseError> {
        self.insert_element(tag, Namespace::Html, true)?;
        self.tok.set_text_mode(mode);
        self.original = self.mode;
        self.mode = Mode::Text;
        Ok(())
    }
    pub fn flush_table(&mut self) -> Result<(), ParseError> {
        if self.mode != Mode::TableText {
            return Ok(());
        }
        let pending = core::mem::replace(
            &mut self.pending_table,
            BudgetString::new(&self.tok.budget.memory)?,
        );
        self.mode = self.table_original;
        if pending.chars().all(super::ws) {
            for c in pending.chars() {
                self.text(c)?;
            }
        } else {
            self.error();
            self.foster = true;
            for c in pending.chars() {
                self.body_character(c)?;
            }
            self.foster = false;
        }
        Ok(())
    }
}
