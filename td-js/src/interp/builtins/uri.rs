//! URI functions (§19.2.6) and the code-unit escapes of Annex B.2.1.
use super::super::natives::Native;
use super::super::{fault, Abrupt, Engine, ErrorKind, Host, Piece, X};
use super::text::Text;
use crate::{StrRef, Value};

const RESERVED: &[u8] = b";/?:@&=+$,#";

fn hex_digit(n: u16) -> u16 {
    if n < 10 {
        u16::from(b'0') + n
    } else {
        u16::from(b'A') + n - 10
    }
}

impl Engine {
    pub(crate) fn uri(&mut self, h: &mut dyn Host, n: Native, v: Value) -> X<Value> {
        self.rooted(|e| {
            let s = e.flat_string(h, v)?;
            let len = e.heap.string_len(s)?;
            let mut out = e.text_buffer()?;
            let mut i = 0;
            while i < len {
                let start = i;
                let u = e.unit_at(s, i)?;
                i += 1;
                match n {
                    Native::DecodeURI | Native::DecodeComponent if u == 37 => {
                        i = e.percent_sequence(&mut out, s, start, len, n == Native::DecodeURI)?;
                    }
                    Native::Unescape if u == 37 => {
                        if i < len && e.unit_at(s, i)? == 117 {
                            if let Some(value) = e.hex_at(s, i + 1, 4, len)? {
                                e.push_unit(&mut out, value)?;
                                i += 5;
                            } else {
                                e.push_unit(&mut out, u)?;
                            }
                        } else if let Some(value) = e.hex_at(s, i, 2, len)? {
                            e.push_unit(&mut out, value)?;
                            i += 2;
                        } else {
                            e.push_unit(&mut out, u)?;
                        }
                    }
                    Native::EncodeURI | Native::EncodeComponent | Native::Escape => {
                        let legacy = n == Native::Escape;
                        let b = u as u8;
                        let marks: &[u8] = if legacy { b"@*_+-./" } else { b"-_.!~*'()" };
                        if u < 128
                            && (b.is_ascii_alphanumeric()
                                || marks.contains(&b)
                                || n == Native::EncodeURI && RESERVED.contains(&b))
                        {
                            e.push_unit(&mut out, u)?;
                        } else if legacy {
                            if u > 255 {
                                e.push_unit(&mut out, 37)?;
                                e.push_unit(&mut out, 117)?;
                                e.hex_pair(&mut out, (u >> 8) as u8)?;
                            } else {
                                e.push_unit(&mut out, 37)?;
                            }
                            e.hex_pair(&mut out, b)?;
                        } else {
                            let point = if (0xd800..=0xdbff).contains(&u) && i < len {
                                let second = e.unit_at(s, i)?;
                                i += 1;
                                char::decode_utf16([u, second]).next().and_then(Result::ok)
                            } else {
                                char::from_u32(u32::from(u))
                            }
                            .ok_or_else(|| e.bad_uri())?;
                            for &byte in point.encode_utf8(&mut [0; 4]).as_bytes() {
                                e.push_unit(&mut out, 37)?;
                                e.hex_pair(&mut out, byte)?;
                            }
                        }
                    }
                    Native::DecodeURI | Native::DecodeComponent | Native::Unescape => {
                        e.push_unit(&mut out, u)?
                    }
                    _ => return Err(fault()),
                }
                e.charge(h, (i - start) as u32)?;
            }
            e.text_value(&out)
        })
    }
    fn bad_uri(&mut self) -> Abrupt {
        self.throw(ErrorKind::Uri, &[Piece::S("URI malformed")])
    }
    fn hex_pair(&mut self, out: &mut Text, byte: u8) -> X<()> {
        self.push_unit(out, hex_digit(u16::from(byte >> 4)))?;
        self.push_unit(out, hex_digit(u16::from(byte & 15)))
    }
    fn hex_at(&self, s: StrRef, i: usize, count: usize, len: usize) -> X<Option<u16>> {
        if len.saturating_sub(i) < count {
            return Ok(None);
        }
        let mut value = 0;
        for j in i..i + count {
            let u = self.unit_at(s, j)?;
            let Some(d) = char::from_u32(u32::from(u)).and_then(|c| c.to_digit(16)) else {
                return Ok(None);
            };
            value = (value << 4) | d as u16;
        }
        Ok(Some(value))
    }
    // Decode exactly one UTF-8 scalar. decodeURI preserves the original
    // spelling of reserved characters, including the case of each digit.
    fn percent_sequence(
        &mut self,
        out: &mut Text,
        s: StrRef,
        start: usize,
        len: usize,
        uri: bool,
    ) -> X<usize> {
        let mut bytes = [0u8; 4];
        let mut i = start;
        let mut count = 1;
        for (j, slot) in bytes.iter_mut().enumerate() {
            if j == count {
                break;
            }
            if i >= len || self.unit_at(s, i)? != 37 {
                return Err(self.bad_uri());
            }
            let b = self
                .hex_at(s, i + 1, 2, len)?
                .ok_or_else(|| self.bad_uri())? as u8;
            i += 3;
            if j == 0 {
                if uri && RESERVED.contains(&b) {
                    for k in start..i {
                        self.push_unit(out, self.unit_at(s, k)?)?;
                    }
                    return Ok(i);
                }
                count = match b {
                    0..=127 => 1,
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => return Err(self.bad_uri()),
                };
            }
            *slot = b;
        }
        let encoded = bytes.get(..count).ok_or_else(fault)?;
        let decoded = core::str::from_utf8(encoded).map_err(|_| self.bad_uri())?;
        for u in decoded.encode_utf16() {
            self.push_unit(out, u)?;
        }
        Ok(i)
    }
}
