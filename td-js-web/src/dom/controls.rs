//! Explicit, public page input only. The browser keeps private fields,
//! editor state, files, focus, default actions and submission.
use td_alloc::{Budget, BudgetError, BudgetMap, BudgetString};
use td_css::selectors::State;
use td_dom::StateProvider;
use td_html::document::{Document, Element, Namespace, NodeId};
use td_html::html5::MAX_ATTRIBUTE_BYTES;
use td_js::{Binding, BindingError, Host, Reply, Termination};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Down,
    Up,
}

/// A page key admitted by the caller, excluding private editor input
/// and browser shortcuts.
#[derive(Clone, Copy, Debug)]
pub struct KeyEvent<'a> {
    pub kind: KeyKind,
    pub key: &'a str,
    pub code: &'a str,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    pub repeat: bool,
}
impl KeyEvent<'_> {
    pub(crate) fn name(self) -> &'static str {
        match self.kind {
            KeyKind::Down => "keydown",
            KeyKind::Up => "keyup",
        }
    }
    pub(crate) fn flags(self) -> f64 {
        f64::from(
            u8::from(self.shift)
                | (u8::from(self.ctrl) << 1)
                | (u8::from(self.alt) << 2)
                | (u8::from(self.meta) << 3)
                | (u8::from(self.repeat) << 4),
        )
    }
}

/// Public state for the supported controls, independent of attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control<'a> {
    Text(&'a str),
    Checkbox(bool),
}

enum TextState {
    Created,
    Default,
    Edited,
}

enum Value {
    Text(BudgetString, TextState),
    Checkbox(bool),
}
pub(crate) struct Controls {
    fields: BudgetMap<usize, (NodeId, Value)>,
    pub dirty: bool,
    pub writes: u64,
    pub(super) bytes: usize,
}

fn input(e: &Element) -> bool {
    e.namespace == Namespace::Html && e.name.as_str() == "input"
}

fn single_line(memory: &Budget, value: &str) -> Result<BudgetString, BudgetError> {
    let breaks = value.bytes().filter(|b| matches!(b, b'\r' | b'\n')).count();
    if breaks == 0 {
        return BudgetString::copy(memory, value);
    }
    let mut out = td_alloc::BudgetString::with_capacity(memory, value.len() - breaks)?;
    for ch in value.chars().filter(|c| !matches!(c, '\r' | '\n')) {
        out.try_push(ch)?;
    }
    Ok(out)
}

