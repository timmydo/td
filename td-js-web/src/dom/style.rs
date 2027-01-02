//! A script sees the specified declarations of this one element's
//! attribute. Keep no cache across mutations or script conversions.
use super::*;
use td_css::{syntax::InlineStyle, Error, MAX_INPUT_BYTES, MAX_TOKEN_BYTES};

const LIMIT: BindingError = BindingError::Range("Style exceeds limit");
const BAD: Termination = Termination::Fault(Fault::Corrupt);
fn css_error(e: Error) -> BindingError {
    match e {
        Error::Memory(e) => Termination::from(e).into(),
        Error::Limit(_) => LIMIT,
        _ => BAD.into(),
    }
}

enum Action {
    Text,
    Replace,
    Length,
    Item,
    Get,
    Priority,
    Set,
    Remove,
}

impl Dom {
    // CSSOM §6.6.1. Map supported dashed and camel-cased properties
    // through td-css. Custom properties use the explicit methods.
    pub(super) fn style_key(&mut self, call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
        let key = call.text(1)?;
        if key.len() > 64 {
            return Ok(Reply::Null);
        }
        if key.same(StrView::Latin1(b"cssFloat")) {
            return Ok(Reply::Text("float"));
        }
        self.scratch.clear();
        let mut dash = false;
        let mut upper = false;
        for u in key.units() {
            let Some(c) = char::from_u32(u32::from(u)) else {
                return Ok(Reply::Null);
            };
            match c {
                'a'..='z' => {}
                'A'..='Z' => {
                    upper = true;
                    self.scratch.try_push('-').map_err(Termination::from)?;
                }
                '-' => dash = true,
                _ => return Ok(Reply::Null),
            }
            self.scratch
                .try_push(c.to_ascii_lowercase())
                .map_err(Termination::from)?;
        }
        let name = self.scratch.as_str();
        call.charge(td_css::Property::ALL.len() as u32);
        Ok(
            if !(dash && upper) && !name.starts_with('-') && InlineStyle::supports(name) {
                Reply::Text(name)
            } else {
                Reply::Null
            },
        )
    }

    pub(super) fn style(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        id: NodeId,
    ) -> Result<Reply<'_>, BindingError> {
        let result = self.style_reply(host, call, id);
        if !matches!(result, Ok(None)) {
            self.trim();
        }
        match result? {
            Some(reply) => Ok(reply),
            None => {
                call.charge(self.scratch.len() as u32);
                Ok(Reply::Text(self.scratch.as_str()))
            }
        }
    }

    // None selects a reply in scratch. Release large buffers promptly
    // on thrown errors, ignored property assignments and other replies.
    fn style_reply(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        id: NodeId,
    ) -> Result<Option<Reply<'static>>, BindingError> {
        use Action::*;
        let op = call.text(2)?;
        let is = |s: &[u8]| op.same(StrView::Latin1(s));
        let action = if is(b"text") {
            Text
        } else if is(b"replace") {
            Replace
        } else if is(b"length") {
            Length
        } else if is(b"item") {
            Item
        } else if is(b"get") {
            Get
        } else if is(b"priority") {
            Priority
        } else if is(b"set") {
            Set
        } else if is(b"remove") {
            Remove
        } else {
            return Err(BAD.into());
        };
        if matches!(action, Get | Priority | Set | Remove) {
            let fits = bounded_string(
                host,
                &mut self.attribute_name,
                call.text(3)?,
                MAX_TOKEN_BYTES,
            )?;
            // Binding::text already charges the UTF-16 source. Only
            // a successful conversion provides a fresh UTF-8 name.
            if fits {
                call.charge((self.attribute_name.len() as u32).saturating_mul(3));
                call.charge(td_css::Property::ALL.len() as u32);
                if !self.attribute_name.starts_with("--") {
                    self.attribute_name.make_ascii_lowercase();
                }
            }
            if !fits || !InlineStyle::supports(self.attribute_name.as_str()) {
                return Ok(Some(if matches!(action, Set) {
                    Reply::Undefined
                } else {
                    Reply::Text("")
                }));
            }
        }
        let name = self.attribute_name.as_str();
        let source = if matches!(action, Replace) {
            if !bounded_string(host, &mut self.scratch, call.text(3)?, MAX_INPUT_BYTES)? {
                return Err(LIMIT);
            }
            self.scratch.as_str()
        } else {
            let element = self.tree.node(id).and_then(|n| n.element()).ok_or(BAD)?;
            call.charge(element.attributes.len() as u32);
            element.attribute("style").unwrap_or("")
        };
        check(host)?;
        call.charge((source.len() as u32).saturating_mul(2));
        let mut style = InlineStyle::parse(source, self.tree.budget()).map_err(css_error)?;
        call.charge((style.len() as u32).saturating_mul(32));
        check(host)?;
        match action {
            Text => {
                style.write(&mut self.scratch).map_err(css_error)?;
            }
            Length => return Ok(Some(Reply::Number(style.len() as f64))),
            Item => {
                let Some(d) = style.item(call.number(3)? as usize) else {
                    return Ok(Some(Reply::Undefined));
                };
                self.scratch.clear();
                self.scratch
                    .try_push_str(d.name())
                    .map_err(Termination::from)?;
            }
            Get | Priority => {
                let Some(d) = style.get(name) else {
                    return Ok(Some(Reply::Text("")));
                };
                if matches!(action, Priority) {
                    return Ok(Some(Reply::Text(if d.important() {
                        "important"
                    } else {
                        ""
                    })));
                }
                d.write_value(&mut self.scratch).map_err(css_error)?;
            }
            Set | Remove | Replace => {
                if matches!(action, Set) {
                    if !bounded_string(host, &mut self.scratch, call.text(4)?, MAX_INPUT_BYTES)? {
                        return Err(LIMIT);
                    }
                    call.charge(self.scratch.len() as u32);
                    if !style
                        .set(name, self.scratch.as_str(), call.number(5)? != 0.0)
                        .map_err(css_error)?
                    {
                        return Ok(Some(Reply::Undefined));
                    }
                }
                if matches!(action, Remove) {
                    let Some(old) = style.remove(name) else {
                        return Ok(Some(Reply::Text("")));
                    };
                    old.write_value(&mut self.scratch).map_err(css_error)?;
                }
                // Removing a property returns its old value in scratch.
                // Other writes can recycle the buffer holding the input.
                let mut replacement;
                let css = if matches!(action, Remove) {
                    replacement =
                        BudgetString::new(self.tree.budget()).map_err(Termination::from)?;
                    &mut replacement
                } else {
                    &mut self.scratch
                };
                style.write(css).map_err(css_error)?;
                drop(style);
                call.charge(css.len() as u32);
                check(host)?;
                let mut fuel = Fuel::new(MAX_WORK);
                let result = self
                    .tree
                    .set_attribute(id, "style", css.as_str(), &mut fuel);
                call.charge((MAX_WORK - fuel.left()) as u32);
                result.map_err(edit)?;
                if !matches!(action, Remove) {
                    return Ok(Some(Reply::Undefined));
                }
            }
        }
        Ok(None)
    }
}

