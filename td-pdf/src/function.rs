//! PDF functions (ISO 32000-2 §7.10), types 0, 2, 3 and 4, evaluated
//! within the document's budget and the caller's work (DESIGN.md §6.2).

use crate::lex::{Lexer, Token};
use crate::store::{Dict, Object, Value};
use crate::{
    Document, Effort, Error, MAX_CALC_STACK, MAX_CALC_STEPS, MAX_FUNCTION_DEPTH, MAX_NESTING,
};
use td_alloc::{Budget, BudgetVec};
use td_math::f64 as math;

/// Inputs and outputs one function takes and gives: DeviceN's colorant
/// limit (ISO 32000-2 Annex C).
pub(crate) const MAX_COMPONENTS: usize = 32;

/// A function's outputs: the values and how many there are.
pub(crate) struct Outputs {
    pub(crate) values: [f64; MAX_COMPONENTS],
    pub(crate) len: usize,
}

impl Outputs {
    pub(crate) fn as_slice(&self) -> &[f64] {
        self.values.get(..self.len).unwrap_or(&[])
    }
}

/// Where a function reads its document, its storage and its work.
pub(crate) struct Context<'c, 'a> {
    pub(crate) doc: &'c mut Document<'a>,
    pub(crate) budget: &'c Budget,
    pub(crate) limit: usize,
}

impl Context<'_, '_> {
    /// `function` (a dictionary, a stream, or an array of one-output
    /// functions whose outputs are joined) at `inputs`; none if it is not
    /// a function this reader evaluates or does not hold together.
    pub(crate) fn evaluate(
        &mut self,
        function: Value,
        inputs: &[f64],
        depth: usize,
        effort: &mut Effort,
    ) -> Result<Option<Outputs>, Error> {
        if depth >= MAX_FUNCTION_DEPTH || inputs.iter().any(|v| !v.is_finite()) {
            return Ok(None);
        }
        effort.charge(1)?;
        let function = self.doc.resolve(function, effort)?;
        if let Object::Array(parts) = self.doc.object(function) {
            // Sized before any part is evaluated.
            if parts.is_empty() || parts.len() > MAX_COMPONENTS {
                return Ok(None);
            }
            let mut out = Outputs {
                values: [0.0; MAX_COMPONENTS],
                len: 0,
            };
            for part in parts.iter() {
                let Some(one) = self.evaluate(part, inputs, depth + 1, effort)? else {
                    return Ok(None);
                };
                let ([value], Some(slot)) = (one.as_slice(), out.values.get_mut(out.len)) else {
                    return Ok(None);
                };
                *slot = *value;
                out.len += 1;
            }
            return Ok(Some(out));
        }
        let Some(dict) = self.doc.dict(function, effort)? else {
            return Ok(None);
        };
        let Some(domain) = self.pairs(dict, b"Domain", effort)? else {
            return Ok(None);
        };
        if domain.len != inputs.len() {
            return Ok(None);
        }
        // Each input is clipped to its domain.
        let mut x = [0.0; MAX_COMPONENTS];
        for (i, (slot, &input)) in x.iter_mut().zip(inputs).enumerate() {
            let (lo, hi) = domain.pair(i);
            *slot = input.clamp(lo.min(hi), hi.max(lo));
        }
        let x = x.get(..inputs.len()).unwrap_or(&[]);
        // A range that is there must be read whole.
        let range = match self.optional_pairs(dict, b"Range", effort)? {
            Some(range) => range,
            None => return Ok(None),
        };
        let kind = self.doc.get_int(dict, b"FunctionType", effort)?;
        let out = match kind {
            Some(0) => self.sampled(function, dict, x, &domain, range.as_ref(), effort)?,
            Some(2) => self.exponential(dict, x, effort)?,
            Some(3) => self.stitching(dict, x, &domain, depth, effort)?,
            Some(4) => self.calculator(function, x, range.as_ref(), effort)?,
            _ => None,
        };
        let Some(mut out) = out else {
            return Ok(None);
        };
        // A result that is not finite is none, before the range could
        // clip an infinity to its end.
        if out.as_slice().iter().any(|v| !v.is_finite()) {
            return Ok(None);
        }
        // Outputs are clipped to the range, which gives one pair each.
        if let Some(range) = range {
            if range.len != out.len {
                return Ok(None);
            }
            for i in 0..out.len {
                let (lo, hi) = range.pair(i);
                if let Some(v) = out.values.get_mut(i) {
                    *v = v.clamp(lo.min(hi), hi.max(lo));
                }
            }
        }
        if out.as_slice().iter().any(|v| !v.is_finite()) {
            return Ok(None);
        }
        Ok(Some(out))
    }