impl Controls {
    pub fn new(memory: &Budget) -> Result<Self, Termination> {
        Ok(Self {
            fields: BudgetMap::new(memory)?,
            dirty: false,
            writes: 0,
            bytes: 0,
        })
    }
    pub fn len(&self) -> usize {
        self.fields.len()
    }
    pub fn register(&mut self, id: NodeId, e: &Element, created: bool) -> Result<(), Termination> {
        if !input(e)
            || e.attribute("autocomplete")
                .is_some_and(|a| !a.eq_ignore_ascii_case("on") && !a.eq_ignore_ascii_case("off"))
        {
            return Ok(());
        }
        let ty = e.attribute("type").unwrap_or("text");
        let value = if ty.eq_ignore_ascii_case("checkbox") {
            Value::Checkbox(e.attribute("checked").is_some())
        } else if ty.eq_ignore_ascii_case("text") || ty.eq_ignore_ascii_case("search") {
            Value::Text(
                single_line(self.fields.budget(), e.attribute("value").unwrap_or(""))?,
                if created {
                    TextState::Created
                } else {
                    TextState::Default
                },
            )
        } else {
            return Ok(());
        };
        if let Value::Text(s, _) = &value {
            self.bytes = self.bytes.saturating_add(s.len());
        }
        if let Some((_, Value::Text(old, _))) = self.fields.try_insert(id.index(), (id, value))? {
            self.bytes = self.bytes.saturating_sub(old.len());
        }
        Ok(())
    }
    pub fn read(&self, id: NodeId) -> Option<Control<'_>> {
        let (slot, value) = self.fields.get(&id.index())?;
        (*slot == id).then_some(match value {
            Value::Text(s, _) => Control::Text(s.as_str()),
            Value::Checkbox(b) => Control::Checkbox(*b),
        })
    }
    // Copy only from the public table. No browser editor, files or
    // previous user interaction belongs to the new control.
    pub(super) fn copy_fields(
        &mut self,
        pairs: &[(NodeId, NodeId)],
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<(), Termination> {
        let mut copies = td_alloc::BudgetVec::new(self.fields.budget())?;
        if self.fields.is_empty() {
            return Ok(());
        }
        for &(from, to) in pairs {
            super::check(host)?;
            call.charge(20);
            let value = match self.read(from) {
                Some(Control::Text(s)) => {
                    call.charge(s.len() as u32);
                    Value::Text(
                        BudgetString::copy(self.fields.budget(), s)?,
                        TextState::Default,
                    )
                }
                Some(Control::Checkbox(c)) => Value::Checkbox(c),
                None => continue,
            };
            copies.try_push((to, value))?;
        }
        if copies.is_empty() {
            return Ok(());
        }
        call.charge((copies.len() as u32).saturating_mul(20));
        copies.sort_unstable_by_key(|(to, _)| to.index());
        // Most copies can append. When reusing low slots, merge the two
        // sets in order instead of shifting a suffix for each input.
        let mut old = BudgetMap::new(self.fields.budget())?;
        if self
            .fields
            .keys()
            .next_back()
            .zip(copies.first())
            .is_some_and(|(last, (to, _))| *last >= to.index())
        {
            old = td_alloc::BudgetMap::with_capacity(
                self.fields.budget(),
                self.fields.len().saturating_add(copies.len()),
            )?;
            core::mem::swap(&mut old, &mut self.fields);
        }
        let mut old = old.into_iter().peekable();
        for (to, value) in copies {
            super::check(host)?;
            while let Some((index, field)) = old.next_if(|p| p.0 <= to.index()) {
                super::check(host)?;
                call.charge(20);
                self.fields.try_insert(index, field)?;
            }
            if let Value::Text(s, _) = &value {
                self.bytes = self.bytes.saturating_add(s.len());
            }
            call.charge(20);
            if let Some((_, Value::Text(s, _))) = self.fields.try_insert(to.index(), (to, value))? {
                self.bytes = self.bytes.saturating_sub(s.len());
            }
        }
        for (index, field) in old {
            super::check(host)?;
            call.charge(20);
            self.fields.try_insert(index, field)?;
        }
        Ok(())
    }
    pub(super) fn uninitialized(&self, id: NodeId) -> bool {
        matches!(self.fields.get(&id.index()), Some((slot, Value::Text(s, TextState::Created))) if *slot == id && s.is_empty())
    }

    pub(super) fn remove_uninitialized(&mut self, id: NodeId) {
        if self.uninitialized(id) {
            self.fields.remove(&id.index());
        }
    }

    pub fn edited_text(&self, id: NodeId) -> bool {
        matches!(self.fields.get(&id.index()), Some((slot, Value::Text(_, TextState::Edited))) if *slot == id)
    }
    pub fn write(
        &mut self,
        id: NodeId,
        change: Control<'_>,
        user_edit: bool,
    ) -> Result<bool, Termination> {
        let Some((slot, value)) = self.fields.get_mut(&id.index()) else {
            return Ok(false);
        };
        if *slot != id {
            return Ok(false);
        }
        match (value, change) {
            (Value::Text(s, state), Control::Text(text)) if text.len() <= MAX_ATTRIBUTE_BYTES => {
                // A failed allocation stops the page. Drop the old buffer first.
                self.bytes = self.bytes.saturating_sub(s.len());
                *s = BudgetString::new(s.budget())?;
                *s = single_line(s.budget(), text)?;
                *state = if user_edit {
                    TextState::Edited
                } else {
                    TextState::Default
                };
                self.bytes = self.bytes.saturating_add(s.len());
            }
            (Value::Checkbox(b), Control::Checkbox(checked)) => *b = checked,
            _ => return Ok(false),
        }
        self.dirty = true;
        self.writes = self.writes.saturating_add(1);
        Ok(true)
    }
    pub(super) fn retain_live(
        &mut self,
        doc: &Document,
        host: &mut dyn Host,
    ) -> Result<(), Termination> {
        let new = BudgetMap::new(self.fields.budget())?;
        for (index, (id, value)) in core::mem::replace(&mut self.fields, new) {
            super::check(host)?;
            if doc.node(id).is_some() {
                self.fields.try_insert(index, (id, value))?;
            } else if let Value::Text(s, _) = value {
                self.bytes = self.bytes.saturating_sub(s.len());
            }
        }
        Ok(())
    }
    pub fn accepts_key(&self, doc: &Document, id: NodeId) -> bool {
        if id == doc.root() {
            return true;
        }
        let Some(e) = doc.node(id).and_then(|n| n.element()) else {
            return false;
        };
        if input(e) {
            return self.read(id).is_some();
        }
        e.namespace == Namespace::Html
            && !matches!(e.name.as_str(), "textarea" | "select" | "option")
    }
}

