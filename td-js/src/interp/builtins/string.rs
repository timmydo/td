//! String operations over UTF-16 code units (§22.1).
use super::super::natives::{Args, Native as N};
use super::super::numconv::{is_str_whitespace, to_uint32};
use super::super::props::Key;
use super::super::{fault, Engine, ErrorKind, Host, Piece, I, X};
use super::text::Text;
use crate::{PropertyKey, StrRef, StrView, Value, MAX_STRING};
use td_alloc::BudgetVec;

fn offset(x: f64, len: usize) -> usize {
    if x < 0.0 {
        len.saturating_sub((-x) as usize)
    } else {
        (x as usize).min(len)
    }
}
fn high(u: u16) -> bool {
    (0xd800..=0xdbff).contains(&u)
}
fn low(u: u16) -> bool {
    (0xdc00..=0xdfff).contains(&u)
}

impl Engine {
    pub(super) fn flat_string(&mut self, h: &mut dyn Host, v: Value) -> X<StrRef> {
        let s = self.string_of(h, v)?;
        self.tpush(s.into())?;
        self.heap.flatten(s)?;
        Ok(s)
    }

    pub(super) fn append_range(
        &mut self,
        h: &mut dyn Host,
        out: &mut Text,
        s: StrRef,
        start: usize,
        end: usize,
    ) -> X<()> {
        self.text_room(out, end.saturating_sub(start))?;
        for i in start..end {
            self.charge(h, 1)?;
            out.push_within_capacity(self.unit_at(s, i)?)
                .map_err(|_| fault())?;
        }
        Ok(())
    }
    pub(super) fn substring_value(
        &mut self,
        h: &mut dyn Host,
        s: StrRef,
        start: usize,
        end: usize,
    ) -> X<Value> {
        if end <= start {
            return self.intr(I::Empty);
        }
        if start == 0 && end == self.heap.string_len(s)? {
            return Ok(s.into());
        }
        let mut text = self.text_buffer()?;
        self.append_range(h, &mut text, s, start, end)?;
        self.text_value(&text)
    }
    pub(super) fn text_value(&mut self, t: &[u16]) -> X<Value> {
        Ok(self.heap.alloc_string(StrView::Utf16(t))?.into())
    }
    fn add_converted(&mut self, h: &mut dyn Host, out: &mut Text, v: Value) -> X<()> {
        self.rooted(|e| {
            e.tpush(v)?;
            let s = e.flat_string(h, v)?;
            e.append_string(h, out, s)
        })
    }
    fn string_static(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let mut out = self.text_buffer()?;
        if n == N::StringRaw {
            let first = self.object_of(self.arg(a, 0)?)?;
            self.tpush(first.into())?;
            let key = Key::Prop(PropertyKey::String(self.heap.intern_str("raw")?));
            let raw = self.get(h, first.into(), key)?;
            let obj = self.object_of(raw)?;
            self.tpush(obj.into())?;
            let len = self.length_of(h, obj.into())? as u64;
            for i in 0..len {
                self.charge(h, 1)?;
                if i > 0 && i < u64::from(a.argc) {
                    self.add_converted(h, &mut out, self.arg(a, i as u32)?)?;
                }
                let key = self.position(i)?;
                let part = self.get(h, obj.into(), key)?;
                self.add_converted(h, &mut out, part)?;
            }
        } else {
            for i in 0..a.argc {
                self.charge(h, 1)?;
                let x = self.number_of(h, self.arg(a, i)?)?;
                let mut u = if n == N::StringFromCharCode {
                    to_uint32(x) & 65535
                } else {
                    if !(0.0..=1114111.0).contains(&x) || f64::from(x as u32) != x {
                        return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid code point")]));
                    }
                    x as u32
                };
                if u >= 65536 {
                    u -= 65536;
                    self.push_unit(&mut out, 0xd800 + (u >> 10) as u16)?;
                    u = 0xdc00 + (u & 1023);
                }
                self.push_unit(&mut out, u as u16)?;
            }
        }
        self.text_value(&out)
    }
    pub(super) fn push_unit(&mut self, t: &mut Text, u: u16) -> X<()> {
        self.text_room(t, 1)?;
        t.push_within_capacity(u).map_err(|_| fault())
    }
    pub(super) fn like_regexp(&mut self, h: &mut dyn Host, v: Value) -> X<bool> {
        if v.object().is_none() {
            return Ok(false);
        }
        let flag = self.get(h, v, self.sym_key(I::SymMatch)?)?;
        if flag.is_undefined() {
            return Ok(matches!(
                self.heap.class(v.object().ok_or_else(fault)?)?,
                crate::heap::object::Class::RegExp(_)
            ));
        }
        self.truthy(flag)
    }
    pub(crate) fn string_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| e.string_method(h, n, a))
    }
    // Annex B CreateHTML escapes only quotes in the attribute.
    fn html_method(
        &mut self,
        h: &mut dyn Host,
        s: StrRef,
        tag: &str,
        attr: &str,
        x: Value,
    ) -> X<Value> {
        // Both names are ASCII. Size the escaped attribute before
        // reserving so the closing tag never doubles the buffer.
        let mut size = self.heap.string_len(s)? + 2 * tag.len() + 5;
        let attribute = if attr.is_empty() {
            None
        } else {
            let value = self.flat_string(h, x)?;
            size += attr.len() + 4;
            for i in 0..self.heap.string_len(value)? {
                self.charge(h, 1)?;
                size = size.saturating_add(if self.unit_at(value, i)? == u16::from(b'"') {
                    6
                } else {
                    1
                });
            }
            Some(value)
        };
        let mut out = self.text_buffer()?;
        self.text_room(&mut out, size)?;
        let literal = |e: &mut Engine, t: &mut Text, text: &str| -> X<()> {
            for u in text.encode_utf16() {
                e.push_unit(t, u)?;
            }
            Ok(())
        };
        literal(self, &mut out, "<")?;
        literal(self, &mut out, tag)?;
        if let Some(value) = attribute {
            literal(self, &mut out, " ")?;
            literal(self, &mut out, attr)?;
            literal(self, &mut out, "=\"")?;
            for i in 0..self.heap.string_len(value)? {
                self.charge(h, 1)?;
                let u = self.unit_at(value, i)?;
                if u == u16::from(b'"') {
                    literal(self, &mut out, "&quot;")?;
                } else {
                    self.push_unit(&mut out, u)?;
                }
            }
            literal(self, &mut out, "\"")?;
        }
        literal(self, &mut out, ">")?;
        self.append_string(h, &mut out, s)?;
        literal(self, &mut out, "</")?;
        literal(self, &mut out, tag)?;
        literal(self, &mut out, ">")?;
        self.text_value(&out)
    }

    fn string_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        use N::*;
        if matches!(n, StringFromCharCode | StringFromCodePoint | StringRaw) {
            return self.string_static(h, n, a);
        }
        if a.this.is_null() || a.this.is_undefined() {
            return Err(self.type_error("String method requires a receiver"));
        }
        let x = self.arg(a, 0)?;
        let y = self.arg(a, 1)?;
        if matches!(n, StringSplit | StringReplace | StringReplaceAll) && x.object().is_some() {
            if n == StringReplaceAll && self.like_regexp(h, x)? {
                let key = Key::Prop(PropertyKey::String(self.heap.intern_str("flags")?));
                let flags = self.get(h, x, key)?;
                if flags.is_null() || flags.is_undefined() {
                    return Err(self.type_error("Missing flags"));
                }
                self.tpush(flags)?;
                let f = self.flat_string(h, flags)?;
                let mut global = false;
                for i in 0..self.heap.string_len(f)? {
                    self.charge(h, 1)?;
                    if self.unit_at(f, i)? == 103 {
                        global = true;
                        break;
                    }
                }
                if !global {
                    return Err(self.type_error("replaceAll requires a global pattern"));
                }
            }
            let key = self.sym_key(if n == StringSplit {
                I::SymSplit
            } else {
                I::SymReplace
            })?;
            if let Some(f) = self.get_method(h, x, key)? {
                return self.call(h, f, x, &[a.this, y]);
            }
        }
        let s = self.flat_string(h, a.this)?;
        let html = match n {
            StringAnchor => Some(("a", "name")),
            StringBig => Some(("big", "")),
            StringBlink => Some(("blink", "")),
            StringBold => Some(("b", "")),
            StringFixed => Some(("tt", "")),
            StringFontcolor => Some(("font", "color")),
            StringFontsize => Some(("font", "size")),
            StringItalics => Some(("i", "")),
            StringLink => Some(("a", "href")),
            StringSmall => Some(("small", "")),
            StringStrike => Some(("strike", "")),
            StringSub => Some(("sub", "")),
            StringSup => Some(("sup", "")),
            _ => None,
        };
        if let Some((tag, attr)) = html {
            return self.html_method(h, s, tag, attr, x);
        }
        let len = self.heap.string_len(s)?;
        let mut out = self.text_buffer()?;
        match n {
            StringAt | StringCharAt | StringCharCodeAt | StringCodePointAt => {
                let mut pos = self.integer_of(h, x)?;
                if n == StringAt && pos < 0.0 {
                    pos += len as f64
                }
                if pos < 0.0 || pos >= len as f64 {
                    return match n {
                        StringCharAt => self.intr(I::Empty),
                        StringCharCodeAt => Ok(Value::NAN),
                        _ => Ok(Value::UNDEFINED),
                    };
                }
                let i = pos as usize;
                if matches!(n, StringAt | StringCharAt) {
                    return self.unit_string(s, i);
                }
                let u = self.unit_at(s, i)?;
                if n == StringCodePointAt && high(u) && i + 1 < len {
                    let v = self.unit_at(s, i + 1)?;
                    if low(v) {
                        return Ok(Value::int(
                            65536 + 1024 * i32::from(u - 0xd800) + i32::from(v - 0xdc00),
                        ));
                    }
                }
                Ok(Value::int(i32::from(u)))
            }
            StringLocaleCompare => {
                let t = self.flat_string(h, x)?;
                let (mut i, mut j) = (0, 0);
                loop {
                    self.charge(h, 1)?;
                    let a = self.next_code_point(s, &mut i)?;
                    let b = self.next_code_point(t, &mut j)?;
                    if a != b || a.is_none() {
                        return Ok(Value::int(a.cmp(&b) as i32));
                    }
                }
            }
            StringIsWellFormed | StringToWellFormed => {
                if matches!(self.heap.string(s)?, StrView::Latin1(_)) {
                    return Ok(if n == StringIsWellFormed {
                        Value::TRUE
                    } else {
                        s.into()
                    });
                }
                let mut start = 0;
                let mut i = 0;
                while i < len {
                    self.charge(h, 1)?;
                    let u = self.unit_at(s, i)?;
                    let pair = high(u) && i + 1 < len && low(self.unit_at(s, i + 1)?);
                    if !pair && (high(u) || low(u)) {
                        if n == StringIsWellFormed {
                            return Ok(Value::FALSE);
                        }
                        self.append_range(h, &mut out, s, start, i)?;
                        self.push_unit(&mut out, 0xfffd)?;
                        start = i + 1;
                    }
                    i += if pair { 2 } else { 1 };
                }
                if n == StringIsWellFormed {
                    Ok(Value::TRUE)
                } else if start == 0 {
                    Ok(s.into())
                } else {
                    self.append_range(h, &mut out, s, start, len)?;
                    self.text_value(&out)
                }
            }
            StringConcat => {
                self.append_string(h, &mut out, s)?;
                for i in 0..a.argc {
                    self.charge(h, 1)?;
                    self.add_converted(h, &mut out, self.arg(a, i)?)?;
                }
                self.text_value(&out)
            }
            StringSlice | StringSubstring | StringSubstr => {
                let start = self.integer_of(h, x)?;
                let end = if y.is_undefined() {
                    len as f64
                } else {
                    self.integer_of(h, y)?
                };
                let (left, right) = if n == StringSubstring {
                    let (u, v) = ((start as usize).min(len), (end as usize).min(len));
                    (u.min(v), u.max(v))
                } else {
                    let l = offset(start, len);
                    (
                        l,
                        if n == StringSlice {
                            offset(end, len)
                        } else {
                            l.saturating_add(end as usize).min(len)
                        },
                    )
                };
                self.substring_value(h, s, left, right)
            }
            StringNormalize => self.normalize_string(h, s, x, &mut out),
            StringToLowerCase | StringToLocaleLowerCase => self.change_case(h, s, false, &mut out),
            StringToUpperCase | StringToLocaleUpperCase => self.change_case(h, s, true, &mut out),
            StringTrim | StringTrimStart | StringTrimEnd => {
                let (mut l, mut r) = (0, len);
                if n != StringTrimEnd {
                    while l < r && is_str_whitespace(self.unit_at(s, l)?) {
                        self.charge(h, 1)?;
                        l += 1;
                    }
                }
                if n != StringTrimStart {
                    while l < r && is_str_whitespace(self.unit_at(s, r - 1)?) {
                        self.charge(h, 1)?;
                        r -= 1;
                    }
                }
                self.substring_value(h, s, l, r)
            }
            StringPadStart | StringPadEnd | StringRepeat => {
                let count = self.integer_of(h, x)?;
                let (fill, amount) = if n == StringRepeat {
                    if count < 0.0 || count.is_infinite() {
                        return Err(
                            self.throw(ErrorKind::Range, &[Piece::S("Invalid count value")])
                        );
                    }
                    (s, len.saturating_mul(count as usize))
                } else {
                    if count <= len as f64 {
                        return Ok(s.into());
                    }
                    let f = if y.is_undefined() {
                        let f = self.heap.intern_str(" ")?;
                        self.tpush(f.into())?;
                        f
                    } else {
                        self.flat_string(h, y)?
                    };
                    if self.heap.string_len(f)? == 0 {
                        return Ok(s.into());
                    }
                    (f, (count as usize).saturating_sub(len))
                };
                let size = if n == StringRepeat {
                    amount
                } else {
                    len.saturating_add(amount)
                };
                if size > MAX_STRING {
                    return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid string length")]));
                }
                self.text_room(&mut out, size)?;
                if n == StringPadEnd {
                    self.append_string(h, &mut out, s)?;
                }
                let width = self.heap.string_len(fill)?;
                for i in 0..amount {
                    self.charge(h, 1)?;
                    let at = i.checked_rem(width).ok_or_else(fault)?;
                    self.push_unit(&mut out, self.unit_at(fill, at)?)?;
                }
                if n == StringPadStart {
                    self.append_string(h, &mut out, s)?;
                }
                self.text_value(&out)
            }
            StringSplit | StringReplace | StringReplaceAll | StringIndexOf | StringLastIndexOf
            | StringIncludes | StringStartsWith | StringEndsWith => {
                self.string_search(h, n, s, x, y)
            }
            _ => Err(fault()),
        }
    }
    pub(super) fn next_code_point(&self, s: StrRef, i: &mut usize) -> X<Option<u32>> {
        let len = self.heap.string_len(s)?;
        if *i >= len {
            return Ok(None);
        }
        let u = self.unit_at(s, *i)?;
        *i += 1;
        if high(u) && *i < len {
            let v = self.unit_at(s, *i)?;
            if low(v) {
                *i += 1;
                return Ok(Some(
                    65536 + 1024 * u32::from(u - 0xd800) + u32::from(v - 0xdc00),
                ));
            }
        }
        Ok(Some(u.into()))
    }

    fn string_search(&mut self, h: &mut dyn Host, n: N, s: StrRef, x: Value, y: Value) -> X<Value> {
        use N::*;
        let len = self.heap.string_len(s)?;
        if matches!(n, StringStartsWith | StringEndsWith | StringIncludes)
            && self.like_regexp(h, x)?
        {
            return Err(self.type_error("Search string must not be a regular expression"));
        }
        let split = n == StringSplit;
        let replace = matches!(n, StringReplace | StringReplaceAll);
        let limit = if split && !y.is_undefined() {
            to_uint32(self.number_of(h, y)?)
        } else {
            u32::MAX
        };
        let needle = self.flat_string(h, x)?;
        let width = self.heap.string_len(needle)?;
        let repl = if replace && !self.callable(y)? {
            Some(self.flat_string(h, y)?)
        } else {
            None
        };
        let mut text = self.text_buffer()?;
        let mut array = None;
        if split {
            let arr = self.new_array()?;
            self.tpush(arr.into())?;
            if limit == 0 {
                return Ok(arr.into());
            }
            if x.is_undefined() {
                self.array_append(arr, s.into())?;
                return Ok(arr.into());
            }
            array = Some(arr);
        }
        let pos = match n {
            StringLastIndexOf => {
                let p = self.number_of(h, y)?;
                if p.is_nan() {
                    len
                } else {
                    (p as usize).min(len)
                }
            }
            StringEndsWith if y.is_undefined() => len,
            StringReplace | StringReplaceAll | StringSplit => 0,
            _ => (self.integer_of(h, y)? as usize).min(len),
        };
        let mut start = match n {
            StringLastIndexOf => 0,
            StringEndsWith if width > pos => return Ok(Value::FALSE),
            StringEndsWith => pos - width,
            _ => pos,
        };
        let last = match n {
            StringLastIndexOf => pos,
            StringStartsWith | StringEndsWith => start,
            _ => len,
        };
        if split && width == 0 {
            start = 1
        }
        let mut result = Value::int(-1);
        let mut copied = 0;
        let mut count = 0;
        // KMP failure links keep a long run of a repeated prefix linear.
        let mut links = BudgetVec::new(&self.heap.budget).map_err(super::super::oom)?;
        let single = start == last || width == len.saturating_sub(start);
        if !single && width > 1 && width < len.saturating_sub(start) {
            self.heap.retry(|_| Ok(links.try_reserve(width)?))?;
            links.push_within_capacity(0u32).map_err(|_| fault())?;
            let mut matched = 0;
            for i in 1..width {
                matched =
                    self.advance_match(h, needle, &links, matched, self.unit_at(needle, i)?)?;
                links
                    .push_within_capacity(matched as u32)
                    .map_err(|_| fault())?;
            }
        }
        let mut matched = 0;
        let mut i = start;
        while i.saturating_sub(matched) <= last
            && width <= len.saturating_sub(i.saturating_sub(matched))
            && i <= len
        {
            self.charge(h, 1)?;
            if width > 0 {
                if single {
                    if self.unit_at(needle, matched)? != self.unit_at(s, i)? {
                        break;
                    }
                    matched += 1;
                } else {
                    matched =
                        self.advance_match(h, needle, &links, matched, self.unit_at(s, i)?)?;
                }
                i += 1;
                if matched != width {
                    continue;
                }
            }
            let at = i - width;
            match n {
                StringLastIndexOf => {
                    result = Value::number(at as f64);
                    matched = links.last().copied().unwrap_or(0) as usize;
                }
                StringIndexOf => return Ok(Value::number(at as f64)),
                StringIncludes | StringEndsWith | StringStartsWith => return Ok(Value::TRUE),
                StringSplit => {
                    if width == 0 && i == len {
                        break;
                    }
                    let arr = array.ok_or_else(fault)?;
                    let item = self.substring_value(h, s, copied, at)?;
                    self.append_part(arr, item)?;
                    count += 1;
                    if count == limit {
                        return Ok(arr.into());
                    }
                    copied = i;
                    matched = 0;
                }
                StringReplace | StringReplaceAll => {
                    self.append_range(h, &mut text, s, copied, at)?;
                    if let Some(r) = repl {
                        self.substitute(h, &mut text, r, s, at..i, None)?;
                    } else {
                        let v = self.call(
                            h,
                            y,
                            Value::UNDEFINED,
                            &[needle.into(), Value::number(at as f64), s.into()],
                        )?;
                        self.add_converted(h, &mut text, v)?;
                    }
                    copied = i;
                    matched = 0;
                    if n == StringReplace {
                        break;
                    }
                }
                _ => return Err(fault()),
            }
            if width == 0 {
                i += 1;
            }
        }
        if let Some(arr) = array {
            if width != 0 || len != 0 {
                let v = self.substring_value(h, s, copied, len)?;
                self.append_part(arr, v)?;
            }
            return Ok(arr.into());
        }
        if replace {
            if copied == 0 && text.is_empty() {
                return Ok(s.into());
            }
            self.append_range(h, &mut text, s, copied, len)?;
            return self.text_value(&text);
        }
        if matches!(n, StringIncludes | StringEndsWith | StringStartsWith) {
            return Ok(Value::FALSE);
        }
        Ok(result)
    }
    pub(super) fn append_part(&mut self, arr: crate::ObjRef, v: Value) -> X<()> {
        self.rooted(|e| {
            e.tpush(v)?;
            e.array_append(arr, v)
        })
    }
    fn advance_match(
        &mut self,
        h: &mut dyn Host,
        needle: StrRef,
        links: &[u32],
        mut k: usize,
        u: u16,
    ) -> X<usize> {
        loop {
            self.charge(h, 1)?;
            if self.unit_at(needle, k)? == u {
                return Ok(k + 1);
            }
            if k == 0 {
                return Ok(0);
            }
            k = *links.get(k - 1).ok_or_else(fault)? as usize;
        }
    }
    /// GetSubstitution (§22.1.3.19.1). The captures array includes the full match in slot zero.
    pub(super) fn substitute(
        &mut self,
        h: &mut dyn Host,
        out: &mut Text,
        r: StrRef,
        s: StrRef,
        span: core::ops::Range<usize>,
        captures: Option<(crate::ObjRef, Option<crate::ObjRef>)>,
    ) -> X<()> {
        let (at, end) = (span.start, span.end);
        let mut i = 0;
        let len = self.heap.string_len(r)?;
        while i < len {
            self.charge(h, 1)?;
            let u = self.unit_at(r, i)?;
            i += 1;
            if u == 36 && i < len {
                match self.unit_at(r, i)? {
                    36 => self.push_unit(out, 36)?,
                    38 => {
                        if let Some((arr, _)) = captures {
                            let full = self.element(arr, 0)?.string().ok_or_else(fault)?;
                            self.append_string(h, out, full)?;
                        } else {
                            self.append_range(h, out, s, at, end)?;
                        }
                    }
                    d @ 48..=57 if captures.is_some() => {
                        let (arr, _) = captures.ok_or_else(fault)?;
                        let size = self.elements_len(arr)?;
                        let mut slot = u32::from(d - 48);
                        if i + 1 < len {
                            let second = self.unit_at(r, i + 1)?;
                            if (48..=57).contains(&second) {
                                let candidate = slot * 10 + u32::from(second - 48);
                                if candidate > 0 && candidate < size {
                                    slot = candidate;
                                    i += 1;
                                }
                            }
                        }
                        if slot == 0 || slot >= size {
                            self.push_unit(out, u)?;
                            continue;
                        }
                        let cap = self.element(arr, slot)?;
                        if let Some(text) = cap.string() {
                            self.append_string(h, out, text)?;
                        }
                    }
                    60 if matches!(captures, Some((_, Some(_)))) => {
                        let Some((_, Some(groups))) = captures else {
                            return Err(fault());
                        };
                        let mut j = i + 1;
                        while j < len && self.unit_at(r, j)? != 62 {
                            self.charge(h, 1)?;
                            j += 1;
                        }
                        if j == len {
                            self.push_unit(out, u)?;
                            continue;
                        }
                        self.rooted(|e| {
                            let name = e.substring_value(h, r, i + 1, j)?;
                            e.tpush(name)?;
                            let key = e.key_of(h, name, true)?;
                            e.tpush(Self::key_value(key))?;
                            let cap = e.get(h, groups.into(), key)?;
                            if !cap.is_undefined() {
                                e.add_converted(h, out, cap)?;
                            }
                            Ok(())
                        })?;
                        i = j;
                    }
                    96 => self.append_range(h, out, s, 0, at)?,
                    39 => self.append_range(h, out, s, end, self.heap.string_len(s)?)?,
                    _ => {
                        self.push_unit(out, u)?;
                        continue;
                    }
                }
                i += 1;
            } else {
                self.push_unit(out, u)?;
            }
        }
        Ok(())
    }
}