    /// An array of finite numbers at `key`, read as pairs; none if absent,
    /// odd or past `MAX_COMPONENTS` pairs.
    fn pairs(
        &mut self,
        dict: Dict,
        key: &[u8],
        effort: &mut Effort,
    ) -> Result<Option<Pairs>, Error> {
        Ok(self.optional_pairs(dict, key, effort)?.flatten())
    }

    /// Pairs at `key`: `Some(None)` if absent, `None` if there and not
    /// pairs of finite numbers.
    fn optional_pairs(
        &mut self,
        dict: Dict,
        key: &[u8],
        effort: &mut Effort,
    ) -> Result<Option<Option<Pairs>>, Error> {
        let mut values = [0.0; 2 * MAX_COMPONENTS];
        Ok(match self.optional(dict, key, &mut values, effort)? {
            Some(None) => Some(None),
            Some(Some(count)) if count > 0 && count % 2 == 0 => Some(Some(Pairs {
                values,
                len: count / 2,
            })),
            _ => None,
        })
    }

    /// The finite numbers of the array at `key` into `out`; how many, or
    /// none if absent, not all numbers or more than `out` holds.
    pub(crate) fn numbers(
        &mut self,
        dict: Dict,
        key: &[u8],
        out: &mut [f64],
        effort: &mut Effort,
    ) -> Result<Option<usize>, Error> {
        Ok(self.optional(dict, key, out, effort)?.flatten())
    }

    /// As `numbers`, telling an absent key (`Some(None)`) from one that is
    /// there and not such an array (`None`), which a function refuses
    /// rather than reading as its default.
    fn optional(
        &mut self,
        dict: Dict,
        key: &[u8],
        out: &mut [f64],
        effort: &mut Effort,
    ) -> Result<Option<Option<usize>>, Error> {
        let value = self.doc.get(dict, key, effort)?;
        let array = match self.doc.object(value) {
            Object::Null => return Ok(Some(None)),
            Object::Array(array) => array,
            _ => return Ok(None),
        };
        if array.len() > out.len() {
            return Ok(None);
        }
        effort.charge_len(array.len())?;
        for (slot, item) in out.iter_mut().zip(array.iter()) {
            let item = self.doc.resolve(item, effort)?;
            match self.doc.number(item) {
                Some(v) if v.is_finite() => *slot = v,
                _ => return Ok(None),
            }
        }
        Ok(Some(Some(array.len())))
    }

    /// Type 2: C0 + x^N (C1 - C0), one input.
    fn exponential(
        &mut self,
        dict: Dict,
        x: &[f64],
        effort: &mut Effort,
    ) -> Result<Option<Outputs>, Error> {
        let [x] = x else {
            return Ok(None);
        };
        let Some(n) = self.doc.get_number(dict, b"N", effort)? else {
            return Ok(None);
        };
        let mut c0 = [0.0; MAX_COMPONENTS];
        let mut c1 = [0.0; MAX_COMPONENTS];
        let (Some(len0), Some(len1)) = (
            self.optional(dict, b"C0", &mut c0, effort)?,
            self.optional(dict, b"C1", &mut c1, effort)?,
        ) else {
            return Ok(None);
        };
        // Each defaults to one output, 0 and 1.
        if len1.is_none() {
            c1[0] = 1.0;
        }
        let len = match (len0.unwrap_or(1), len1.unwrap_or(1)) {
            (a, b) if a == b && a > 0 => a,
            _ => return Ok(None),
        };
        let t = math::pow(*x, n);
        if !t.is_finite() {
            return Ok(None);
        }
        let mut out = Outputs {
            values: [0.0; MAX_COMPONENTS],
            len,
        };
        for ((slot, a), b) in out.values.iter_mut().zip(c0).zip(c1).take(len) {
            *slot = lerp(a, b, t);
        }
        Ok(Some(out))
    }

