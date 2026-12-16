//! Exact binary64 and radix conversion.
use super::super::numconv::{is_str_whitespace, unit_at};
use super::*;
use crate::{heap::StrView, value::StrRef};

fn integer<'a>(n: f64, words: &'a mut [u16; 64]) -> Big<'a> {
    let exponent = ((n.to_bits() >> 52) & 2047) as i32 - 1023;
    let sig = (n.to_bits() & ((1u64 << 52) - 1)) | (1u64 << 52);
    let mut len = 0;
    for (i, d) in words.iter_mut().enumerate() {
        let shift = exponent - 52 - (16 * i) as i32;
        *d = if (0..16).contains(&shift) {
            (sig << shift) as u16
        } else if (-52..0).contains(&shift) {
            (sig >> -shift) as u16
        } else {
            0
        };
        if *d != 0 {
            len = i + 1;
        }
    }
    Big {
        neg: len != 0 && n < 0.0,
        mag: words.get(..len).unwrap_or_default(),
    }
}

pub(super) fn compare_number(w: &mut Work<'_>, x: Big<'_>, n: f64) -> X<Ordering> {
    if n.is_infinite() {
        return Ok(if n.is_sign_negative() {
            Ordering::Greater
        } else {
            Ordering::Less
        });
    }
    let mut words = [0; 64];
    Ok(w.compare(x, integer(n, &mut words))?.then_with(|| {
        td_math::f64::trunc(n)
            .partial_cmp(&n)
            .unwrap_or(Ordering::Equal)
    }))
}

fn digit(c: u16) -> u32 {
    u32::from(match c {
        48..=57 => c - 48,
        65..=90 => c - 55,
        97..=122 => c - 87,
        _ => 36,
    })
}

fn mul_add(w: &mut Work<'_>, d: &mut Digits, scale: u32, chunk: u32) -> X<()> {
    let mut carry = u64::from(chunk);
    for word in d.iter_mut() {
        w.step()?;
        carry += u64::from(*word) * u64::from(scale);
        *word = carry as u16;
        carry >>= 16;
    }
    while carry != 0 {
        push(d, carry as u16)?;
        carry >>= 16;
    }
    Ok(())
}

fn div_small(w: &mut Work<'_>, d: &mut Digits, scale: u32) -> X<u32> {
    let mut rem = 0u64;
    for word in d.iter_mut().rev() {
        w.step()?;
        let n = (rem << 16) | u64::from(*word);
        *word = (n / u64::from(scale)) as u16;
        rem = n % u64::from(scale);
    }
    trim(d);
    Ok(rem as u32)
}

fn put(out: &mut BudgetVec<u8>, n: u32, group: bool) -> X<()> {
    if group && out.len() % 4 == 3 {
        out.try_push(b',').map_err(Termination::from)?;
    }
    let c = if n < 10 {
        b'0' + n as u8
    } else {
        b'a' + (n - 10) as u8
    };
    Ok(out.try_push(c).map_err(Termination::from)?)
}

impl Engine {
    pub(super) fn big_from_number(&mut self, n: f64) -> X<Value> {
        if !n.is_finite() || td_math::f64::trunc(n) != n {
            return Err(self.big_range());
        }
        let mut words = [0; 64];
        let b = integer(n, &mut words);
        let mut d = self.digits(b.mag.len())?;
        d.try_extend_from_slice(b.mag).map_err(Termination::from)?;
        self.finish_big(d, b.neg)
    }

    pub(in crate::interp) fn big_number(&self, v: Value) -> X<f64> {
        let b = self.heap.big(v)?;
        let n = b.bits();
        if n == 0 {
            return Ok(0.0);
        }
        if n > 1024 {
            return Ok(if b.neg {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            });
        }
        let mut top = 0u64;
        let discard = n.saturating_sub(53);
        for i in (discard..n).rev() {
            top = (top << 1) | u64::from(b.bit(i));
        }
        // Guard and sticky bits round ties to even. Adding a carry
        // beyond the significand increments the exponent as well.
        if discard > 0 && b.bit(discard - 1) && (top & 1 != 0 || b.any_below(discard - 1)) {
            top += 1;
        }
        let abs = if n <= 53 {
            top as f64
        } else {
            f64::from_bits((((n + 1021) as u64) << 52) + top)
        };
        Ok(if b.neg { -abs } else { abs })
    }