impl Dom {
    pub(super) fn computed(
        &mut self,
        host: &mut dyn crate::PageHost,
        call: &mut Binding<'_>,
        id: NodeId,
    ) -> Result<Reply<'_>, BindingError> {
        let result = self.computed_reply(host, call, id);
        if !matches!(result, Ok(None)) {
            self.trim();
        }
        Ok(result?.unwrap_or(Reply::Text(&self.scratch)))
    }

    fn computed_reply(
        &mut self,
        host: &mut dyn crate::PageHost,
        call: &mut Binding<'_>,
        id: NodeId,
    ) -> Result<Option<Reply<'static>>, BindingError> {
        use td_css::Property;
        if !host.has_computed_style() {
            return Err(BindingError::Type("Computed style unavailable"));
        }
        let action = call.text(2)?;
        let is = |s: &[u8]| action.same(StrView::Latin1(s));
        if is(b"priority") || is(b"text") {
            return Ok(Some(Reply::Text("")));
        }
        let (get, length, item) = (is(b"get"), is(b"length"), is(b"item"));
        let indexed = if item {
            let Some(p) = Property::ALL.get(call.number(3)? as usize) else {
                return Ok(Some(Reply::Undefined));
            };
            Some(p)
        } else if get || length {
            None
        } else {
            return Err(BAD.into());
        };
        let mut property = None;
        let mut overflow = false;
        if get {
            let name = call.text(3)?;
            let units = name.len().min(MAX_TOKEN_BYTES);
            self.attribute_name.clear();
            let fits = bounded_string(host, &mut self.attribute_name, name, MAX_TOKEN_BYTES)?;
            call.charge(units as u32);
            if !fits || self.attribute_name.as_str() == "--" {
                return Ok(Some(Reply::Text("")));
            }
            if !self.attribute_name.starts_with("--") {
                call.charge(Property::ALL.len() as u32);
                overflow = self.attribute_name.eq_ignore_ascii_case("overflow");
                property = Property::longhand(&self.attribute_name);
                if !overflow && property.is_none() {
                    return Ok(Some(Reply::Text("")));
                }
            }
        }
        check(host)?;
        let Some(value) = host.computed_style(crate::LayoutSource(self), id, call)? else {
            check(host)?;
            // An inline label has no HTML style box. Read its own size
            // with the same metrics as getBBox, even before it has ink.
            let label = self
                .tree
                .node(id)
                .and_then(|n| n.element())
                .filter(|e| e.namespace == Namespace::Svg && e.name.as_str() == "text");
            let attached = label.is_some() && self.attached_element(host, call, id)?;
            if length {
                return Ok(Some(Reply::Number(if attached { 1.0 } else { 0.0 })));
            }
            if item {
                return Ok(Some(if attached && call.number(3)? == 0.0 {
                    Reply::Text(Property::FontSize.name())
                } else {
                    Reply::Undefined
                }));
            }
            let Some(label) = label.filter(|_| attached && property == Some(Property::FontSize))
            else {
                return Ok(Some(Reply::Text("")));
            };
            let properties = self.label_properties(host, id, call)?;
            let (result, spent) =
                td_svg::label_font_size(label, self.tree.budget(), properties.as_ref());
            call.charge(spent as u32);
            check(host)?;
            let size = match result {
                Ok(size) => size,
                Err(td_svg::Error::Memory) => return Err(Termination::OutOfMemory.into()),
                Err(_) => return Err(LIMIT),
            };
            td_css::syntax::write_pixels(size, &mut self.scratch).map_err(css_error)?;
            call.charge(self.scratch.len() as u32);
            return Ok(None);
        };
        if length || indexed.is_some() {
            let result = if let Some(p) = indexed {
                Reply::Text(p.name())
            } else {
                Reply::Number(Property::ALL.len() as f64)
            };
            check(host)?;
            return Ok(Some(result));
        }
        let result = if overflow {
            value.style.write_overflow(&mut self.scratch)
        } else if let Some(p) = property {
            value
                .style
                .write_property(p, value.length(p), &mut self.scratch)
        } else {
            value
                .style
                .write_custom_property(&self.attribute_name, &mut self.scratch)
        };
        call.charge(self.scratch.len() as u32);
        check(host)?;
        result.map_err(css_error)?;
        Ok(None)
    }
}
