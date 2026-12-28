//! Embedded Adobe Type 1 Font Format, chapters 7 and 8. Read only
//! literal tables. Translate their outlines to a name-keyed CFF so
//! mapping, display lists and painting all keep one cubic path.
use crate::{Decoded, Effort, Error};
use td_alloc::{Budget, BudgetVec};

type Bytes = BudgetVec<u8>;
const BAD: Error = Error::Syntax;
const MAX_GLYPHS: usize = 4096;
const MAX_SUBRS: usize = 8192;
const MAX_PROGRAM: usize = 16 << 20;
const MAX_STEPS: usize = 65536;

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], Error> {
    let (bytes, rest) = input.split_at_checked(n).ok_or(BAD)?;
    *input = rest;
    Ok(bytes)
}

fn byte(input: &mut &[u8]) -> Result<u8, Error> {
    take(input, 1)?.first().copied().ok_or(BAD)
}

fn token<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Error> {
    loop {
        while input.first().is_some_and(u8::is_ascii_whitespace) {
            byte(input)?;
        }
        if !input.starts_with(b"%") {
            break;
        }
        while !matches!(byte(input)?, b'\n' | b'\r') {}
    }
    if input.starts_with(b"(") {
        byte(input)?;
        let mut depth = 1usize;
        while depth != 0 {
            match byte(input)? {
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'\\' => {
                    byte(input)?;
                }
                _ => {}
            }
        }
        return Ok(b"()");
    }
    let mut n = 0;
    for &b in input.iter() {
        if b.is_ascii_whitespace() || (b == b'/' && n > 0) {
            break;
        }
        if b"[]{}()".contains(&b) {
            if n == 0 {
                n = 1;
            }
            break;
        }
        n += 1;
    }
    if n == 0 {
        return Err(BAD);
    }
    take(input, n)
}

fn number(input: &mut &[u8]) -> Result<usize, Error> {
    let word = token(input)?;
    core::str::from_utf8(word)
        .map_err(|_| BAD)?
        .parse()
        .map_err(|_| BAD)
}

// The format's fixed eexec and CharString transforms. Never evaluate
// the PostScript that surrounds the dictionaries.
fn decode_byte(raw: u8, r: &mut u16) -> u8 {
    let decoded = raw ^ (*r >> 8) as u8;
    *r = r
        .wrapping_add(u16::from(raw))
        .wrapping_mul(52845)
        .wrapping_add(22719);
    decoded
}

fn private(data: &[u8], budget: &Budget) -> Result<Bytes, Error> {
    let mut data = data;
    while data.first().is_some_and(u8::is_ascii_whitespace) {
        byte(&mut data)?;
    }
    let mut plain = td_alloc::BudgetVec::with_capacity(budget, data.len())?;
    let first = data.first_chunk::<4>().ok_or(BAD)?;
    if first.iter().all(u8::is_ascii_hexdigit) {
        let mut high = None;
        for b in data.iter().copied().filter(|b| !b.is_ascii_whitespace()) {
            let v = char::from(b).to_digit(16).ok_or(BAD)? as u8;
            if let Some(h) = high.take() {
                plain.try_push(h | v)?;
            } else {
                high = Some(v << 4);
            }
        }
        if high.is_some() {
            return Err(BAD);
        }
    } else {
        plain.try_extend_from_slice(data)?;
    }
    let mut r = 55665;
    for b in plain.iter_mut() {
        *b = decode_byte(*b, &mut r);
    }
    Ok(plain)
}

fn code<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Error> {
    let size = number(input)?;
    if !matches!(token(input)?, b"RD" | b"-|") || !byte(input)?.is_ascii_whitespace() {
        return Err(BAD);
    }
    take(input, size)
}

struct Program<'a> {
    subrs: BudgetVec<&'a [u8]>,
    glyphs: BudgetVec<(&'a [u8], &'a [u8])>,
    skip: Option<usize>,
}