    pub(super) fn read_big(&mut self, h: &mut dyn Host, v: Value) -> X<Option<Value>> {
        self.rooted(|e| {
            e.tpush(v)?;
            let s = v.string().ok_or_else(fault)?;
            e.heap.flatten(s)?;
            let view = e.heap.string(s)?;
            let mut work = Work {
                host: h,
                fuel: &mut e.fuel,
                countdown: &mut e.countdown,
            };
            let (mut lo, mut hi) = (0, view.len());
            while lo < hi && unit_at(view, lo).is_some_and(is_str_whitespace) {
                work.step()?;
                lo += 1;
            }
            while lo < hi && unit_at(view, hi - 1).is_some_and(is_str_whitespace) {
                work.step()?;
                hi -= 1;
            }
            if lo == hi {
                return e.big_constant(0).map(Some);
            }
            let mut neg = false;
            let mut radix = 10u32;
            match unit_at(view, lo) {
                Some(43 | 45) => {
                    neg = unit_at(view, lo) == Some(45);
                    lo += 1;
                }
                Some(48) if lo + 1 < hi => {
                    radix = match unit_at(view, lo + 1) {
                        Some(120 | 88) => 16,
                        Some(111 | 79) => 8,
                        Some(98 | 66) => 2,
                        _ => 10,
                    };
                    if radix != 10 {
                        lo += 2;
                    }
                }
                _ => {}
            }
            if lo == hi {
                return Ok(None);
            }
            while lo < hi && unit_at(view, lo) == Some(48) {
                work.step()?;
                lo += 1;
            }
            for i in lo..hi {
                work.step()?;
                if digit(unit_at(view, i).ok_or_else(fault)?) >= radix {
                    return Ok(None);
                }
            }
            let bits = radix.trailing_zeros() as usize;
            let count = hi - lo;
            let min_bits = if radix == 10 { 3 } else { bits };
            if count.saturating_sub(1).saturating_mul(min_bits) >= MAX_BITS {
                return Err(e.big_range());
            }
            let mut d = e.digits(
                (count * if radix == 10 { 4 } else { bits })
                    .div_ceil(16)
                    .min(MAX_WORDS)
                    + 2,
            )?;
            let view = e.heap.string(s)?;
            let mut work = Work {
                host: h,
                fuel: &mut e.fuel,
                countdown: &mut e.countdown,
            };
            if radix != 10 {
                let (mut pending, mut len) = (0, 0);
                for i in (lo..hi).rev() {
                    work.step()?;
                    pending |= digit(unit_at(view, i).ok_or_else(fault)?) << len;
                    len += bits;
                    if len >= 16 {
                        push(&mut d, pending as u16)?;
                        pending >>= 16;
                        len -= 16;
                    }
                }
                if pending != 0 {
                    push(&mut d, pending as u16)?;
                }
            } else {
                while lo < hi {
                    let mut scale = 1;
                    let mut chunk = 0;
                    while lo < hi && scale < 1_000_000_000 {
                        work.step()?;
                        chunk = chunk * 10 + digit(unit_at(view, lo).ok_or_else(fault)?);
                        scale *= 10;
                        lo += 1;
                    }
                    mul_add(&mut work, &mut d, scale, chunk)?;
                    if d.len() > MAX_WORDS {
                        return Err(e.big_range());
                    }
                }
            }
            e.finish_big(d, neg).map(Some)
        })
    }

    pub(in crate::interp) fn big_string(
        &mut self,
        h: &mut dyn Host,
        v: Value,
        r: u32,
        group: bool,
    ) -> X<StrRef> {
        self.rooted(|e| {
            e.tpush(v)?;
            let bits = e.heap.big(v)?.bits();
            let capacity = bits.div_ceil(r.ilog2() as usize);
            let capacity = capacity + if group { capacity / 3 } else { 0 } + 2;
            e.heap.safepoint()?;
            let mut out = e
                .heap
                .retry(|heap| Ok(BudgetVec::with_capacity(heap.budget(), capacity)?))?;
            let scratch = if bits > 0 && !r.is_power_of_two() {
                Some(e.digits(bits.div_ceil(16))?)
            } else {
                None
            };
            let b = e.heap.big(v)?;
            let mut w = Work {
                host: h,
                fuel: &mut e.fuel,
                countdown: &mut e.countdown,
            };
            if bits == 0 {
                put(&mut out, 0, false)?;
            } else if r.is_power_of_two() {
                let width = r.trailing_zeros() as usize;
                for i in (0..bits).step_by(width) {
                    w.step()?;
                    let window = u32::from(b.word(i / 16)) | (u32::from(b.word(i / 16 + 1)) << 16);
                    put(&mut out, (window >> (i % 16)) & (r - 1), false)?;
                }
            } else {
                let mut d = scratch.ok_or_else(fault)?;
                d.try_extend_from_slice(b.mag).map_err(Termination::from)?;
                let mut scale = r;
                while let Some(p) = scale.checked_mul(r) {
                    scale = p;
                }
                while !d.is_empty() {
                    let mut chunk = div_small(&mut w, &mut d, scale)?;
                    let mut factor = scale;
                    while factor != 1 {
                        w.step()?;
                        put(&mut out, chunk % r, group)?;
                        chunk /= r;
                        if d.is_empty() && chunk == 0 {
                            break;
                        }
                        factor /= r;
                    }
                }
            }
            if b.neg {
                out.try_push(b'-').map_err(Termination::from)?;
            }
            out.reverse();
            Ok(e.heap.alloc_string(StrView::Latin1(&out))?)
        })
    }
}
