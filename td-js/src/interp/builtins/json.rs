//! ECMAScript JSON (§25.5). Parse directly into the realm, including
//! duplicate keys, negative zero and isolated UTF-16 surrogates.
use super::super::natives::{Args, Native};
use super::super::props::Key;
use super::super::{fault, Abrupt, Engine, ErrorKind, Host, Piece, I, MAX_FRAMES, X};
use super::text::Text;
use crate::{heap::object::Class, ObjRef, PropertyKey, StrRef, Value, ValueKind};
use td_alloc::BudgetVec;

struct Reader {
    s: StrRef,
    i: usize,
    len: usize,
}

impl Reader {
    fn peek(&self, e: &Engine) -> X<Option<u16>> {
        if self.i == self.len {
            Ok(None)
        } else {
            Ok(Some(e.unit_at(self.s, self.i)?))
        }
    }
    fn take(&mut self, e: &mut Engine, h: &mut dyn Host) -> X<u16> {
        e.charge(h, 1)?;
        let u = self.peek(e)?.ok_or_else(|| e.json_error())?;
        self.i += 1;
        Ok(u)
    }
    fn eat(&mut self, e: &mut Engine, h: &mut dyn Host, u: u8) -> X<bool> {
        if self.peek(e)? == Some(u.into()) {
            self.take(e, h)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
    fn want(&mut self, e: &mut Engine, h: &mut dyn Host, u: u8) -> X<()> {
        if self.eat(e, h, u)? {
            Ok(())
        } else {
            Err(e.json_error())
        }
    }
    fn space(&mut self, e: &mut Engine, h: &mut dyn Host) -> X<()> {
        while matches!(self.peek(e)?, Some(9 | 10 | 13 | 32)) {
            self.take(e, h)?;
        }
        Ok(())
    }
    fn string(&mut self, e: &mut Engine, h: &mut dyn Host) -> X<Value> {
        self.want(e, h, b'"')?;
        let mut text = e.text_buffer()?;
        loop {
            let c = match self.take(e, h)? {
                0..=31 => return Err(e.json_error()),
                34 => break,
                92 => match self.take(e, h)? {
                    u @ (34 | 47 | 92) => u,
                    98 => 8,
                    102 => 12,
                    110 => 10,
                    114 => 13,
                    116 => 9,
                    117 => {
                        let mut v = 0u16;
                        for _ in 0..4 {
                            let d = self.take(e, h)?;
                            let hex = char::from_u32(d.into())
                                .and_then(|c| c.to_digit(16))
                                .ok_or_else(|| e.json_error())?;
                            v = (v << 4) | hex as u16;
                        }
                        v
                    }
                    _ => return Err(e.json_error()),
                },
                u => u,
            };
            e.push_unit(&mut text, c)?;
        }
        e.text_value(&text)
    }
    fn digits(&mut self, e: &mut Engine, h: &mut dyn Host) -> X<()> {
        let start = self.i;
        while matches!(self.peek(e)?, Some(48..=57)) {
            self.take(e, h)?;
        }
        if start == self.i {
            return Err(e.json_error());
        }
        Ok(())
    }
    fn scalar(&mut self, e: &mut Engine, h: &mut dyn Host) -> X<Value> {
        let token = self.peek(e)?;
        if token == Some(34) {
            return self.string(e, h);
        }
        for (word, v) in [
            ("true", Value::TRUE),
            ("false", Value::FALSE),
            ("null", Value::NULL),
        ] {
            if token == word.encode_utf16().next() {
                for b in word.bytes() {
                    self.want(e, h, b)?;
                }
                return Ok(v);
            }
        }
        let neg = self.eat(e, h, b'-')?;
        let start = self.i;
        if !self.eat(e, h, b'0')? {
            self.digits(e, h)?;
        }
        if self.eat(e, h, b'.')? {
            self.digits(e, h)?;
        }
        if self.eat(e, h, b'E')? || self.eat(e, h, b'e')? {
            if !self.eat(e, h, b'-')? {
                self.eat(e, h, b'+')?;
            }
            self.digits(e, h)?;
        }
        let units = e.heap.string(self.s)?;
        let bytes = (start..self.i).map(|i| match units {
            crate::StrView::Latin1(b) => b.get(i).copied().unwrap_or(0),
            crate::StrView::Utf16(u) => u.get(i).copied().unwrap_or(0) as u8,
        });
        let n = crate::number::decimal_bytes(bytes).ok_or_else(fault)?;
        Ok(Value::number(if neg { -n } else { n }))
    }

    fn parse(&mut self, e: &mut Engine, h: &mut dyn Host) -> X<Value> {
        let mut stack: BudgetVec<(ObjRef, bool, bool)> =
            BudgetVec::new(&e.heap.budget).map_err(super::super::oom)?;
        let mut root = None;
        loop {
            self.space(e, h)?;
            let mut key = None;
            if let Some(&(obj, array, first)) = stack.last() {
                if self.eat(e, h, if array { b']' } else { b'}' })? {
                    stack.pop();
                    continue;
                }
                if !first {
                    self.want(e, h, b',')?;
                    self.space(e, h)?;
                }
                stack.last_mut().ok_or_else(fault)?.2 = false;
                if !array {
                    let name = self.string(e, h)?;
                    e.tpush(name)?;
                    let k = e.key_of(h, name, true)?;
                    e.tpush(Engine::key_value(k))?;
                    key = Some((obj, k));
                    self.space(e, h)?;
                    self.want(e, h, b':')?;
                    self.space(e, h)?;
                }
            } else if let Some(v) = root {
                if self.i != self.len {
                    return Err(e.json_error());
                }
                return Ok(v);
            }
            let container = match self.peek(e)? {
                Some(91) => Some(true),
                Some(123) => Some(false),
                _ => None,
            };
            let v = if let Some(array) = container {
                self.take(e, h)?;
                if array {
                    e.new_array()?.into()
                } else {
                    e.heap
                        .alloc_object(Some(e.intr_obj(I::ObjectProto)?))?
                        .into()
                }
            } else {
                self.scalar(e, h)?
            };
            let at = e.tpush(v)?;
            if let Some((o, k)) = key {
                if !e.define_data(h, Value::from(o), k, v)? {
                    return Err(fault());
                }
                e.trunc(at.checked_sub(2).ok_or_else(fault)?);
            } else if let Some(&(o, _, _)) = stack.last() {
                e.array_append(o, v)?;
                e.trunc(at);
            } else {
                root = Some(v);
            }
            if let Some(array) = container {
                if stack.len() >= MAX_FRAMES {
                    return Err(e.json_depth());
                }
                let o = v.object().ok_or_else(fault)?;
                e.heap.retry(|_| Ok(stack.try_push((o, array, true))?))?;
            }
        }
    }
}

struct Options {
    revive: bool,
    callback: Value,
    properties: Option<ObjRef>,
    gap: Text,
}
struct Frame {
    holder: Value,
    key: Key,
    name: Value,
    v: Value,
    mark: u32,
    keys: Option<ObjRef>,
    len: u64,
    next: u64,
    emitted: bool,
}

impl Engine {
    fn json_error(&mut self) -> Abrupt {
        self.throw(ErrorKind::Syntax, &[Piece::S("Invalid JSON")])
    }
    fn json_depth(&mut self) -> Abrupt {
        self.throw(ErrorKind::Range, &[Piece::S("JSON nesting limit")])
    }
    pub(crate) fn json_builtin(&mut self, h: &mut dyn Host, n: Native, a: &Args) -> X<Value> {
        self.rooted(|e| {
            let mut v = e.arg(a, 0)?;
            let cb = e.arg(a, 1)?;
            let mut options = Options {
                revive: n == Native::JsonParse,
                callback: Value::UNDEFINED,
                properties: None,
                gap: e.text_buffer()?,
            };
            if e.callable(cb)? {
                options.callback = cb;
            }
            if options.revive {
                let s = e.flat_string(h, v)?;
                v = Reader {
                    s,
                    i: 0,
                    len: e.heap.string_len(s)?,
                }
                .parse(e, h)?;
                if options.callback.is_undefined() {
                    return Ok(v);
                }
            } else {
                e.json_options(h, &mut options, cb, e.arg(a, 2)?)?;
            }
            let root = e.heap.alloc_object(Some(e.intr_obj(I::ObjectProto)?))?;
            e.tpush(root.into())?;
            let empty = e.intr_key(I::Empty)?;
            if !e.define_data(h, root.into(), empty, v)? {
                return Err(fault());
            }
            e.walk_json(h, root.into(), &options)
        })
    }
    fn unbox_json(&mut self, h: &mut dyn Host, v: Value, boolean: bool) -> X<Value> {
        if let Some(o) = v.object() {
            if let Class::Primitive(p) = self.heap.class(o)? {
                match p.kind() {
                    ValueKind::String => return Ok(self.string_of(h, v)?.into()),
                    ValueKind::Number => return Ok(Value::number(self.number_of(h, v)?)),
                    ValueKind::BigInt | ValueKind::Boolean if boolean => return Ok(*p),
                    _ => {}
                }
            }
        }
        Ok(v)
    }
    fn json_options(
        &mut self,
        h: &mut dyn Host,
        opts: &mut Options,
        cb: Value,
        space: Value,
    ) -> X<()> {
        if self.is_array(h, cb)? {
            let list = self.new_array()?;
            self.tpush(list.into())?;
            opts.properties = Some(list);
            let seen = self.heap.alloc_object(None)?;
            let mark = self.tpush(seen.into())?;
            for i in 0..self.length_of(h, cb)? as u64 {
                self.charge(h, 1)?;
                self.rooted(|e| {
                    let key = e.position(i)?;
                    let v = e.get(h, cb, key)?;
                    e.tpush(v)?;
                    let p = match v.object() {
                        Some(o) => match e.heap.class(o)? {
                            Class::Primitive(p) => *p,
                            _ => Value::UNDEFINED,
                        },
                        None => v,
                    };
                    let allowed = p.string().is_some() || p.as_number().is_some();
                    if allowed {
                        let s = e.flat_string(h, v)?;
                        let atom = e.heap.intern(s)?;
                        e.tpush(atom.into())?;
                        let k = PropertyKey::String(atom);
                        if e.heap.get_own(seen, k)?.is_none() {
                            e.heap
                                .define_own(seen, k, Value::TRUE, crate::Attrs::DEFAULT)?;
                            e.array_append(list, atom.into())?;
                        }
                    }
                    Ok(())
                })?;
            }
            self.trunc(mark);
        }
        let space = self.unbox_json(h, space, false)?;
        if let Some(x) = space.as_number() {
            for _ in 0..(x as usize).min(10) {
                self.push_unit(&mut opts.gap, 32)?;
            }
        } else if let Some(s) = space.string() {
            self.tpush(space)?;
            self.heap.flatten(s)?;
            self.append_range(h, &mut opts.gap, s, 0, self.heap.string_len(s)?.min(10))?;
        }
        Ok(())
    }
    fn json_value(
        &mut self,
        h: &mut dyn Host,
        holder: Value,
        key: Key,
        name: Value,
        opt: &Options,
    ) -> X<Value> {
        let mut v = self.get(h, holder, key)?;
        self.tpush(v)?;
        if opt.revive {
            return Ok(v);
        }
        if v.object().is_some() || v.bigint().is_some() {
            let k = self.intr_key(I::ToJSON)?;
            let method = self.get(h, v, k)?;
            if self.callable(method)? {
                v = self.call(h, method, v, &[name])?;
                self.tpush(v)?;
            }
        }
        if !opt.callback.is_undefined() {
            v = self.call(h, opt.callback, holder, &[name, v])?;
            self.tpush(v)?;
        }
        v = self.unbox_json(h, v, true)?;
        if v.bigint().is_some() {
            return Err(self.type_error("Cannot serialize a BigInt"));
        }
        self.tpush(v)?;
        Ok(v)
    }
    fn json_indent(&mut self, h: &mut dyn Host, out: &mut Text, gap: &Text, depth: usize) -> X<()> {
        if !gap.is_empty() {
            self.push_unit(out, 10)?;
            for _ in 0..depth {
                self.charge(h, gap.len() as u32)?;
                for &u in gap.iter() {
                    self.push_unit(out, u)?;
                }
            }
        }
        Ok(())
    }
    fn json_ascii(&mut self, t: &mut Text, s: &str) -> X<()> {
        for b in s.bytes() {
            self.push_unit(t, b.into())?;
        }
        Ok(())
    }
    fn quote(&mut self, h: &mut dyn Host, t: &mut Text, s: StrRef) -> X<()> {
        self.heap.flatten(s)?;
        self.push_unit(t, 34)?;
        let len = self.heap.string_len(s)?;
        let mut i = 0;
        while i < len {
            self.charge(h, 1)?;
            let u = self.unit_at(s, i)?;
            i += 1;
            match u {
                8 | 9 | 10 | 12 | 13 | 34 | 92 => {
                    self.push_unit(t, 92)?;
                    self.push_unit(
                        t,
                        match u {
                            8 => 98,
                            9 => 116,
                            10 => 110,
                            12 => 102,
                            13 => 114,
                            _ => u,
                        },
                    )?;
                }
                0xd800..=0xdbff if i < len && (0xdc00..=0xdfff).contains(&self.unit_at(s, i)?) => {
                    self.push_unit(t, u)?;
                    self.push_unit(t, self.unit_at(s, i)?)?;
                    i += 1;
                }
                0..=31 | 0xd800..=0xdfff => {
                    self.push_unit(t, 92)?;
                    self.push_unit(t, 117)?;
                    for j in (0..4).rev() {
                        let nibble = (u >> (4 * j)) & 15;
                        self.push_unit(
                            t,
                            if nibble < 10 {
                                48 + nibble
                            } else {
                                87 + nibble
                            },
                        )?;
                    }
                }
                _ => self.push_unit(t, u)?,
            }
        }
        self.push_unit(t, 34)
    }
    fn json_scalar(&mut self, h: &mut dyn Host, out: &mut Text, v: Value) -> X<()> {
        if let Some(s) = v.string() {
            return self.quote(h, out, s);
        }
        if let Some(x) = v.as_number().filter(|x| x.is_finite()) {
            let s = self.number_string(x)?;
            self.tpush(s.into())?;
            return self.append_string(h, out, s);
        }
        self.json_ascii(
            out,
            if v == Value::TRUE {
                "true"
            } else if v == Value::FALSE {
                "false"
            } else {
                "null"
            },
        )
    }

    /// Both algorithms snapshot the keys on entry. A replacer runs
    /// before descent, a reviver on return. A frame's register mark
    /// keeps the holder, key, value and key list live across callbacks.
    fn walk_json(&mut self, h: &mut dyn Host, root: Value, opt: &Options) -> X<Value> {
        let mut out = self.text_buffer()?;
        let mut stack: BudgetVec<Frame> =
            BudgetVec::new(&self.heap.budget).map_err(super::super::oom)?;
        let mut next = Some((root, self.intr(I::Empty)?));
        loop {
            self.charge(h, 1)?;
            let depth = stack.len();
            if let Some((holder, name)) = next.take() {
                let mark = self.tpush(name)?;
                let key = self.key_of(h, name, true)?;
                self.tpush(Self::key_value(key))?;
                let mut v = self.json_value(h, holder, key, name, opt)?;
                if !opt.revive {
                    if v.is_undefined() || v.symbol().is_some() || self.callable(v)? {
                        match stack.last() {
                            None => return Ok(Value::UNDEFINED),
                            Some(parent) if parent.keys.is_some() => {
                                self.trunc(mark);
                                continue;
                            }
                            _ => v = Value::NULL,
                        }
                    }
                    if v.object().is_some() {
                        for ancestor in stack.iter() {
                            self.charge(h, 1)?;
                            if ancestor.v == v {
                                return Err(
                                    self.type_error("Converting circular structure to JSON")
                                );
                            }
                        }
                        if depth >= MAX_FRAMES {
                            return Err(self.json_depth());
                        }
                    }
                    if let Some(parent) = stack.last_mut() {
                        if parent.emitted {
                            self.push_unit(&mut out, 44)?;
                        }
                        self.json_indent(h, &mut out, &opt.gap, depth)?;
                        parent.emitted = true;
                        if parent.keys.is_some() {
                            self.quote(h, &mut out, name.string().ok_or_else(fault)?)?;
                            self.push_unit(&mut out, 58)?;
                            if !opt.gap.is_empty() {
                                self.push_unit(&mut out, 32)?;
                            }
                        }
                    }
                }
                if v.object().is_some() {
                    if opt.revive && depth >= MAX_FRAMES {
                        return Err(self.json_depth());
                    }
                    let (keys, len) = if self.is_array(h, v)? {
                        (None, self.length_of(h, v)? as u64)
                    } else {
                        let keys = if let Some(k) = opt.properties {
                            k
                        } else {
                            let values = self.enumerable_own(h, v, super::object::Kind::Keys)?;
                            self.tpush(values)?;
                            values.object().ok_or_else(fault)?
                        };
                        (Some(keys), u64::from(self.elements_len(keys)?))
                    };
                    if !opt.revive {
                        self.push_unit(&mut out, if keys.is_some() { 123 } else { 91 })?;
                    }
                    self.heap.retry(|_| {
                        Ok(stack.try_push(Frame {
                            holder,
                            key,
                            name,
                            v,
                            mark,
                            keys,
                            len,
                            next: 0,
                            emitted: false,
                        })?)
                    })?;
                    continue;
                }
                if opt.revive {
                    if depth == 0 {
                        return self.call(h, opt.callback, holder, &[name, v]);
                    }
                    self.revive(h, opt.callback, holder, key, name, v)?;
                } else {
                    self.json_scalar(h, &mut out, v)?;
                }
                self.trunc(mark);
            }
            let Some(top) = stack.last_mut() else {
                return self.text_value(&out);
            };
            if top.next < top.len {
                let i = top.next;
                top.next += 1;
                let name = if let Some(keys) = top.keys {
                    self.element(keys, i as u32)?
                } else {
                    self.number_string(i as f64)?.into()
                };
                next = Some((top.v, name));
                continue;
            }
            let frame = stack.pop().ok_or_else(fault)?;
            if opt.revive {
                if stack.is_empty() {
                    return self.call(h, opt.callback, frame.holder, &[frame.name, frame.v]);
                }
                self.revive(
                    h,
                    opt.callback,
                    frame.holder,
                    frame.key,
                    frame.name,
                    frame.v,
                )?;
            } else {
                if frame.emitted {
                    self.json_indent(h, &mut out, &opt.gap, stack.len())?;
                }
                self.push_unit(&mut out, if frame.keys.is_some() { 125 } else { 93 })?;
            }
            self.trunc(frame.mark);
        }
    }
    fn revive(
        &mut self,
        h: &mut dyn Host,
        cb: Value,
        holder: Value,
        key: Key,
        name: Value,
        v: Value,
    ) -> X<()> {
        let value = self.call(h, cb, holder, &[name, v])?;
        self.tpush(value)?;
        if value.is_undefined() {
            self.delete(h, holder, key, false)?;
        } else {
            self.define_data(h, holder, key, value)?;
        }
        Ok(())
    }
}
