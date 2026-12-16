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

enum Value {
    Text(BudgetString),
    Checkbox(bool),
}
pub(crate) struct Controls {
    fields: BudgetMap<usize, (NodeId, Value)>,
    pub dirty: bool,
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
            bytes: 0,
        })
    }
    pub fn len(&self) -> usize {
        self.fields.len()
    }
    pub fn register(&mut self, id: NodeId, e: &Element) -> Result<(), Termination> {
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
            Value::Text(single_line(
                self.fields.budget(),
                e.attribute("value").unwrap_or(""),
            )?)
        } else {
            return Ok(());
        };
        if let Value::Text(s) = &value {
            self.bytes = self.bytes.saturating_add(s.len());
        }
        if let Some((_, Value::Text(old))) = self.fields.try_insert(id.index(), (id, value))? {
            self.bytes = self.bytes.saturating_sub(old.len());
        }
        Ok(())
    }
    pub fn read(&self, id: NodeId) -> Option<Control<'_>> {
        let (slot, value) = self.fields.get(&id.index())?;
        (*slot == id).then_some(match value {
            Value::Text(s) => Control::Text(s.as_str()),
            Value::Checkbox(b) => Control::Checkbox(*b),
        })
    }
    pub fn write(&mut self, id: NodeId, change: Control<'_>) -> Result<bool, Termination> {
        let Some((slot, value)) = self.fields.get_mut(&id.index()) else {
            return Ok(false);
        };
        if *slot != id {
            return Ok(false);
        }
        match (value, change) {
            (Value::Text(s), Control::Text(text)) if text.len() <= MAX_ATTRIBUTE_BYTES => {
                // A failed allocation stops the page. Drop the old buffer first.
                self.bytes = self.bytes.saturating_sub(s.len());
                *s = BudgetString::new(s.budget())?;
                *s = single_line(s.budget(), text)?;
                self.bytes = self.bytes.saturating_add(s.len());
            }
            (Value::Checkbox(b), Control::Checkbox(checked)) => *b = checked,
            _ => return Ok(false),
        }
        self.dirty = true;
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
            } else if let Value::Text(s) = value {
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
    fn state(&self, id: NodeId, state: State) -> bool {
        state == State::Checked && self.read(id) == Some(Control::Checkbox(true))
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
        e.ok_or(BindingError::Type("Expected an input"))?;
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
                    .write(id, Control::Checkbox(call.number(2)? != 0.0))?;
            }
            Field::SetValue => {
                if let Some(control) = self.controls.read(id) {
                    let checkbox = matches!(control, Control::Checkbox(_));
                    let result = self.set_control_value(host, call, id, checkbox);
                    self.trim();
                    result?;
                }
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
        checkbox: bool,
    ) -> Result<(), BindingError> {
        let input = call.text(2)?;
        if input.len() > MAX_ATTRIBUTE_BYTES {
            return Err(BindingError::Range("Input value limit"));
        }
        // Validate the UTF-8 limit before requesting any conversion space.
        let mut bytes = 0;
        for (i, ch) in char::decode_utf16(input.units()).enumerate() {
            if i % 1024 == 0 {
                super::check(host)?;
            }
            bytes += ch.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8();
            if bytes > MAX_ATTRIBUTE_BYTES {
                return Err(BindingError::Range("Input value limit"));
            }
        }
        if bytes > self.scratch.capacity() {
            self.scratch = td_alloc::BudgetString::with_capacity(self.scratch.budget(), bytes)
                .map_err(Termination::from)?;
        }
        super::string(host, &mut self.scratch, input)?;
        call.charge(3 * bytes as u32);
        if checkbox {
            let mut fuel = super::Fuel::new(super::MAX_WORK);
            let result = self
                .tree
                .set_attribute(id, "value", self.scratch.as_str(), &mut fuel);
            call.charge((super::MAX_WORK - fuel.left()) as u32);
            result.map_err(super::edit)?;
        } else {
            self.controls
                .write(id, Control::Text(self.scratch.as_str()))?;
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