    /// Type 3: the subdomain `x` falls in, by `/Bounds`, mapped by its
    /// `/Encode` pair into its function.
    fn stitching(
        &mut self,
        dict: Dict,
        x: &[f64],
        domain: &Pairs,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<Option<Outputs>, Error> {
        let [x] = x else {
            return Ok(None);
        };
        let functions = self.doc.get(dict, b"Functions", effort)?;
        let Object::Array(functions) = self.doc.object(functions) else {
            return Ok(None);
        };
        let k = functions.len();
        if k == 0 || k > MAX_STITCHED {
            return Ok(None);
        }
        let mut bounds = [0.0; MAX_STITCHED];
        let mut encode = [0.0; 2 * MAX_STITCHED];
        let bounds_len = self.optional(dict, b"Bounds", &mut bounds, effort)?;
        let encode_len = self.optional(dict, b"Encode", &mut encode, effort)?;
        // One function may leave its bounds out; there are k - 1 of them.
        let bounds_len = match bounds_len {
            Some(None) if k == 1 => 0,
            Some(Some(len)) => len,
            _ => return Ok(None),
        };
        if bounds_len != k - 1 || encode_len != Some(Some(2 * k)) {
            return Ok(None);
        }
        let (d0, d1) = domain.pair(0);
        let bounds = bounds.get(..k - 1).unwrap_or(&[]);
        // In order, within the domain (ISO 32000-2 §7.10.4).
        let mut previous = d0;
        for &b in bounds {
            if b < previous || b > d1 {
                return Ok(None);
            }
            previous = b;
        }
        // The subdomain: the first whose upper bound is past x; the last
        // includes the domain's end.
        let index = bounds.iter().position(|&b| *x < b).unwrap_or(k - 1);
        let lo = match index.checked_sub(1) {
            Some(i) => bounds.get(i).copied().unwrap_or(d0),
            None => d0,
        };
        let hi = bounds.get(index).copied().unwrap_or(d1);
        let (e0, e1) = (
            encode.get(2 * index).copied().unwrap_or(0.0),
            encode.get(2 * index + 1).copied().unwrap_or(1.0),
        );
        let t = interpolate(*x, lo, hi, e0, e1);
        if !t.is_finite() {
            return Ok(None);
        }
        let Some(function) = functions.get(index) else {
            return Ok(None);
        };
        self.evaluate(function, &[t], depth + 1, effort)
    }

    /// Type 0: samples in a stream, multilinear between them.
    fn sampled(
        &mut self,
        stream: Value,
        dict: Dict,
        x: &[f64],
        domain: &Pairs,
        range: Option<&Pairs>,
        effort: &mut Effort,
    ) -> Result<Option<Outputs>, Error> {
        let Some(range) = range else {
            return Ok(None);
        };
        let (m, n) = (x.len(), range.len);
        // Each evaluation reads 2^m corners of n samples: more inputs than
        // this are no colour a document draws.
        if m == 0 || m > MAX_SAMPLED_INPUTS {
            return Ok(None);
        }
        let mut size = [0.0; MAX_COMPONENTS];
        if self.numbers(dict, b"Size", &mut size, effort)? != Some(m) {
            return Ok(None);
        }
        let bits = self.doc.get_int(dict, b"BitsPerSample", effort)?;
        let Some(bits) = bits.filter(|b| matches!(b, 1 | 2 | 4 | 8 | 12 | 16 | 24 | 32)) else {
            return Ok(None);
        };
        let bits = bits as usize;
        let mut sizes = [0usize; MAX_SAMPLED_INPUTS];
        let mut count = n;
        for (slot, &s) in sizes.iter_mut().zip(&size).take(m) {
            if s < 1.0 || math::trunc(s) != s || s > f64::from(u32::MAX) {
                return Ok(None);
            }
            *slot = s as usize;
            let Some(c) = count.checked_mul(*slot) else {
                return Ok(None);
            };
            count = c;
        }
        let mut encode = [0.0; 2 * MAX_COMPONENTS];
        let mut decode = [0.0; 2 * MAX_COMPONENTS];
        let encode_len = self.optional(dict, b"Encode", &mut encode, effort)?;
        let decode_len = self.optional(dict, b"Decode", &mut decode, effort)?;
        // Each there must be read whole; absent, each has its default.
        let (Some(encode_len), Some(decode_len)) = (encode_len, decode_len) else {
            return Ok(None);
        };
        if encode_len.is_some_and(|l| l != 2 * m) || decode_len.is_some_and(|l| l != 2 * n) {
            return Ok(None);
        }
        let Some(data) = lenient(self.doc.stream(stream, self.limit, self.budget, effort))? else {
            return Ok(None);
        };
        if data.image.is_some() {
            return Ok(None);
        }
        let data = data.bytes();
        // Every sample the table names is there.
        if count
            .checked_mul(bits)
            .is_none_or(|b| b.div_ceil(8) > data.len())
        {
            return Ok(None);
        }
        // Each input to a position on its sample axis, held to the axis:
        // its whole part and its fraction.
        let mut cell = [0usize; MAX_SAMPLED_INPUTS];
        let mut fraction = [0.0; MAX_SAMPLED_INPUTS];
        for i in 0..m {
            let last = sizes.get(i).copied().unwrap_or(1) - 1;
            let (d0, d1) = domain.pair(i);
            let (e0, e1) = match encode_len {
                Some(_) => (
                    encode.get(2 * i).copied().unwrap_or(0.0),
                    encode.get(2 * i + 1).copied().unwrap_or(0.0),
                ),
                None => (0.0, last as f64),
            };
            let xi = x.get(i).copied().unwrap_or(0.0);
            let e = interpolate(xi, d0, d1, e0, e1);
            if !e.is_finite() {
                return Ok(None);
            }
            let e = e.clamp(0.0, last as f64);
            let whole = (math::floor(e) as usize).min(last);
            if let (Some(c), Some(f)) = (cell.get_mut(i), fraction.get_mut(i)) {
                *c = whole;
                *f = e - whole as f64;
            }
        }
        let corners = 1usize << m;
        effort.charge_len(corners.saturating_mul(n))?;
        let max = ((1u64 << bits) - 1) as f64;
        let mut out = Outputs {
            values: [0.0; MAX_COMPONENTS],
            len: n,
        };
        for corner in 0..corners {
            let mut weight = 1.0;
            let mut offset = 0usize;
            let mut stride = 1usize;
            for i in 0..m {
                let up = corner >> i & 1 == 1;
                let last = sizes.get(i).copied().unwrap_or(1) - 1;
                let c = cell.get(i).copied().unwrap_or(0);
                let f = fraction.get(i).copied().unwrap_or(0.0);
                weight *= if up { f } else { 1.0 - f };
                offset += (if up { (c + 1).min(last) } else { c }) * stride;
                stride *= sizes.get(i).copied().unwrap_or(1);
            }
            if weight == 0.0 {
                continue;
            }
            for j in 0..n {
                let Some(sample) = read_bits(data, (offset * n + j) * bits, bits) else {
                    return Ok(None);
                };
                if let Some(slot) = out.values.get_mut(j) {
                    *slot += weight * sample as f64;
                }
            }
        }
        for j in 0..n {
            let (lo, hi) = match decode_len {
                Some(_) => (
                    decode.get(2 * j).copied().unwrap_or(0.0),
                    decode.get(2 * j + 1).copied().unwrap_or(0.0),
                ),
                None => range.pair(j),
            };
            if let Some(slot) = out.values.get_mut(j) {
                *slot = interpolate(*slot, 0.0, max, lo, hi);
            }
        }
        Ok(Some(out))
    }

    /// Type 4: a PostScript calculator program.
    fn calculator(
        &mut self,
        stream: Value,
        x: &[f64],
        range: Option<&Pairs>,
        effort: &mut Effort,
    ) -> Result<Option<Outputs>, Error> {
        let Some(range) = range else {
            return Ok(None);
        };
        let Some(data) = lenient(self.doc.stream(stream, self.limit, self.budget, effort))? else {
            return Ok(None);
        };
        if data.image.is_some() {
            return Ok(None);
        }
        let mut program = Program::new(self.budget)?;
        if !program.read(data.bytes(), effort)? {
            return Ok(None);
        }
        let mut machine = Machine {
            stack: [Calc::Bool(false); MAX_CALC_STACK],
            len: 0,
            steps: 0,
        };
        for &v in x {
            if !machine.put(Calc::Real(v)) {
                return Ok(None);
            }
        }
        let Some(body) = program.body() else {
            return Ok(None);
        };
        if !machine.run(&program, body, 0, effort)? {
            return Ok(None);
        }
        if machine.len < range.len {
            return Ok(None);
        }
        let mut out = Outputs {
            values: [0.0; MAX_COMPONENTS],
            len: range.len,
        };
        let first = machine.len - range.len;
        for (slot, value) in out
            .values
            .iter_mut()
            .zip(machine.stack.get(first..machine.len).unwrap_or(&[]))
        {
            *slot = match *value {
                Calc::Int(i) => i as f64,
                Calc::Real(r) => r,
                Calc::Bool(_) | Calc::Proc(..) => return Ok(None),
            };
        }
        Ok(Some(out))
    }
}

/// Pairs of numbers: a domain, a range, an encoding.
pub(crate) struct Pairs {
    values: [f64; 2 * MAX_COMPONENTS],
    len: usize,
}

impl Pairs {
    fn pair(&self, i: usize) -> (f64, f64) {
        (
            self.values.get(2 * i).copied().unwrap_or(0.0),
            self.values.get(2 * i + 1).copied().unwrap_or(0.0),
        )
    }
}

/// Inputs a sampled function takes: its corners are 2 to this.
const MAX_SAMPLED_INPUTS: usize = 8;

/// Functions a type 3 function stitches: a shading's stops.
const MAX_STITCHED: usize = 256;

/// ISO 32000-2's Interpolate: x from [x0, x1] onto [y0, y1]. A span
/// past what binary64 holds is halved first, so a result within it is
/// found rather than lost to an overflowed difference.
pub(crate) fn interpolate(x: f64, x0: f64, x1: f64, y0: f64, y1: f64) -> f64 {
    if x1 == x0 {
        return y0;
    }
    let t = if (x1 - x0).is_finite() && (x - x0).is_finite() {
        (x - x0) / (x1 - x0)
    } else {
        (x * 0.5 - x0 * 0.5) / (x1 * 0.5 - x0 * 0.5)
    };
    lerp(y0, y1, t)
}

/// y0 + t (y1 - y0), or as weights where that step overflows: a span
/// past binary64, or a step past it when `t` reaches beyond 0..1, as a
/// type 2 function's power may.
fn lerp(y0: f64, y1: f64, t: f64) -> f64 {
    let step = t * (y1 - y0);
    if step.is_finite() {
        y0 + step
    } else {
        (1.0 - t) * y0 + t * y1
    }
}

/// `bits` bits from bit `at`, most significant first; none past the data.
pub(crate) fn read_bits(data: &[u8], at: usize, bits: usize) -> Option<u64> {
    let mut value = 0u64;
    for k in at..at.checked_add(bits)? {
        let byte = data.get(k / 8)?;
        value = value << 1 | u64::from(byte >> (7 - k % 8) & 1);
    }
    Some(value)
}

/// One value on the calculator's stack: a procedure only between its
/// braces and the `if` or `ifelse` that takes it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Calc {
    Int(i64),
    Real(f64),
    Bool(bool),
    /// The tokens between a procedure's braces.
    Proc(usize, usize),
}