fn read<'a>(mut input: &'a [u8], budget: &Budget) -> Result<Program<'a>, Error> {
    let mut subrs = BudgetVec::new(budget)?;
    let mut skip = Some(4);
    let mut in_subrs = false;
    loop {
        match token(&mut input)? {
            b"/lenIV" => {
                let n = token(&mut input)?;
                skip = if n == b"-1" {
                    None
                } else {
                    Some(
                        core::str::from_utf8(n)
                            .map_err(|_| BAD)?
                            .parse()
                            .map_err(|_| BAD)?,
                    )
                };
            }
            b"/Subrs" => {
                let count = number(&mut input)?;
                if !subrs.is_empty() || count > MAX_SUBRS || token(&mut input)? != b"array" {
                    return Err(BAD);
                }
                in_subrs = true;
                subrs = BudgetVec::filled(budget, count, b"".as_slice())?;
            }
            b"dup"
                if in_subrs && {
                    let mut peek = input;
                    number(&mut peek).is_ok()
                } =>
            {
                let i = number(&mut input)?;
                *subrs.get_mut(i).ok_or(BAD)? = code(&mut input)?;
            }
            b"/CharStrings" => break,
            b"ND" | b"|-" | b"def" => in_subrs = false,
            word if word.starts_with(b"/") => in_subrs = false,
            _ => {}
        }
    }
    let count = number(&mut input)?;
    if count > MAX_GLYPHS + 1 {
        return Err(BAD);
    }
    while token(&mut input)? != b"begin" {}
    let mut glyphs = BudgetVec::new(budget)?;
    glyphs.try_push((b".notdef".as_slice(), b"".as_slice()))?;
    loop {
        let t = token(&mut input)?;
        if t == b"end" {
            break;
        }
        if let Some(name) = t.strip_prefix(b"/") {
            if name.len() > 127 || (name != b".notdef" && glyphs.len() > MAX_GLYPHS) {
                return Err(BAD);
            }
            let body = code(&mut input)?;
            if name == b".notdef" {
                *glyphs.first_mut().ok_or(BAD)? = (name, body);
            } else {
                glyphs.try_push((name, body))?;
            }
        }
    }
    if glyphs.len() < 2 {
        return Err(BAD);
    }
    Ok(Program {
        subrs,
        glyphs,
        skip,
    })
}

struct Run<'a> {
    args: [f64; 24],
    used: usize,
    origin: (f64, f64),
    steps: usize,
    out: &'a mut Bytes,
}

impl Run<'_> {
    fn operand(&mut self, n: f64) -> Result<(), Error> {
        *self.args.get_mut(self.used).ok_or(BAD)? = n;
        self.used += 1;
        Ok(())
    }

    fn pop(&mut self) -> Result<f64, Error> {
        self.used = self.used.checked_sub(1).ok_or(BAD)?;
        self.args.get(self.used).copied().ok_or(BAD)
    }

    fn emit(&mut self, n: f64) -> Result<(), Error> {
        if !(-32768.0..32768.0).contains(&n) {
            return Err(BAD);
        }
        if (n as i16) as f64 == n {
            self.out.try_push(28)?;
            self.out.try_extend_from_slice(&(n as i16).to_be_bytes())?;
        } else {
            self.out.try_push(255)?;
            self.out
                .try_extend_from_slice(&((n * 65536.0) as i32).to_be_bytes())?;
        }
        Ok(())
    }

    fn path(&mut self, op: u8) -> Result<(), Error> {
        if matches!(op, 4 | 21 | 22) {
            let (dx, dy) = match (op, self.args.get(..self.used).ok_or(BAD)?) {
                (4, [y]) => (0., *y),
                (21, [x, y]) => (*x, *y),
                (22, [x]) => (*x, 0.),
                _ => return Err(BAD),
            };
            self.emit(dx + self.origin.0)?;
            self.emit(dy + self.origin.1)?;
            self.origin = (0., 0.);
            self.out.try_push(21)?;
        } else {
            for i in 0..self.used {
                self.emit(*self.args.get(i).ok_or(BAD)?)?;
            }
            self.out.try_push(op)?;
        }
        self.used = 0;
        Ok(())
    }

    fn run(
        &mut self,
        program: &Program<'_>,
        raw: &[u8],
        depth: usize,
        effort: &mut Effort,
    ) -> Result<bool, Error> {
        if depth > 10 || raw.len() > self.steps {
            return Err(BAD);
        }
        self.steps -= raw.len();
        effort.charge_len(raw.len())?;
        let mut r = 4330;
        let mut data = raw;
        let mut next = || {
            let b = byte(&mut data)?;
            Ok::<_, Error>(if program.skip.is_some() {
                decode_byte(b, &mut r)
            } else {
                b
            })
        };
        if let Some(skip) = program.skip {
            for _ in 0..skip {
                next()?;
            }
        }
        loop {
            if self.out.len() >= MAX_PROGRAM {
                return Err(BAD);
            }
            let b = next()?;
            match b {
                32..=246 => self.operand(f64::from(b) - 139.)?,
                247..=250 => self.operand(f64::from(b - 247) * 256. + f64::from(next()?) + 108.)?,
                251..=254 => {
                    self.operand(-f64::from(b - 251) * 256. - f64::from(next()?) - 108.)?
                }
                255 => self.operand(f64::from(i32::from_be_bytes([
                    next()?,
                    next()?,
                    next()?,
                    next()?,
                ])))?,
                1 | 3 | 9 => self.used = 0,
                4..=8 | 21 | 22 | 30 | 31 => self.path(b)?,
                10 => {
                    let n = self.pop()?;
                    if n != (n as usize) as f64 {
                        return Err(BAD);
                    }
                    let sub = program.subrs.get(n as usize).ok_or(BAD)?;
                    if self.run(program, sub, depth + 1, effort)? {
                        return Ok(true);
                    }
                }
                11 => return Ok(false),
                13 => {
                    self.pop()?;
                    self.origin = (self.pop()?, 0.);
                }
                14 => {
                    self.out.try_push(14)?;
                    return Ok(true);
                }
                12 => match next()? {
                    0..=2 => self.used = 0,
                    7 => {
                        self.pop()?;
                        self.pop()?;
                        let y = self.pop()?;
                        self.origin = (self.pop()?, y);
                    }
                    12 => {
                        let d = self.pop()?;
                        let n = self.pop()?;
                        self.operand(n / d)?;
                    }
                    // OtherSubr 3 selects a replacement hint set. Its
                    // result is the index already on the stack.
                    16 if self.pop()? == 3.
                        && self.pop()? == 1.
                        && next()? == 12
                        && next()? == 17 => {}
                    _ => return Err(BAD),
                },
                _ => return Err(BAD),
            }
        }
    }
}

