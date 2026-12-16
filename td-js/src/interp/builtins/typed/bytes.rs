//! Uint8Array string conversions (§23.2). Setters commit a complete
//! quantum at a time, including on a subsequent syntax error.
use super::{fault, num, Args, Element, Engine, Host, Typed, Value, View, I, N, X};
use crate::heap::{Attrs, PropertyKey};
use crate::interp::{props::Key, Abrupt, ErrorKind, Piece};
use crate::{StrRef, MAX_STRING};
use td_alloc::BudgetVec;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    Loose,
    Strict,
    Stop,
}

#[derive(Clone, Copy, Default)]
struct Alphabet {
    url: bool,
    omit: bool,
}

#[derive(Clone, Copy)]
enum Codec {
    Hex,
    Base64(Alphabet, Last),
}

impl Codec {
    fn digits(self) -> &'static [u8] {
        match self {
            Self::Hex => b"0123456789abcdef",
            Self::Base64(a, _) if a.url => {
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
            }
            Self::Base64(..) => b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
        }
    }
}

fn hex(unit: u16) -> Option<u8> {
    let c = u8::try_from(unit).ok()?;
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn sextet(unit: u16, url: bool) -> Option<u32> {
    let c = u8::try_from(unit).ok()?;
    Some(u32::from(match c {
        b'0'..=b'9' => c - b'0' + 52,
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'+' if !url => 62,
        b'/' if !url => 63,
        b'-' if url => 62,
        b'_' if url => 63,
        _ => return None,
    }))
}

// The source stays in the argument list. No user code runs during a
// pass, so the leaf survives writes to the destination buffer.
struct Input {
    leaf: Option<(StrRef, usize, usize)>,
}

impl Input {
    fn read(&mut self, e: &mut Engine, h: &mut dyn Host, s: StrRef, i: usize) -> X<u16> {
        e.charge(h, 1)?;
        let (leaf, at, end) = if let Some(entry) = self.leaf {
            entry
        } else {
            let (leaf, at) = e.heap.string_leaf(s, i)?;
            (leaf, at, e.heap.string_len(leaf)?)
        };
        self.leaf = (at + 1 < end).then_some((leaf, at + 1, end));
        e.unit_at(leaf, at)
    }
}

struct Decode {
    read: usize,
    written: usize,
    limit: usize,
    dest: Option<View>,
}

impl Decode {
    fn write(&mut self, e: &mut Engine, bytes: &[u8]) -> X<()> {
        if let Some(v) = self.dest {
            let at = v.offset + self.written;
            let out = e
                .heap
                .buffer_mut(v.buffer)?
                .bytes
                .as_mut()
                .and_then(|b| b.get_mut(at..at + bytes.len()))
                .ok_or_else(fault)?;
            out.copy_from_slice(bytes);
        }
        self.written += bytes.len();
        Ok(())
    }
}

impl Engine {
    fn byte_option(&mut self, h: &mut dyn Host, options: Value, name: &str) -> X<Value> {
        let key = self.heap.intern_str(name)?;
        self.tpush(key.into())?;
        let v = self.get(h, options, Key::Prop(PropertyKey::String(key)))?;
        self.tpush(v)?;
        Ok(v)
    }

    fn byte_option_is(&mut self, value: Value, name: &str) -> X<bool> {
        let Some(s) = value.string() else {
            return Ok(false);
        };
        if self.heap.string_len(s)? != name.len() {
            return Ok(false);
        }
        self.heap.flatten(s)?;
        Ok(self.heap.string(s)?.units().eq(name.encode_utf16()))
    }

    fn byte_codec(&mut self, h: &mut dyn Host, n: N, options: Value, encode: bool) -> X<Codec> {
        if matches!(n, N::Uint8FromHex | N::Uint8SetFromHex | N::Uint8ToHex) {
            return Ok(Codec::Hex);
        }
        let mut alphabet = Alphabet::default();
        let mut last = Last::Loose;
        if !options.is_undefined() {
            if options.object().is_none() {
                return Err(self.type_error("Expected base64 options"));
            }
            let v = self.byte_option(h, options, "alphabet")?;
            if !v.is_undefined() && !self.byte_option_is(v, "base64")? {
                if !self.byte_option_is(v, "base64url")? {
                    return Err(self.type_error("Invalid base64 alphabet"));
                }
                alphabet.url = true;
            }
            if encode {
                let omit = self.byte_option(h, options, "omitPadding")?;
                alphabet.omit = self.truthy(omit)?;
            } else {
                let v = self.byte_option(h, options, "lastChunkHandling")?;
                if self.byte_option_is(v, "strict")? {
                    last = Last::Strict;
                } else if self.byte_option_is(v, "stop-before-partial")? {
                    last = Last::Stop;
                } else if !v.is_undefined() && !self.byte_option_is(v, "loose")? {
                    return Err(self.type_error("Invalid base64 chunk handling"));
                }
            }
        }
        Ok(Codec::Base64(alphabet, last))
    }

    pub(super) fn byte_text(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let ctor = matches!(n, N::Uint8FromHex | N::Uint8FromBase64);
        let encode = matches!(n, N::Uint8ToHex | N::Uint8ToBase64);
        let receiver = if ctor {
            None
        } else {
            let Some(t) = self.typed(a.this)?.filter(|t| t.element == Element::Uint8) else {
                return Err(self.type_error("Expected a Uint8Array"));
            };
            if !encode && self.heap.buffer(t.view.buffer)?.immutable {
                return Err(self.type_error("Immutable ArrayBuffer"));
            }
            Some(t)
        };
        let arg = self.arg(a, 0)?;
        if !encode && arg.string().is_none() {
            return Err(self.type_error("Expected an encoded string"));
        }
        let options = if encode { arg } else { self.arg(a, 1)? };
        let codec = self.byte_codec(h, n, options, encode)?;
        if encode {
            return self.encode_bytes(h, receiver.ok_or_else(fault)?, codec);
        }
        let s = arg.string().ok_or_else(fault)?;
        if let Some(t) = receiver {
            let limit = self.typed_length(t)?;
            let result = self.decode_bytes(h, codec, s, Some(t.view), limit)?;
            let obj = self
                .heap
                .alloc_object(Some(self.intr_obj(I::ObjectProto)?))?;
            self.tpush(obj.into())?;
            for (name, value) in [("read", result.read), ("written", result.written)] {
                let key = self.heap.intern_str(name)?;
                self.heap
                    .define_own(obj, PropertyKey::String(key), num(value), Attrs::DEFAULT)?;
            }
            Ok(obj.into())
        } else {
            // No intermediate decoded buffer. The first pass validates
            // and sizes the fixed result before allocating its storage.
            let count = self.decode_bytes(h, codec, s, None, usize::MAX)?.written;
            let out =
                self.typed_alloc(h, Element::Uint8, self.intr_obj(I::Uint8ArrayProto)?, count)?;
            let view = self.typed(out)?.ok_or_else(fault)?.view;
            self.decode_bytes(h, codec, s, Some(view), count)?;
            Ok(out)
        }
    }

    fn encode_bytes(&mut self, h: &mut dyn Host, t: Typed, codec: Codec) -> X<Value> {
        let n = self.typed_length(t)?;
        let (len, width) = match codec {
            Codec::Hex => (2 * n, 4),
            Codec::Base64(a, _) if a.omit => ((8 * n).div_ceil(6), 6),
            Codec::Base64(..) => (4 * n.div_ceil(3), 6),
        };
        if len > MAX_STRING {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid string length")]));
        }
        let mut out = self
            .heap
            .retry(|heap| Ok(BudgetVec::with_capacity(&heap.budget, len)?))?;
        let digits = codec.digits();
        let bytes = self
            .heap
            .buffer(t.view.buffer)?
            .bytes
            .as_ref()
            .and_then(|b| b.get(t.view.offset..t.view.offset + n))
            .ok_or_else(fault)?;
        let mut bits = 0usize;
        let mut used = 0u32;
        let mask = (1usize << width) - 1;
        for &byte in bytes {
            Self::charge_work(h, &mut self.fuel, &mut self.countdown, 1)?;
            bits = (bits << 8) | usize::from(byte);
            used += 8;
            while used >= width {
                used -= width;
                let digit = digits.get((bits >> used) & mask).ok_or_else(fault)?;
                out.push_within_capacity(*digit).map_err(|_| fault())?;
            }
        }
        if used > 0 {
            let digit = digits
                .get((bits << (width - used)) & mask)
                .ok_or_else(fault)?;
            out.push_within_capacity(*digit).map_err(|_| fault())?;
        }
        while out.len() < len {
            out.push_within_capacity(b'=').map_err(|_| fault())?;
        }
        Ok(self.heap.alloc_latin1(out)?.into())
    }

    fn byte_syntax(&mut self) -> Abrupt {
        self.throw(ErrorKind::Syntax, &[Piece::S("Invalid encoded bytes")])
    }

    fn decode_bytes(
        &mut self,
        h: &mut dyn Host,
        codec: Codec,
        s: StrRef,
        dest: Option<View>,
        limit: usize,
    ) -> X<Decode> {
        let len = self.heap.string_len(s)?;
        let mut out = Decode {
            read: 0,
            written: 0,
            limit,
            dest,
        };
        match codec {
            Codec::Hex => {
                if len % 2 != 0 {
                    return Err(self.byte_syntax());
                }
                let mut input = Input { leaf: None };
                while out.read < len && out.written < limit {
                    let mut byte = 0u8;
                    for i in out.read..out.read + 2 {
                        let unit = input.read(self, h, s, i)?;
                        byte = (byte << 4) | hex(unit).ok_or_else(|| self.byte_syntax())?;
                    }
                    out.write(self, &[byte])?;
                    out.read += 2;
                }
            }
            Codec::Base64(alphabet, last) => self.decode64(h, s, alphabet.url, last, &mut out)?,
        }
        Ok(out)
    }

    fn decode64(
        &mut self,
        h: &mut dyn Host,
        s: StrRef,
        url: bool,
        last: Last,
        out: &mut Decode,
    ) -> X<()> {
        if out.limit == 0 {
            return Ok(());
        }
        let len = self.heap.string_len(s)?;
        let mut bits = 0u32;
        let mut digits = 0usize;
        let mut pad = 0usize;
        let mut input = Input { leaf: None };
        for i in 0..len {
            let unit = input.read(self, h, s, i)?;
            if matches!(unit, 9 | 10 | 12 | 13 | 32) {
                continue;
            }
            if unit == 61 {
                if digits < 2 || digits + pad >= 4 {
                    return Err(self.byte_syntax());
                }
                pad += 1;
                continue;
            }
            if pad != 0 {
                return Err(self.byte_syntax());
            }
            let digit = sextet(unit, url).ok_or_else(|| self.byte_syntax())?;
            if digits > out.limit - out.written {
                return Ok(());
            }
            bits = (bits << 6) | digit;
            digits += 1;
            if digits == 4 {
                let [_, a, b, c] = bits.to_be_bytes();
                out.write(self, &[a, b, c])?;
                out.read = i + 1;
                if out.written == out.limit {
                    return Ok(());
                }
                bits = 0;
                digits = 0;
            }
        }
        if digits != 0 {
            if digits + pad != 4 {
                if last == Last::Stop {
                    return Ok(());
                }
                if last == Last::Strict || pad != 0 || digits == 1 {
                    return Err(self.byte_syntax());
                }
            }
            let shift = (4 - digits) * 6;
            let [_, a, b, c] = (bits << shift).to_be_bytes();
            if last == Last::Strict && (c != 0 || (digits == 2 && b != 0)) {
                return Err(self.byte_syntax());
            }
            if digits == 2 {
                out.write(self, &[a])?;
            } else {
                out.write(self, &[a, b])?;
            }
        }
        out.read = len;
        Ok(())
    }
}