impl Calc {
    fn real(self) -> Option<f64> {
        match self {
            Calc::Int(i) => Some(i as f64),
            Calc::Real(r) => Some(r),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Piece<'a> {
    Value(Calc),
    /// A `{`, and the index of the `}` that closes it.
    Open(usize),
    Close,
    Operator(&'a [u8]),
}

/// A calculator program, its braces matched.
struct Program<'a> {
    pieces: BudgetVec<Piece<'a>>,
}

impl<'a> Program<'a> {
    fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Program {
            pieces: BudgetVec::new(budget)?,
        })
    }

    /// Reads the program; false if it is not one procedure whose braces
    /// match, nested within `MAX_NESTING`.
    fn read(&mut self, bytes: &'a [u8], effort: &mut Effort) -> Result<bool, Error> {
        let mut lexer = Lexer::new(bytes, 0);
        let mut open = [0usize; MAX_NESTING];
        let mut depth = 0usize;
        loop {
            let piece = match lexer.next(effort)? {
                Token::Eof => break,
                Token::Int(i) => Piece::Value(Calc::Int(i)),
                Token::Real(r) => Piece::Value(Calc::Real(r)),
                Token::Keyword(b"true") => Piece::Value(Calc::Bool(true)),
                Token::Keyword(b"false") => Piece::Value(Calc::Bool(false)),
                // A real with an exponent, which PostScript writes and the
                // PDF lexer does not read as a number.
                Token::Keyword(word) => match exponent_real(word) {
                    Some(r) => Piece::Value(Calc::Real(r)),
                    None => Piece::Operator(word),
                },
                Token::BraceOpen => {
                    let Some(slot) = open.get_mut(depth) else {
                        return Ok(false);
                    };
                    *slot = self.pieces.len();
                    depth += 1;
                    Piece::Open(0)
                }
                Token::BraceClose => {
                    let Some(inner) = depth.checked_sub(1) else {
                        return Ok(false);
                    };
                    depth = inner;
                    let close = self.pieces.len();
                    if let Some(Piece::Open(end)) =
                        open.get(inner).and_then(|&at| self.pieces.get_mut(at))
                    {
                        *end = close;
                    }
                    Piece::Close
                }
                _ => return Ok(false),
            };
            // Nothing outside the outer procedure.
            if depth == 0 && !matches!(piece, Piece::Close) {
                return Ok(false);
            }
            self.pieces.try_push(piece)?;
        }
        Ok(depth == 0
            && matches!(self.pieces.first(), Some(Piece::Open(_)))
            && matches!(self.pieces.last(), Some(Piece::Close)))
    }