// Reserve a CFF INDEX's 1-based offset table. Its base is one
// byte before the start of the items.
fn index(out: &mut Bytes, n: usize) -> Result<usize, Error> {
    out.try_extend_from_slice(&(n as u16).to_be_bytes())?;
    out.try_push(4)?;
    let at = out.len();
    for _ in 0..=n {
        out.try_extend_from_slice(&[0; 4])?;
    }
    Ok(at)
}

fn offset(out: &mut Bytes, at: usize, base: usize) -> Result<(), Error> {
    let value = (out.len() - base) as u32;
    out.get_mut(at..at + 4)
        .ok_or(BAD)?
        .copy_from_slice(&value.to_be_bytes());
    Ok(())
}

fn encoding(
    mut header: &[u8],
    program: &mut Program<'_>,
    effort: &mut Effort,
) -> Result<Option<[u16; 256]>, Error> {
    while token(&mut header)? != b"/Encoding" {}
    match token(&mut header)? {
        b"StandardEncoding" => return Ok(None),
        b"256" if token(&mut header)? == b"array" => {}
        _ => return Err(BAD),
    }
    let mut codes = [0u16; 256];
    loop {
        match token(&mut header)? {
            b"def" | b"eexec" => break,
            b"dup" => {
                let n = number(&mut header)?;
                let name = token(&mut header)?.strip_prefix(b"/").ok_or(BAD)?;
                effort.charge_len(program.glyphs.len())?;
                if let Some(i) = program
                    .glyphs
                    .iter()
                    .position(|&(s, _)| s == name)
                    .filter(|&i| i > 0)
                {
                    *codes.get_mut(n).ok_or(BAD)? = 390 + i as u16;
                }
            }
            _ => {}
        }
    }
    if codes.iter().all(|sid| *sid == 0) {
        return Err(BAD);
    }
    // Format 0 can name glyph 1 directly. If all codes are mapped
    // ensure one uses that slot so at most 255 supplements remain.
    if !codes.contains(&0) && !codes.contains(&391) {
        let sid = *codes.first().ok_or(BAD)?;
        let (first, rest) = program.glyphs.split_at_mut_checked(2).ok_or(BAD)?;
        let mapped = rest.get_mut(usize::from(sid) - 392).ok_or(BAD)?;
        core::mem::swap(first.last_mut().ok_or(BAD)?, mapped);
        for value in &mut codes {
            if *value == sid {
                *value = 391;
            }
        }
    }
    Ok(Some(codes))
}

