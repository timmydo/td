//! Number (§21.1), Math (§21.3) and numeric globals (§19.2).
use super::super::natives::{Args, Native as N};
use super::super::numconv::{is_str_whitespace, to_int32, to_uint32};
use super::super::{fault, Engine, ErrorKind, Host, Piece, X};
use crate::{StrRef, StrView, Value};
use core::fmt::{Result as Fmt, Write};
use td_math::f64 as m;

impl Engine {
    pub(crate) fn numeric_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        use N::*;
        let first = self.arg(a, 0)?;
        let second = self.arg(a, 1)?;
        match n {
            NumberIsFinite | NumberIsInteger | NumberIsSafeInteger | NumberIsNaN => {
                return Ok(Value::bool(first.as_number().is_some_and(|x| match n {
                    NumberIsNaN => x.is_nan(),
                    NumberIsFinite => x.is_finite(),
                    _ => {
                        x.is_finite()
                            && m::trunc(x) == x
                            && (n != NumberIsSafeInteger || x.abs() < 9007199254740992.0)
                    }
                })))
            }
            NumberParseInt | NumberParseFloat => {
                return self.rooted(|e| {
                    let s = e.flat_string(h, first)?;
                    let radix = if n == NumberParseInt {
                        Some(to_int32(e.number_of(h, second)?))
                    } else {
                        None
                    };
                    Ok(Value::number(e.numeric_prefix(h, s, radix)?))
                })
            }
            NumberLocale => {
                let x = self.this_number(a.this)?;
                if x.is_infinite() {
                    return Ok(self
                        .heap
                        .alloc_string(StrView::Utf16(if x < 0.0 { &[45, 8734] } else { &[8734] }))?
                        .into());
                }
                if x.is_nan() {
                    return Ok(self.number_string(x)?.into());
                }
                let mut result = Buffer::<420>::new();
                decimal_output(&mut result, x, n, 3, false).map_err(|_| fault())?;
                return Ok(self
                    .heap
                    .alloc_string(StrView::Latin1(result.bytes().map_err(|_| fault())?))?
                    .into());
            }
            NumberToFixed | NumberToPrecision | NumberToExponential => {
                let x = self.this_number(a.this)?;
                if n == NumberToPrecision && first.is_undefined() {
                    return Ok(self.number_string(x)?.into());
                }
                let count = self.integer_of(h, first)?;
                if n != NumberToFixed && !x.is_finite() {
                    return Ok(self.number_string(x)?.into());
                }
                if count < if n == NumberToPrecision { 1.0 } else { 0.0 } || count > 100.0 {
                    return Err(
                        self.throw(ErrorKind::Range, &[Piece::S("Invalid number of digits")])
                    );
                }
                if !x.is_finite() || n == NumberToFixed && x.abs() >= 1e21 {
                    return Ok(self.number_string(x)?.into());
                }
                let mut result = Buffer::<128>::new();
                decimal_output(&mut result, x, n, count as i32, first.is_undefined())
                    .map_err(|_| fault())?;
                return Ok(self
                    .heap
                    .alloc_string(StrView::Latin1(result.bytes().map_err(|_| fault())?))?
                    .into());
            }
            MathRandom => {
                return Ok(Value::number(
                    (h.random_u64() >> 11) as f64 / 9007199254740992.0,
                ))
            }
            MathMax | MathMin | MathHypot => {
                let (mut inf, mut nan) = (false, false);
                let max = n == MathMax;
                let mut acc = if max {
                    f64::NEG_INFINITY
                } else if n == MathMin {
                    f64::INFINITY
                } else {
                    0.0
                };
                for i in 0..a.argc {
                    self.charge(h, 1)?;
                    let v = self.number_of(h, self.arg(a, i)?)?;
                    if n == MathHypot {
                        inf |= v.is_infinite();
                        nan |= v.is_nan();
                        acc = m::hypot(acc, v)
                    } else if v.is_nan()
                        || if max { v > acc } else { v < acc }
                        || v == 0.0 && acc == 0.0 && v.is_sign_positive() == max
                    {
                        acc = v
                    }
                }
                return Ok(Value::number(if inf {
                    f64::INFINITY
                } else if nan {
                    f64::NAN
                } else {
                    acc
                }));
            }
            _ => {}
        }
        let x = self.number_of(h, first)?;
        Ok(Value::number(match n {
            GlobalIsFinite => return Ok(Value::bool(x.is_finite())),
            GlobalIsNaN => return Ok(Value::bool(x.is_nan())),
            MathAbs => x.abs(),
            MathAcos => m::acos(x),
            MathAcosh => m::acosh(x),
            MathAsin => m::asin(x),
            MathAsinh => m::asinh(x),
            MathAtan => m::atan(x),
            MathAtanh => m::atanh(x),
            MathAtan2 => m::atan2(x, self.number_of(h, second)?),
            MathCbrt => m::cbrt(x),
            MathCeil => m::ceil(x),
            MathClz32 => f64::from(to_uint32(x).leading_zeros()),
            MathCos => m::sin_cos(x).1,
            MathCosh => m::cosh(x),
            MathExp => m::exp(x),
            MathExpm1 => m::expm1(x),
            MathFloor => m::floor(x),
            MathF16round => super::binary::half_number(super::binary::half_bits(x)),
            MathFround => f64::from(x as f32),
            MathImul => f64::from(to_int32(x).wrapping_mul(to_int32(self.number_of(h, second)?))),
            MathLog => m::ln(x),
            MathLog1p => m::log1p(x),
            MathLog10 => m::log10(x),
            MathLog2 => m::log2(x),
            MathPow => super::super::ops::exponentiate(x, self.number_of(h, second)?),
            MathRound => {
                let y = m::trunc(x);
                let d = x - y;
                if d >= 0.5 {
                    y + 1.0
                } else if d < -0.5 {
                    y - 1.0
                } else {
                    y
                }
            }
            MathSign => {
                if x == 0.0 || x.is_nan() {
                    x
                } else {
                    x.signum()
                }
            }
            MathSin => m::sin_cos(x).0,
            MathSinh => m::sinh(x),
            MathSqrt => m::sqrt(x),
            MathTan => m::tan(x),
            MathTanh => m::tanh(x),
            MathTrunc => m::trunc(x),
            _ => return Err(fault()),
        }))
    }

    fn numeric_prefix(&mut self, h: &mut dyn Host, s: StrRef, radix: Option<i32>) -> X<f64> {
        let len = self.heap.string_len(s)?;
        let mut i = 0;
        while i < len && is_str_whitespace(self.unit_at(s, i)?) {
            self.charge(h, 1)?;
            i += 1;
        }
        let get = |e: &Engine, i: usize| {
            if i < len {
                e.unit_at(s, i).map(Some)
            } else {
                Ok(None)
            }
        };
        let negative = get(self, i)? == Some(45);
        if matches!(get(self, i)?, Some(43 | 45)) {
            i += 1
        }
        let sign = if negative { -1.0 } else { 1.0 };
        if let Some(radix) = radix {
            let hex = matches!(radix, 0 | 16)
                && get(self, i)? == Some(48)
                && matches!(get(self, i + 1)?, Some(120 | 88));
            let r = if hex {
                i += 2;
                16
            } else if radix == 0 {
                10
            } else if (2..=36).contains(&radix) {
                radix as u32
            } else {
                return Ok(f64::NAN);
            };
            // 1024 bits suffice for every finite binary64 integer. Round
            // once via the same bit reader as a hexadecimal literal.
            let mut limbs = [0u32; 32];
            let start = i;
            while i < len {
                self.charge(h, 1)?;
                let Some(d) =
                    char::from_u32(self.unit_at(s, i)? as u32).and_then(|c| c.to_digit(r))
                else {
                    break;
                };
                let mut carry = u64::from(d);
                for limb in &mut limbs {
                    let v = u64::from(*limb) * u64::from(r) + carry;
                    *limb = v as u32;
                    carry = v >> 32;
                }
                if carry != 0 {
                    return Ok(sign * f64::INFINITY);
                }
                i += 1;
            }
            return Ok(if i == start {
                f64::NAN
            } else {
                sign * crate::number::power_of_two(
                    limbs
                        .into_iter()
                        .rev()
                        .flat_map(|v| (0..8).rev().map(move |j| (v >> (j * 4)) & 15)),
                    4,
                )
            });
        }
        let mut infinity = true;
        for (k, c) in "Infinity".encode_utf16().enumerate() {
            if get(self, i + k)? != Some(c) {
                infinity = false;
                break;
            }
        }
        if infinity {
            return Ok(sign * f64::INFINITY);
        }
        let start = i;
        let mut dot = false;
        let mut digit = false;
        while i < len {
            self.charge(h, 1)?;
            match self.unit_at(s, i)? {
                48..=57 => digit = true,
                46 if !dot => dot = true,
                _ => break,
            }
            i += 1;
        }
        if !digit {
            return Ok(f64::NAN);
        }
        if matches!(get(self, i)?, Some(69 | 101)) {
            let mut j = i + 1;
            if matches!(get(self, j)?, Some(43 | 45)) {
                j += 1
            }
            while matches!(get(self, j)?, Some(48..=57)) {
                self.charge(h, 1)?;
                j += 1;
                i = j;
            }
        }
        let view = self.heap.string(s)?;
        Ok(sign
            * crate::number::decimal_bytes(
                view.units().skip(start).take(i - start).map(|u| u as u8),
            )
            .ok_or_else(fault)?)
    }
}