    /// The outer procedure's pieces, between its braces.
    fn body(&self) -> Option<(usize, usize)> {
        match self.pieces.first()? {
            Piece::Open(end) if *end + 1 == self.pieces.len() => Some((1, *end)),
            _ => None,
        }
    }
}

struct Machine {
    stack: [Calc; MAX_CALC_STACK],
    len: usize,
    steps: usize,
}

impl Machine {
    fn put(&mut self, value: Calc) -> bool {
        match self.stack.get_mut(self.len) {
            Some(slot) => {
                *slot = value;
                self.len += 1;
                true
            }
            None => false,
        }
    }

    fn pop(&mut self) -> Option<Calc> {
        self.len = self.len.checked_sub(1)?;
        self.stack.get(self.len).copied()
    }

    fn pop_real(&mut self) -> Option<f64> {
        self.pop()?.real()
    }

    fn pop_int(&mut self) -> Option<i64> {
        match self.pop()? {
            Calc::Int(i) => Some(i),
            _ => None,
        }
    }

    /// Runs the pieces `start..end`; false at an error of the program's
    /// (a stack underflow or overflow, a wrong operand, a domain error),
    /// or past `MAX_CALC_STEPS`.
    fn run(
        &mut self,
        program: &Program<'_>,
        (start, end): (usize, usize),
        depth: usize,
        effort: &mut Effort,
    ) -> Result<bool, Error> {
        if depth > MAX_NESTING {
            return Ok(false);
        }
        let mut i = start;
        while i < end {
            self.steps += 1;
            if self.steps > MAX_CALC_STEPS {
                return Ok(false);
            }
            effort.charge(1)?;
            let ok = match program.pieces.get(i).copied() {
                Some(Piece::Value(v)) => self.put(v),
                Some(Piece::Open(close)) => {
                    let pushed = self.put(Calc::Proc(i + 1, close));
                    i = close;
                    pushed
                }
                Some(Piece::Operator(b"if")) => match (self.pop(), self.pop()) {
                    (Some(Calc::Proc(a, b)), Some(Calc::Bool(c))) => {
                        !c || self.run(program, (a, b), depth + 1, effort)?
                    }
                    _ => false,
                },
                Some(Piece::Operator(b"ifelse")) => match (self.pop(), self.pop(), self.pop()) {
                    (Some(Calc::Proc(a2, b2)), Some(Calc::Proc(a1, b1)), Some(Calc::Bool(c))) => {
                        let (a, b) = if c { (a1, b1) } else { (a2, b2) };
                        self.run(program, (a, b), depth + 1, effort)?
                    }
                    _ => false,
                },
                Some(Piece::Operator(word)) => self.operator(word).is_some(),
                Some(Piece::Close) | None => false,
            };
            if !ok {
                return Ok(false);
            }
            i += 1;
        }
        Ok(true)
    }