fn write_encoding(out: &mut Bytes, mut codes: [u16; 256]) -> Result<(), Error> {
    if let Some((i, sid)) = codes.iter_mut().enumerate().find(|(_, sid)| **sid == 391) {
        out.try_extend_from_slice(&[128, 1, i as u8])?;
        *sid = 0;
    } else {
        out.try_extend_from_slice(&[128, 0])?;
    }
    out.try_push(u8::try_from(codes.iter().filter(|&&sid| sid != 0).count()).map_err(|_| BAD)?)?;
    for (i, sid) in codes.into_iter().enumerate().filter(|(_, s)| *s != 0) {
        out.try_push(i as u8)?;
        out.try_extend_from_slice(&sid.to_be_bytes())?;
    }
    Ok(())
}

fn cff(
    program: &mut Program<'_>,
    header: &[u8],
    budget: &Budget,
    effort: &mut Effort,
) -> Result<Bytes, Error> {
    let codes = encoding(header, program, effort)?;
    let mut out = Bytes::new(budget)?;
    // Header, Name INDEX and fixed-size Top DICT (charset, Encoding,
    // CharStrings). Its absolute offsets can then be filled in place.
    out.try_extend_from_slice(&[1, 0, 4, 4, 0, 1, 1, 1, 2, b'F', 0, 1, 1, 1, 19])?;
    let top = out.len();
    for operator in [15, 16, 17] {
        out.try_extend_from_slice(&[29, 0, 0, 0, 0, operator])?;
    }
    let count = program.glyphs.len();
    let strings = index(&mut out, count - 1)?;
    let start = out.len() - 1;
    for (i, &(name, _)) in program.glyphs.iter().skip(1).enumerate() {
        offset(&mut out, strings + i * 4, start)?;
        out.try_extend_from_slice(name)?;
    }
    offset(&mut out, strings + (count - 1) * 4, start)?;
    out.try_extend_from_slice(&[0, 0])?; // no global subroutines
    offset(&mut out, top + 1, 0)?;
    out.try_push(0)?;
    for i in 1..count {
        out.try_extend_from_slice(&(390 + i as u16).to_be_bytes())?;
    }
    let start = out.len();
    if let Some(codes) = codes {
        write_encoding(&mut out, codes)?;
        out.get_mut(top + 7..top + 11)
            .ok_or(BAD)?
            .copy_from_slice(&(start as u32).to_be_bytes());
    }
    offset(&mut out, top + 13, 0)?;
    let chars = index(&mut out, count)?;
    let start = out.len() - 1;
    for (i, &(_, code)) in program.glyphs.iter().enumerate() {
        offset(&mut out, chars + i * 4, start)?;
        if i == 0 && code.is_empty() {
            out.try_push(14)?;
            continue;
        }
        let mut run = Run {
            args: [0.; 24],
            used: 0,
            origin: (0., 0.),
            steps: MAX_STEPS,
            out: &mut out,
        };
        if !run.run(program, code, 0, effort)? {
            return Err(BAD);
        }
    }
    offset(&mut out, chars + count * 4, start)?;
    Ok(out)
}

pub(crate) fn convert(
    input: &[u8],
    first: i64,
    second: i64,
    budget: &Budget,
    effort: &mut Effort,
) -> Result<Option<Decoded<'static>>, Error> {
    if input.len() > MAX_PROGRAM {
        return Err(BAD);
    }
    let (header, body) = input
        .split_at_checked(usize::try_from(first).map_err(|_| BAD)?)
        .ok_or(BAD)?;
    let body = body
        .get(..usize::try_from(second).map_err(|_| BAD)?)
        .ok_or(BAD)?;
    effort.charge_len(input.len())?;
    // CFF's default matrix is the usual Type 1 matrix. A different
    // one must not be discarded when converting the outlines.
    let mut check = header;
    let mut matrix = false;
    while let Ok(word) = token(&mut check) {
        if word == b"/FontMatrix" {
            matrix = true;
            if token(&mut check)? != b"[" {
                return Err(BAD);
            }
            for expected in [0.001, 0., 0., 0.001, 0., 0.] {
                let scalar = core::str::from_utf8(token(&mut check)?)
                    .map_err(|_| BAD)?
                    .parse::<f64>()
                    .map_err(|_| BAD)?;
                if scalar != expected {
                    return Err(BAD);
                }
            }
            if token(&mut check)? != b"]" {
                return Err(BAD);
            }
        }
    }
    if !matrix {
        return Err(BAD);
    }
    let plain = private(body, budget)?;
    let mut program = read(plain.get(4..).ok_or(BAD)?, budget)?;
    let bytes = cff(&mut program, header, budget, effort)?;
    Ok(Some(Decoded::budgeted(bytes)))
}