impl StateProvider for Controls {
    fn input_value_visible(&self, node: NodeId) -> bool {
        self.read(node).is_some()
    }
    fn state(&self, id: NodeId, state: State) -> bool {
        match state {
            State::Checked => self.read(id) == Some(Control::Checkbox(true)),
            State::PlaceholderShown => matches!(self.read(id), Some(Control::Text(""))),
            _ => false,
        }
    }
}

impl super::Dom {
    pub(crate) fn field(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        id: NodeId,
        op: Field,
    ) -> Result<Reply<'_>, BindingError> {
        let e = self
            .tree
            .node(id)
            .and_then(|n| n.element())
            .filter(|e| input(e));
        if matches!(op, Field::IsInput) {
            return Ok(Reply::Bool(e.is_some()));
        }
        let e = e.ok_or(BindingError::Type("Expected an input"))?;
        match op {
            Field::Value => {
                return Ok(Reply::Text(match self.controls.read(id) {
                    Some(Control::Text(s)) => s,
                    Some(Control::Checkbox(_)) => {
                        let e = self
                            .tree
                            .node(id)
                            .and_then(|n| n.element())
                            .ok_or(BindingError::Type("Expected an input"))?;
                        call.charge(e.attributes.len() as u32);
                        e.attribute("value").unwrap_or("on")
                    }
                    None => "",
                }))
            }
            Field::Checked => {
                return Ok(Reply::Bool(
                    self.controls.read(id) == Some(Control::Checkbox(true)),
                ))
            }
            Field::SetChecked => {
                self.controls
                    .write(id, Control::Checkbox(call.number(2)? != 0.0), false)?;
            }
            Field::SetValue => {
                call.charge(e.attributes.len() as u32);
                let attribute = match self.controls.read(id) {
                    Some(Control::Checkbox(_)) => true,
                    Some(Control::Text(_)) => false,
                    None if e
                        .attribute("type")
                        .is_some_and(|ty| ty.eq_ignore_ascii_case("hidden")) =>
                    {
                        true
                    }
                    None => return Ok(Reply::Undefined),
                };
                let result = self.set_control_value(host, call, id, attribute);
                self.trim();
                result?;
            }
            Field::IsInput => return Err(Termination::Fault(td_js::Fault::Corrupt).into()),
        }
        Ok(Reply::Undefined)
    }

    fn set_control_value(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        id: NodeId,
        attribute: bool,
    ) -> Result<(), BindingError> {
        let input = call.text(2)?;
        if !super::bounded_string(host, &mut self.scratch, input, MAX_ATTRIBUTE_BYTES)? {
            return Err(BindingError::Range("Input value limit"));
        }
        call.charge(3 * self.scratch.len() as u32);
        if attribute {
            let mut fuel = super::Fuel::new(super::MAX_WORK);
            let result = self
                .tree
                .set_attribute(id, "value", self.scratch.as_str(), &mut fuel);
            call.charge((super::MAX_WORK - fuel.left()) as u32);
            result.map_err(super::edit)?;
        } else {
            self.controls
                .write(id, Control::Text(self.scratch.as_str()), false)?;
        }
        Ok(())
    }
}
pub(crate) enum Field {
    IsInput,
    Value,
    SetValue,
    Checked,
    SetChecked,
}