    /// One operator of ISO 32000-2 §7.10.5 other than `if` and `ifelse`.
    fn operator(&mut self, word: &[u8]) -> Option<()> {
        let value = match word {
            b"add" | b"sub" | b"mul" => {
                let (b, a) = (self.pop()?, self.pop()?);
                match (a, b) {
                    (Calc::Int(x), Calc::Int(y)) => {
                        let exact = match word {
                            b"add" => x.checked_add(y),
                            b"sub" => x.checked_sub(y),
                            _ => x.checked_mul(y),
                        };
                        match exact {
                            Some(v) => Calc::Int(v),
                            None => Calc::Real(arith(word, x as f64, y as f64)),
                        }
                    }
                    _ => Calc::Real(arith(word, a.real()?, b.real()?)),
                }
            }
            b"div" => {
                let (b, a) = (self.pop_real()?, self.pop_real()?);
                if b == 0.0 {
                    return None;
                }
                Calc::Real(a / b)
            }
            b"idiv" | b"mod" => {
                let (b, a) = (self.pop_int()?, self.pop_int()?);
                Calc::Int(if word == b"idiv" {
                    a.checked_div(b)?
                } else {
                    a.checked_rem(b)?
                })
            }
            b"abs" | b"neg" => match self.pop()? {
                Calc::Int(i) => match if word == b"abs" {
                    i.checked_abs()
                } else {
                    i.checked_neg()
                } {
                    Some(v) => Calc::Int(v),
                    None => Calc::Real(-(i as f64)),
                },
                Calc::Real(r) => Calc::Real(if word == b"abs" { r.abs() } else { -r }),
                _ => return None,
            },
            b"ceiling" | b"floor" | b"round" | b"truncate" => match self.pop()? {
                Calc::Int(i) => Calc::Int(i),
                Calc::Real(r) => Calc::Real(match word {
                    b"ceiling" => math::ceil(r),
                    b"floor" => math::floor(r),
                    // PostScript rounds a half up.
                    b"round" => {
                        // Half up, without the sum that could round twice.
                        let whole = math::floor(r);
                        if r - whole >= 0.5 {
                            whole + 1.0
                        } else {
                            whole
                        }
                    }
                    _ => math::trunc(r),
                }),
                _ => return None,
            },
            b"cvi" => match self.pop()? {
                Calc::Int(i) => Calc::Int(i),
                Calc::Real(r) => {
                    let r = math::trunc(r);
                    // Within i64, whose ends are exact in binary64.
                    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&r) {
                        return None;
                    }
                    Calc::Int(r as i64)
                }
                _ => return None,
            },
            b"cvr" => Calc::Real(self.pop_real()?),
            b"sqrt" => {
                let r = self.pop_real()?;
                if r < 0.0 {
                    return None;
                }
                Calc::Real(math::sqrt(r))
            }
            b"sin" | b"cos" => {
                let (s, c) = math::sin_cos(self.pop_real()?.to_radians());
                Calc::Real(if word == b"sin" { s } else { c })
            }
            b"atan" => {
                // `num den atan`: degrees from 0 up to 360.
                let (den, num) = (self.pop_real()?, self.pop_real()?);
                if num == 0.0 && den == 0.0 {
                    return None;
                }
                let degrees = math::atan2(num, den).to_degrees();
                let degrees = if degrees < 0.0 {
                    degrees + 360.0
                } else {
                    degrees
                };
                // A tiny negative angle plus 360 rounds to 360: it is 0.
                Calc::Real(if degrees >= 360.0 { 0.0 } else { degrees })
            }
            b"exp" => {
                let (exponent, base) = (self.pop_real()?, self.pop_real()?);
                Calc::Real(math::pow(base, exponent))
            }
            b"ln" | b"log" => {
                let r = self.pop_real()?;
                if r <= 0.0 {
                    return None;
                }
                Calc::Real(if word == b"ln" {
                    math::ln(r)
                } else {
                    math::log10(r)
                })
            }
            b"and" | b"or" | b"xor" => match (self.pop()?, self.pop()?) {
                (Calc::Bool(b), Calc::Bool(a)) => Calc::Bool(match word {
                    b"and" => a & b,
                    b"or" => a | b,
                    _ => a ^ b,
                }),
                (Calc::Int(b), Calc::Int(a)) => Calc::Int(match word {
                    b"and" => a & b,
                    b"or" => a | b,
                    _ => a ^ b,
                }),
                _ => return None,
            },
            b"not" => match self.pop()? {
                Calc::Bool(b) => Calc::Bool(!b),
                Calc::Int(i) => Calc::Int(!i),
                _ => return None,
            },
            b"bitshift" => {
                let (shift, value) = (self.pop_int()?, self.pop_int()?);
                let amount = u32::try_from(shift.unsigned_abs()).ok().filter(|&s| s < 64);
                Calc::Int(match (amount, shift >= 0) {
                    (Some(s), true) => value << s,
                    // Zeros into the vacated bits, as PostScript shifts.
                    (Some(s), false) => ((value as u64) >> s) as i64,
                    (None, _) => 0,
                })
            }
            b"eq" | b"ne" => {
                let (b, a) = (self.pop()?, self.pop()?);
                let equal = match (a, b) {
                    (Calc::Bool(x), Calc::Bool(y)) => x == y,
                    (Calc::Int(x), Calc::Int(y)) => x == y,
                    (Calc::Bool(_), Calc::Int(_) | Calc::Real(_))
                    | (Calc::Int(_) | Calc::Real(_), Calc::Bool(_)) => false,
                    _ => a.real()? == b.real()?,
                };
                Calc::Bool(equal == (word == b"eq"))
            }
            b"ge" | b"gt" | b"le" | b"lt" => {
                let (b, a) = (self.pop()?, self.pop()?);
                // Integers compared as integers, past 2^53 too.
                let order = match (a, b) {
                    (Calc::Int(x), Calc::Int(y)) => x.cmp(&y),
                    _ => a.real()?.partial_cmp(&b.real()?)?,
                };
                Calc::Bool(match word {
                    b"ge" => order.is_ge(),
                    b"gt" => order.is_gt(),
                    b"le" => order.is_le(),
                    _ => order.is_lt(),
                })
            }
            b"dup" => {
                let top = self.pop()?;
                self.put(top).then_some(())?;
                top
            }
            b"pop" => {
                self.pop()?;
                return Some(());
            }
            b"exch" => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.put(b).then_some(())?;
                a
            }
            b"copy" => {
                let n = usize::try_from(self.pop_int()?).ok()?;
                let from = self.len.checked_sub(n)?;
                for k in from..from + n {
                    let v = self.stack.get(k).copied()?;
                    self.put(v).then_some(())?;
                }
                return Some(());
            }
            b"index" => {
                let n = usize::try_from(self.pop_int()?).ok()?;
                let at = self.len.checked_sub(1)?.checked_sub(n)?;
                self.stack.get(at).copied()?
            }
            b"roll" => {
                let (j, n) = (self.pop_int()?, self.pop_int()?);
                let n = usize::try_from(n).ok()?;
                let from = self.len.checked_sub(n)?;
                if n > 0 {
                    let by = usize::try_from(j.rem_euclid(n as i64)).ok()?;
                    self.stack.get_mut(from..self.len)?.rotate_right(by);
                }
                return Some(());
            }
            _ => return None,
        };
        if let Calc::Real(r) = value {
            if !r.is_finite() {
                return None;
            }
        }
        self.put(value).then_some(())
    }
}

fn arith(word: &[u8], a: f64, b: f64) -> f64 {
    match word {
        b"add" => a + b,
        b"sub" => a - b,
        _ => a * b,
    }
}

/// A PostScript real with an exponent (`1e-5`, `2.5E3`): digits, a
/// point, signs and one exponent mark only, so no word that names an
/// operator, nor `inf` or `nan`, reads as one.
fn exponent_real(word: &[u8]) -> Option<f64> {
    let allowed = word
        .iter()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-' | b'e' | b'E'));
    let marks = word.iter().filter(|b| matches!(b, b'e' | b'E')).count();
    if !allowed || marks != 1 || !word.iter().any(u8::is_ascii_digit) {
        return None;
    }
    core::str::from_utf8(word)
        .ok()?
        .parse::<f64>()
        .ok()
        .filter(|r| r.is_finite())
}

/// A read of something a page draws, its document's faults made none:
/// only the caller's bounds and an encrypted document stop the page.
pub(crate) fn lenient<T>(read: Result<Option<T>, Error>) -> Result<Option<T>, Error> {
    match read {
        Err(error) if !error.stops() => Ok(None),
        other => other,
    }
}