struct Buffer<const CAP: usize> {
    data: [u8; CAP],
    len: usize,
}
impl<const CAP: usize> Buffer<CAP> {
    fn new() -> Self {
        Self {
            data: [0; CAP],
            len: 0,
        }
    }
    fn bytes(&self) -> Result<&[u8], core::fmt::Error> {
        self.data.get(..self.len).ok_or(core::fmt::Error)
    }
}
impl<const CAP: usize> Write for Buffer<CAP> {
    fn write_str(&mut self, s: &str) -> Fmt {
        let end = self.len.saturating_add(s.len());
        self.data
            .get_mut(self.len..end)
            .ok_or(core::fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

// A finite binary64 value has at most 767 significant decimal digits.
// Retain them before applying ECMAScript's ties toward larger magnitude.
fn decimal_output(out: &mut impl Write, x: f64, n: N, count: i32, shortest: bool) -> Fmt {
    let mut buf = Buffer::<800>::new();
    let short = n == N::NumberToExponential && shortest;
    let locale = n == N::NumberLocale;
    if short || locale {
        write!(buf, "{:e}", x.abs())?;
    } else {
        write!(buf, "{:.767e}", x.abs())?;
    }
    let text = core::str::from_utf8(buf.bytes()?).map_err(|_| core::fmt::Error)?;
    let (mantissa, exp) = text.split_once('e').ok_or(core::fmt::Error)?;
    let mut exp = exp.parse::<i32>().map_err(|_| core::fmt::Error)?;
    let mut digits = [0u8; 768];
    let mut len = 0;
    for c in mantissa.bytes().filter(u8::is_ascii_digit) {
        *digits.get_mut(len).ok_or(core::fmt::Error)? = c - b'0';
        len += 1;
    }
    let fixed = n == N::NumberToFixed || locale;
    let mut keep = if fixed {
        exp + 1 + count
    } else if short {
        len as i32
    } else if n == N::NumberToPrecision {
        count
    } else {
        count + 1
    };
    if !short {
        let mut carry = keep >= 0 && digits.get(keep as usize).is_some_and(|d| *d >= 5);
        for d in digits
            .get_mut(keep.max(0) as usize..)
            .ok_or(core::fmt::Error)?
        {
            *d = 0
        }
        if carry {
            for d in digits
                .get_mut(..keep as usize)
                .ok_or(core::fmt::Error)?
                .iter_mut()
                .rev()
            {
                if *d < 9 {
                    *d += 1;
                    carry = false;
                    break;
                }
                *d = 0;
            }
            if carry {
                *digits.first_mut().ok_or(core::fmt::Error)? = 1;
                exp += 1;
                if fixed {
                    keep += 1;
                }
            }
        }
    }
    if x < 0.0 || locale && x.is_sign_negative() {
        out.write_char('-')?;
    }
    let sci = n == N::NumberToExponential || !fixed && (exp < -6 || exp >= keep);
    let lead = if sci { 1 } else { exp + 1 };
    let mut end = if fixed { lead + count } else { keep };
    if locale {
        while end > lead
            && usize::try_from(end - 1)
                .ok()
                .and_then(|i| digits.get(i))
                .copied()
                .unwrap_or(0)
                == 0
        {
            end -= 1
        }
    }
    for i in (lead - 1).min(0)..end.max(lead) {
        if i == lead {
            out.write_char('.')?;
        }
        if locale && i > 0 && i < lead && (lead - i) % 3 == 0 {
            out.write_char(',')?
        }
        let d = usize::try_from(i)
            .ok()
            .and_then(|j| digits.get(j))
            .copied()
            .unwrap_or(0);
        out.write_char(char::from(b'0' + d))?;
    }
    if sci {
        write!(out, "e{exp:+}")?;
    }
    Ok(())
}
