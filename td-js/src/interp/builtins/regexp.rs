//! ECMAScript §22.2 objects and abstract operations. Programs carry no JS
//! handles. Reentrant coercion may replace an object's program via compile.
use super::super::natives::{Args, Native as N};
use super::super::numconv::{is_str_whitespace, to_uint32};
use super::text::Text;
use super::{fault, Class, Engine, ErrorKind, Host, Key, Piece, CHECK_EVERY, I, X};
use crate::ast::RegExp;
use crate::{Attrs, Flags, Heap, ObjRef, PropertyKey, StrRef, StrView, Termination, Value};
use td_alloc::{BudgetShared, BudgetVec};
use td_ecma_regex::{Error, Program, Scratch, Text as Input, MAX_PATTERN};

const FLAGS: &[(N, &str, u8)] = &[
    (N::RegExpHasIndices, "hasIndices", b'd'),
    (N::RegExpGlobal, "global", b'g'),
    (N::RegExpIgnoreCase, "ignoreCase", b'i'),
    (N::RegExpMultiline, "multiline", b'm'),
    (N::RegExpDotAll, "dotAll", b's'),
    (N::RegExpUnicode, "unicode", b'u'),
    (N::RegExpUnicodeSets, "unicodeSets", b'v'),
    (N::RegExpSticky, "sticky", b'y'),
];
fn input(view: StrView<'_>) -> Input<'_> {
    match view {
        StrView::Latin1(s) => Input::Latin1(s),
        StrView::Utf16(s) => Input::Utf16(s),
    }
}
impl Engine {
    pub(crate) fn new_regexp(&mut self, proto: ObjRef, re: BudgetShared<RegExp>) -> X<Value> {
        let o = self.heap.alloc_class(Some(proto), Class::RegExp(re))?;
        self.heap.define_own(
            o,
            PropertyKey::String(self.intr_atom(I::LastIndex)?),
            Value::int(0),
            Attrs::new(Attrs::WRITABLE),
        )?;
        Ok(o.into())
    }
    fn re_record(&self, v: Value) -> X<Option<BudgetShared<RegExp>>> {
        if let Some(o) = v.object() {
            if let Class::RegExp(re) = self.heap.class(o)? {
                return Ok(Some(re.try_clone().map_err(Termination::from)?));
            }
        }
        Ok(None)
    }
    fn re_get(&mut self, h: &mut dyn Host, v: Value, name: &str) -> X<Value> {
        self.rooted(|e| {
            let key = Key::Prop(PropertyKey::String(e.heap.intern_str(name)?));
            e.tpush(Self::key_value(key))?;
            e.get(h, v, key)
        })
    }
    fn re_text(&mut self, h: &mut dyn Host, v: Value, name: &str) -> X<StrRef> {
        let x = self.re_get(h, v, name)?;
        self.tpush(x)?;
        self.flat_string(h, x)
    }
    fn re_work<R>(
        &mut self,
        h: &mut dyn Host,
        mut task: impl FnMut(&Heap, &mut dyn FnMut() -> bool) -> Result<Result<R, Error>, Termination>,
    ) -> X<R> {
        let mut stop = None;
        let mut steps = 0;
        let mut tick = || {
            steps += 1;
            self.fuel = self.fuel.saturating_sub(1);
            self.countdown = self.countdown.saturating_sub(1);
            if self.countdown == 0 {
                self.countdown = CHECK_EVERY;
                if let Err(e) = Self::check_limits(h) {
                    stop = Some(e);
                    return false;
                }
            }
            steps <= 32 * 1024 * 1024
        };
        let result = self.heap.retry(|heap| match task(heap, &mut tick)? {
            Err(Error::Storage(e)) => Err(e.into()),
            other => Ok(other),
        })?;
        if let Some(stop) = stop {
            return Err(stop);
        }
        match result {
            Ok(v) => Ok(v),
            Err(Error::Syntax) => {
                Err(self.throw(ErrorKind::Syntax, &[Piece::S("Invalid regular expression")]))
            }
            Err(Error::TooLong | Error::Fuel) => Err(self.throw(
                ErrorKind::Range,
                &[Piece::S("Regular expression limit exceeded")],
            )),
            Err(_) => Err(fault()),
        }
    }
    fn re_pattern(
        &mut self,
        h: &mut dyn Host,
        p: Value,
        f: Value,
        old: Option<BudgetShared<RegExp>>,
    ) -> X<BudgetShared<RegExp>> {
        let src = if old.is_some() || p.is_undefined() {
            None
        } else {
            Some(self.flat_string(h, p)?)
        };
        let flags = if f.is_undefined() {
            if let Some(re) = old {
                return Ok(re);
            }
            Flags::default()
        } else {
            let s = self.flat_string(h, f)?;
            let Ok(flags) = Flags::parse(self.heap.string(s)?.units()) else {
                return Err(self.throw(
                    ErrorKind::Syntax,
                    &[Piece::S("Invalid regular expression flags")],
                ));
            };
            flags
        };
        self.re_work(h, |heap, tick| {
            let mut source = BudgetVec::new(&heap.budget)?;
            if let Some(s) = src {
                if heap.string_len(s)? > MAX_PATTERN {
                    return Ok(Err(Error::TooLong));
                }
                source.try_reserve(heap.string_len(s)?)?;
                for u in heap.string(s)?.units() {
                    if !tick() {
                        return Ok(Err(Error::Fuel));
                    }
                    source.try_push(u)?;
                }
            } else if let Some(re) = &old {
                source.try_extend_from_slice(&re.source)?;
            }
            let pattern = match Program::compile(&source, flags, &heap.budget, tick) {
                Ok(pattern) => pattern,
                Err(e) => return Ok(Err(e)),
            };
            Ok(Ok(BudgetShared::new(
                &heap.budget,
                RegExp { source, pattern },
            )?))
        })
    }
    fn re_construct(&mut self, h: &mut dyn Host, a: &Args, compile: bool) -> X<Value> {
        let mut p = self.arg(a, 0)?;
        let mut f = self.arg(a, 1)?;
        if compile {
            let Some(o) = a.this.object() else {
                return Err(self.type_error("RegExp required"));
            };
            if self.re_record(a.this)?.is_none() {
                return Err(self.type_error("RegExp required"));
            }
            let old = self.re_record(p)?;
            if old.is_some() && !f.is_undefined() {
                return Err(self.type_error("Cannot supply flags to compile a RegExp"));
            }
            let re = self.re_pattern(h, p, f, old)?;
            *self.heap.class_mut(o)? = Class::RegExp(re);
            self.re_index_set(h, a.this, 0)?;
            return Ok(a.this);
        }
        let is_re = self.like_regexp(h, p)?;
        if is_re
            && a.new_target.is_undefined()
            && f.is_undefined()
            && self.get(h, p, self.intr_key(I::Constructor)?)? == a.callee
        {
            return Ok(p);
        }
        let old = self.re_record(p)?;
        if old.is_none() && is_re {
            let source = self.re_get(h, p, "source")?;
            self.tpush(source)?;
            if f.is_undefined() {
                f = self.re_get(h, p, "flags")?;
                self.tpush(f)?;
            }
            p = source;
        }
        let proto = self.proto_from_ctor(h, a.new_target, I::RegExpProto)?;
        self.tpush(proto.into())?;
        let re = self.re_pattern(h, p, f, old)?;
        self.new_regexp(proto, re)
    }
    fn re_index_get(&mut self, h: &mut dyn Host, v: Value) -> X<usize> {
        self.rooted(|e| {
            let n = e.get(h, v, e.intr_key(I::LastIndex)?)?;
            e.tpush(n)?;
            Ok(e.integer_of(h, n)?.clamp(0.0, 9_007_199_254_740_991.0) as usize)
        })
    }
    fn re_index_set(&mut self, h: &mut dyn Host, v: Value, i: usize) -> X<()> {
        self.set(
            h,
            v,
            self.intr_key(I::LastIndex)?,
            Value::number(i as f64),
            true,
        )
    }
    fn re_field(&mut self, arr: ObjRef, name: &str, v: Value) -> X<()> {
        self.rooted(|e| {
            e.tpush(v)?;
            let key = PropertyKey::String(e.heap.intern_str(name)?);
            Ok(e.heap.define_own(arr, key, v, Attrs::DEFAULT)?)
        })
    }
    fn re_array(&mut self) -> X<ObjRef> {
        let arr = self.new_array()?;
        self.tpush(arr.into())?;
        Ok(arr)
    }
    fn re_captures(
        &mut self,
        h: &mut dyn Host,
        s: StrRef,
        re: &RegExp,
        scratch: &Scratch,
        indices: bool,
    ) -> X<ObjRef> {
        let arr = self.re_array()?;
        for span in scratch.captures() {
            self.charge(h, 1)?;
            self.rooted(|e| {
                let v = match span {
                    None => Value::UNDEFINED,
                    Some(t) if indices => {
                        let pair = e.re_array()?;
                        e.array_append(pair, Value::number(t.start as f64))?;
                        e.array_append(pair, Value::number(t.end as f64))?;
                        pair.into()
                    }
                    Some(t) => e.substring_value(h, s, t.start, t.end)?,
                };
                e.append_part(arr, v)
            })?;
        }
        if !indices {
            let index = scratch
                .captures()
                .first()
                .copied()
                .flatten()
                .ok_or_else(fault)?
                .start;
            self.re_field(arr, "index", Value::number(index as f64))?;
            self.re_field(arr, "input", s.into())?;
        }
        let mut groups = Value::UNDEFINED;
        if re.pattern.names().len() != 0 {
            let obj = self.heap.alloc_object(None)?;
            groups = obj.into();
            self.tpush(groups)?;
            for (slot, name) in re.pattern.names() {
                self.charge(h, 1)?;
                let key = PropertyKey::String(self.heap.intern_units(name)?);
                let value = self.element(arr, slot as u32)?;
                if !value.is_undefined() || self.heap.get_own(obj, key)?.is_none() {
                    self.heap.define_own(obj, key, value, Attrs::DEFAULT)?;
                }
            }
        }
        self.re_field(arr, "groups", groups)?;
        Ok(arr)
    }
    fn re_builtin_exec(&mut self, h: &mut dyn Host, v: Value, s: StrRef) -> X<Value> {
        let from = self.re_index_get(h, v)?;
        let Some(re) = self.re_record(v)? else {
            return Err(self.type_error("RegExp required"));
        };
        let flags = re.pattern.flags();
        let update = flags.has(Flags::GLOBAL | Flags::STICKY);
        let scratch = self.re_work(h, |heap, tick| {
            let text = input(heap.string(s)?);
            Ok(Scratch::new(&heap.budget).and_then(|mut scratch| {
                let matched = re.pattern.find(
                    text,
                    if update { from } else { 0 },
                    flags.has(Flags::STICKY),
                    &mut scratch,
                    tick,
                )?;
                Ok(matched.then_some(scratch))
            }))
        })?;
        let Some(scratch) = scratch else {
            if update {
                self.re_index_set(h, v, 0)?;
            }
            return Ok(Value::NULL);
        };
        if update {
            self.re_index_set(
                h,
                v,
                scratch
                    .captures()
                    .first()
                    .copied()
                    .flatten()
                    .ok_or_else(fault)?
                    .end,
            )?;
        }
        let arr = self.re_captures(h, s, &re, &scratch, false)?;
        if flags.has(Flags::HAS_INDICES) {
            let indices = self.re_captures(h, s, &re, &scratch, true)?;
            self.re_field(arr, "indices", indices.into())?;
        }
        Ok(arr.into())
    }
    fn re_exec(&mut self, h: &mut dyn Host, v: Value, s: StrRef) -> X<Value> {
        self.rooted(|e| {
            let exec = e.re_get(h, v, "exec")?;
            if e.callable(exec)? {
                let result = e.call(h, exec, v, &[s.into()])?;
                if result.object().is_none() && !result.is_null() {
                    return Err(e.type_error("Invalid RegExp execution result"));
                }
                Ok(result)
            } else if e.re_record(v)?.is_some() {
                e.re_builtin_exec(h, v, s)
            } else {
                Err(e.type_error("RegExp required"))
            }
        })
    }

    fn re_flags(&mut self, h: &mut dyn Host, v: Value) -> X<(StrRef, Flags)> {
        let s = self.re_text(h, v, "flags")?;
        let mut flags = Flags::default();
        for i in 0..self.heap.string_len(s)? {
            self.charge(h, 1)?;
            flags.0 |= char::from_u32(self.unit_at(s, i)?.into())
                .and_then(Flags::bit)
                .unwrap_or_default();
        }
        Ok((s, flags))
    }
    fn re_advance(&mut self, h: &mut dyn Host, v: Value, s: StrRef, unicode: bool) -> X<()> {
        let i = self.re_index_get(h, v)?;
        self.re_index_set(h, v, input(self.heap.string(s)?).advance(i, unicode))
    }
    fn re_first(&mut self, h: &mut dyn Host, m: Value) -> X<StrRef> {
        let x = self.read_item(h, m, 0)?;
        self.tpush(x)?;
        self.flat_string(h, x)
    }
    fn re_search(&mut self, h: &mut dyn Host, v: Value, s: StrRef) -> X<Value> {
        let key = self.intr_key(I::LastIndex)?;
        let prev = self.get(h, v, key)?;
        self.tpush(prev)?;
        if !self.same_value(prev, Value::int(0))? {
            self.re_index_set(h, v, 0)?;
        }
        let m = self.re_exec(h, v, s)?;
        self.tpush(m)?;
        let cur = self.get(h, v, key)?;
        self.tpush(cur)?;
        if !self.same_value(prev, cur)? {
            self.set(h, v, key, prev, true)?;
        }
        if m.is_null() {
            return Ok(Value::int(-1));
        }
        self.re_get(h, m, "index")
    }
    fn re_collect(
        &mut self,
        h: &mut dyn Host,
        v: Value,
        s: StrRef,
        flags: Flags,
        results: bool,
    ) -> X<ObjRef> {
        let global = flags.has(Flags::GLOBAL);
        if global {
            self.re_index_set(h, v, 0)?;
        }
        let arr = self.re_array()?;
        loop {
            self.charge(h, 1)?;
            let m = self.re_exec(h, v, s)?;
            if m.is_null() {
                break;
            }
            let mark = self.tpush(m)?;
            if results {
                self.array_append(arr, m)?;
            }
            if !global {
                self.trunc(mark);
                break;
            }
            let first = self.re_first(h, m)?;
            if !results {
                self.array_append(arr, first.into())?;
            }
            if self.heap.string_len(first)? == 0 {
                self.re_advance(h, v, s, flags.full_unicode())?;
            }
            self.trunc(mark);
        }
        Ok(arr)
    }
    fn re_species(&mut self, h: &mut dyn Host, v: Value) -> X<Value> {
        let ctor = self.get(h, v, self.intr_key(I::Constructor)?)?;
        if ctor.is_undefined() {
            return self.intr(I::RegExpCtor);
        }
        if ctor.object().is_none() {
            return Err(self.type_error("Expected an object constructor"));
        }
        self.tpush(ctor)?;
        let species = self.get(h, ctor, self.sym_key(I::SymSpecies)?)?;
        if species.is_null() || species.is_undefined() {
            return self.intr(I::RegExpCtor);
        }
        self.tpush(species)?;
        if !self.constructor(h, species)? {
            return Err(self.type_error("Species is not a constructor"));
        }
        Ok(species)
    }
    fn re_clone(&mut self, h: &mut dyn Host, v: Value, split: bool) -> X<(Value, Flags)> {
        let ctor = self.re_species(h, v)?;
        let (s, flags) = self.re_flags(h, v)?;
        let f = if split && !flags.has(Flags::STICKY) {
            let mut out = self.text_buffer()?;
            self.append_string(h, &mut out, s)?;
            self.push_unit(&mut out, b'y'.into())?;
            self.text_value(&out)?
        } else {
            s.into()
        };
        let matcher = self.invoke(h, ctor, Value::UNDEFINED, &[v, f], true)?;
        self.tpush(matcher)?;
        Ok((matcher, flags))
    }
    fn re_match_all(&mut self, h: &mut dyn Host, v: Value, s: StrRef) -> X<Value> {
        let (matcher, flags) = self.re_clone(h, v, false)?;
        let i = self.re_index_get(h, v)?;
        self.re_index_set(h, matcher, i)?;
        Ok(self
            .heap
            .alloc_class(
                Some(self.intr_obj(I::RegExpIteratorProto)?),
                Class::RegExpIterator {
                    matcher,
                    subject: s.into(),
                    global: flags.has(Flags::GLOBAL),
                    unicode: flags.full_unicode(),
                },
            )?
            .into())
    }
    fn re_next(&mut self, h: &mut dyn Host, v: Value) -> X<Value> {
        let Some(o) = v.object() else {
            return Err(self.type_error("RegExp iterator required"));
        };
        let Class::RegExpIterator {
            matcher,
            subject,
            global,
            unicode,
        } = *self.heap.class(o)?
        else {
            return Err(self.type_error("RegExp iterator required"));
        };
        if matcher.is_undefined() {
            return self.iterator_result(h, Value::UNDEFINED, true);
        }
        self.tpush(matcher)?;
        self.tpush(subject)?;
        let s = subject.string().ok_or_else(fault)?;
        let m = self.re_exec(h, matcher, s)?;
        self.tpush(m)?;
        if !global || m.is_null() {
            *self.heap.class_mut(o)? = Class::RegExpIterator {
                matcher: Value::UNDEFINED,
                subject: Value::UNDEFINED,
                global,
                unicode,
            };
        } else {
            let first = self.re_first(h, m)?;
            if self.heap.string_len(first)? == 0 {
                self.re_advance(h, matcher, s, unicode)?;
            }
        }
        self.iterator_result(
            h,
            if m.is_null() { Value::UNDEFINED } else { m },
            m.is_null(),
        )
    }
    fn re_split(&mut self, h: &mut dyn Host, v: Value, s: StrRef, limit: Value) -> X<Value> {
        let (matcher, flags) = self.re_clone(h, v, true)?;
        let arr = self.re_array()?;
        let max = if limit.is_undefined() {
            u32::MAX
        } else {
            to_uint32(self.number_of(h, limit)?)
        };
        if max == 0 {
            return Ok(arr.into());
        }
        let len = self.heap.string_len(s)?;
        if len == 0 {
            if self.re_exec(h, matcher, s)?.is_null() {
                self.array_append(arr, s.into())?;
            }
            return Ok(arr.into());
        }
        let (mut p, mut q) = (0, 0);
        while q < len {
            self.charge(h, 1)?;
            self.re_index_set(h, matcher, q)?;
            let m = self.re_exec(h, matcher, s)?;
            let mark = self.tpush(m)?;
            let end = if m.is_null() {
                p
            } else {
                self.re_index_get(h, matcher)?.min(len)
            };
            if end == p {
                q = input(self.heap.string(s)?).advance(q, flags.full_unicode());
            } else {
                let piece = self.substring_value(h, s, p, q)?;
                self.append_part(arr, piece)?;
                if self.elements_len(arr)? == max {
                    return Ok(arr.into());
                }
                p = end;
                let captures = self.length_of(h, m)? as u64;
                for j in 1..captures {
                    self.charge(h, 1)?;
                    let x = self.read_item(h, m, j)?;
                    self.append_part(arr, x)?;
                    if self.elements_len(arr)? == max {
                        return Ok(arr.into());
                    }
                }
                q = p;
            }
            self.trunc(mark);
        }
        let last = self.substring_value(h, s, p, len)?;
        self.append_part(arr, last)?;
        Ok(arr.into())
    }
    fn re_string_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        if a.this.is_null() || a.this.is_undefined() {
            return Err(self.type_error("String method requires a receiver"));
        }
        let pattern = self.arg(a, 0)?;
        let key = self.sym_key(match n {
            N::StringSearch => I::SymSearch,
            N::StringMatchAll => I::SymMatchAll,
            _ => I::SymMatch,
        })?;
        if pattern.object().is_some() {
            if n == N::StringMatchAll
                && self.like_regexp(h, pattern)?
                && !self.re_flags(h, pattern)?.1.has(Flags::GLOBAL)
            {
                return Err(self.type_error("matchAll requires a global pattern"));
            }
            if let Some(method) = self.get_method(h, pattern, key)? {
                return self.call(h, method, pattern, &[a.this]);
            }
        }
        let s = self.flat_string(h, a.this)?;
        let flags = if n == N::StringMatchAll {
            self.heap.intern_str("g")?.into()
        } else {
            Value::UNDEFINED
        };
        self.tpush(flags)?;
        let re = self.re_pattern(h, pattern, flags, None)?;
        let obj = self.new_regexp(self.intr_obj(I::RegExpProto)?, re)?;
        self.tpush(obj)?;
        let method = self.get(h, obj, key)?;
        self.call(h, method, obj, &[s.into()])
    }

    fn re_hex(&mut self, out: &mut Text, u: u16) -> X<()> {
        self.push_unit(out, 92)?;
        self.push_unit(out, if u < 256 { 120 } else { 117 })?;
        let n = if u < 256 { 2 } else { 4 };
        for i in (0..n).rev() {
            let x = (u >> (4 * i)) & 15;
            self.push_unit(out, x + if x < 10 { 48 } else { 87 })?;
        }
        Ok(())
    }
    fn re_escape(&mut self, h: &mut dyn Host, v: Value) -> X<Value> {
        let Some(s) = v.string() else {
            return Err(self.type_error("RegExp.escape requires a string"));
        };
        self.heap.flatten(s)?;
        let mut out = self.text_buffer()?;
        let mut i = 0;
        while i < self.heap.string_len(s)? {
            self.charge(h, 1)?;
            let u = self.unit_at(s, i)?;
            let ascii = u8::try_from(u).ok();
            if i == 0 && ascii.is_some_and(|b| b.is_ascii_alphanumeric()) {
                self.re_hex(&mut out, u)?;
            } else if ascii.is_some_and(|b| b"^$\\.*+?()[]{}|/".contains(&b)) {
                self.push_unit(&mut out, 92)?;
                self.push_unit(&mut out, u)?;
            } else if matches!(u, 9..=13) {
                self.push_unit(&mut out, 92)?;
                self.push_unit(
                    &mut out,
                    match u {
                        9 => 116,
                        10 => 110,
                        11 => 118,
                        12 => 102,
                        _ => 114,
                    },
                )?;
            } else if (0xd800..=0xdbff).contains(&u)
                && input(self.heap.string(s)?).advance(i, true) == i + 2
            {
                self.push_unit(&mut out, u)?;
                i += 1;
                self.push_unit(&mut out, self.unit_at(s, i)?)?;
            } else if is_str_whitespace(u)
                || (0xd800..=0xdfff).contains(&u)
                || ascii.is_some_and(|b| b",- =<>#&!%:;@~'`\"".contains(&b))
            {
                self.re_hex(&mut out, u)?;
            } else {
                self.push_unit(&mut out, u)?;
            }
            i += 1;
        }
        self.text_value(&out)
    }
    fn re_source(&mut self, h: &mut dyn Host, source: &[u16]) -> X<Value> {
        if source.is_empty() {
            return Ok(self.heap.intern_str("(?:)")?.into());
        }
        let mut out = self.text_buffer()?;
        let mut escape = false;
        let mut class = false;
        for &u in source {
            self.charge(h, 1)?;
            if matches!(u, 10 | 13 | 0x2028 | 0x2029) {
                if !escape {
                    self.push_unit(&mut out, 92)?;
                }
                if u < 256 {
                    self.push_unit(&mut out, if u == 10 { 110 } else { 114 })?;
                } else {
                    for b in b"u202" {
                        self.push_unit(&mut out, (*b).into())?;
                    }
                    self.push_unit(&mut out, 48 + (u & 15))?;
                }
            } else {
                if !escape {
                    match u {
                        91 => class = true,
                        93 => class = false,
                        47 if !class => self.push_unit(&mut out, 92)?,
                        _ => {}
                    }
                }
                self.push_unit(&mut out, u)?;
            }
            escape = !escape && u == 92;
        }
        self.text_value(&out)
    }
    fn re_props(&mut self, h: &mut dyn Host, n: N, v: Value) -> X<Value> {
        if n == N::RegExpFlags {
            let mut out = self.text_buffer()?;
            for &(_, name, b) in FLAGS {
                let x = self.re_get(h, v, name)?;
                if self.truthy(x)? {
                    self.push_unit(&mut out, b.into())?;
                }
            }
            return self.text_value(&out);
        }
        if n == N::RegExpToString {
            let src = self.re_text(h, v, "source")?;
            let flags = self.re_text(h, v, "flags")?;
            let mut out = self.text_buffer()?;
            self.push_unit(&mut out, 47)?;
            self.append_string(h, &mut out, src)?;
            self.push_unit(&mut out, 47)?;
            self.append_string(h, &mut out, flags)?;
            return self.text_value(&out);
        }
        let Some(re) = self.re_record(v)? else {
            if v == self.intr(I::RegExpProto)? {
                return if n == N::RegExpSource {
                    self.re_source(h, &[])
                } else {
                    Ok(Value::UNDEFINED)
                };
            }
            return Err(self.type_error("RegExp required"));
        };
        if n == N::RegExpSource {
            return self.re_source(h, &re.source);
        }
        let (_, _, b) = FLAGS
            .iter()
            .find(|&&(getter, _, _)| getter == n)
            .ok_or_else(fault)?;
        let flag = Flags::bit(char::from(*b)).ok_or_else(fault)?;
        Ok(Value::bool(re.pattern.flags().has(flag)))
    }
    pub(crate) fn regexp_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| e.regexp_method(h, n, a))
    }
    fn regexp_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        use N::*;
        let v = a.this;
        let x = self.arg(a, 0)?;
        match n {
            RegExpCtor | RegExpCompile => return self.re_construct(h, a, n == RegExpCompile),
            RegExpNext => return self.re_next(h, v),
            RegExpEscape => return self.re_escape(h, x),
            StringMatch | StringMatchAll | StringSearch => return self.re_string_method(h, n, a),
            _ => {}
        }
        if v.object().is_none() {
            return Err(self.type_error("RegExp method requires an object"));
        }
        match n {
            RegExpExec if self.re_record(v)?.is_none() => {
                return Err(self.type_error("RegExp required"))
            }
            RegExpExec | RegExpTest | RegExpSearch | RegExpMatch | RegExpMatchAll | RegExpSplit
            | RegExpReplace => {}
            _ => return self.re_props(h, n, v),
        }
        let s = self.flat_string(h, x)?;
        match n {
            RegExpExec => self.re_builtin_exec(h, v, s),
            RegExpTest => Ok(Value::bool(!self.re_exec(h, v, s)?.is_null())),
            RegExpSearch => self.re_search(h, v, s),
            RegExpMatch => {
                let flags = self.re_flags(h, v)?.1;
                if !flags.has(Flags::GLOBAL) {
                    return self.re_exec(h, v, s);
                }
                let arr = self.re_collect(h, v, s, flags, false)?;
                Ok(if self.elements_len(arr)? == 0 {
                    Value::NULL
                } else {
                    arr.into()
                })
            }
            RegExpMatchAll => self.re_match_all(h, v, s),
            RegExpSplit => self.re_split(h, v, s, self.arg(a, 1)?),
            RegExpReplace => self.re_replace(h, v, s, self.arg(a, 1)?),
            _ => Err(fault()),
        }
    }

    fn re_replace(
        &mut self,
        h: &mut dyn Host,
        v: Value,
        s: StrRef,
        replacement: Value,
    ) -> X<Value> {
        let template = if self.callable(replacement)? {
            None
        } else {
            Some(self.flat_string(h, replacement)?)
        };
        let flags = self.re_flags(h, v)?.1;
        // Snapshot results before evaluating a single replacement.
        let matches = self.re_collect(h, v, s, flags, true)?;
        let mut out = self.text_buffer()?;
        let mut next = 0;
        let len = self.heap.string_len(s)?;
        for i in 0..self.elements_len(matches)? {
            self.charge(h, 1)?;
            let m = self.element(matches, i)?;
            let count = (self.length_of(h, m)? as u64).saturating_sub(1);
            let mark = self.tpush(m)?;
            let first = self.re_first(h, m)?;
            let pos = self.re_get(h, m, "index")?;
            self.tpush(pos)?;
            let at = (self.integer_of(h, pos)? as usize).min(len);
            let end = at + self.heap.string_len(first)?;
            let args = self.re_array()?;
            self.array_append(args, first.into())?;
            for j in 1..=count {
                self.charge(h, 1)?;
                let x = self.read_item(h, m, j)?;
                self.rooted(|e| {
                    e.tpush(x)?;
                    let value = if x.is_undefined() {
                        x
                    } else {
                        e.flat_string(h, x)?.into()
                    };
                    e.array_append(args, value)
                })?;
            }
            let groups = self.re_get(h, m, "groups")?;
            self.tpush(groups)?;
            let mut text = self.text_buffer()?;
            if let Some(r) = template {
                let named = if groups.is_undefined() {
                    None
                } else {
                    let o = self.object_of(groups)?;
                    self.tpush(o.into())?;
                    Some(o)
                };
                self.substitute(h, &mut text, r, s, at..end, Some((args, named)))?;
            } else {
                self.array_append(args, Value::number(at as f64))?;
                self.array_append(args, s.into())?;
                if !groups.is_undefined() {
                    self.array_append(args, groups)?;
                }
                let value = self.call(
                    h,
                    self.intr(I::ApplyIntrinsic)?,
                    replacement,
                    &[Value::UNDEFINED, args.into()],
                )?;
                self.tpush(value)?;
                let value = self.flat_string(h, value)?;
                self.append_string(h, &mut text, value)?;
            }
            if at >= next {
                self.append_range(h, &mut out, s, next, at)?;
                self.text_room(&mut out, text.len())?;
                for &u in text.iter() {
                    self.charge(h, 1)?;
                    out.push_within_capacity(u).map_err(|_| fault())?;
                }
                next = end;
            }
            self.trunc(mark);
        }
        self.append_range(h, &mut out, s, next, len)?;
        self.text_value(&out)
    }
}
