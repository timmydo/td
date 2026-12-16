//! §22.2.1 ClassSetExpression. Postfix tests keep nested classes off
//! the native stack. String candidates are tried longest first.
use super::*;
use compile::Parser;

#[derive(Clone, Copy)]
pub(super) enum Test {
    Range(u32, u32),
    Space,
    Word,
    Digit,
    Property(Property, bool),
    String(Span),
    Not,
    Union,
    Intersect,
    Subtract,
    Empty,
}
#[derive(Clone, Copy)]
pub(super) enum Property {
    Any,
    Ascii,
    Hex,
    WhiteSpace,
    IdStart,
    IdContinue,
    Cased,
    Ignorable,
    Separator,
}
impl Property {
    fn parse(name: &[u8]) -> R<Self> {
        Ok(match name {
            b"Any" => Self::Any,
            b"ASCII" => Self::Ascii,
            b"ASCII_Hex_Digit" | b"AHex" => Self::Hex,
            b"White_Space" | b"WSpace" | b"space" => Self::WhiteSpace,
            b"ID_Start" | b"IDS" => Self::IdStart,
            b"ID_Continue" | b"IDC" => Self::IdContinue,
            b"Cased" => Self::Cased,
            b"Case_Ignorable" | b"CI" => Self::Ignorable,
            b"Zs" | b"Space_Separator" | b"gc=Zs" | b"General_Category=Space_Separator" => {
                Self::Separator
            }
            _ => return Err(Error::Syntax),
        })
    }
    fn accepts(self, c: u32) -> bool {
        if matches!(self, Self::Any) {
            return true;
        }
        let Some(c) = char::from_u32(c) else {
            return false;
        };
        match self {
            Self::Any => true,
            Self::Ascii => c.is_ascii(),
            Self::Hex => c.is_ascii_hexdigit(),
            Self::WhiteSpace => td_unicode::is_white_space(c),
            Self::IdStart => td_unicode::is_id_start(c),
            Self::IdContinue => td_unicode::is_id_continue(c),
            Self::Cased => td_unicode::is_cased(c),
            Self::Ignorable => td_unicode::is_case_ignorable(c),
            Self::Separator => td_unicode::is_space_separator(c),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Join {
    Union,
    Intersect,
    Subtract,
}
#[derive(Default)]
struct Set {
    neg: bool,
    has: bool,
    join: Option<Join>,
    range: bool,
    strings: bool,
}
impl Set {
    fn finish_operand(&mut self, strings: bool, p: &mut Program) -> R<()> {
        if self.has {
            let test = match self.join.ok_or(Error::InvalidState)? {
                Join::Union => {
                    self.strings |= strings;
                    Test::Union
                }
                Join::Intersect => {
                    self.strings &= strings;
                    Test::Intersect
                }
                Join::Subtract => Test::Subtract,
            };
            p.tests.try_push(test)?;
        } else {
            self.has = true;
            self.strings = strings;
        }
        Ok(())
    }
}
impl Parser<'_> {
    pub fn class_escape(&mut self) -> R<Option<Test>> {
        let Some(c) = self.peek() else {
            return Ok(None);
        };
        let test = match c {
            b'd' | b'D' => Test::Digit,
            b's' | b'S' => Test::Space,
            b'w' | b'W' => Test::Word,
            b'p' | b'P' if self.flags.full_unicode() => {
                self.i += 1;
                self.need(b'{')?;
                let mut name = [0u8; 96];
                let mut n = 0;
                while self.peek() != Some(b'}') {
                    let b = self.peek().ok_or(Error::Syntax)?;
                    *name.get_mut(n).ok_or(Error::Syntax)? = b;
                    n += 1;
                    self.i += 1;
                }
                let p = Property::parse(name.get(..n).ok_or(Error::Syntax)?)?;
                // In u mode complement before closing over case equivalence.
                if c == b'P' && !self.flags.has(Flags::UNICODE_SETS) {
                    self.i += 1;
                    return Ok(Some(Test::Property(p, true)));
                }
                Test::Property(p, false)
            }
            _ => return Ok(None),
        };
        self.i += 1;
        if c.is_ascii_uppercase() {
            self.p.tests.try_push(test)?;
            Ok(Some(Test::Not))
        } else {
            Ok(Some(test))
        }
    }
    fn set_char(&mut self) -> R<u32> {
        if self.flags.has(Flags::UNICODE_SETS) {
            if let Some(c) = self.peek() {
                if b"()[]{}/-|".contains(&c)
                    || (self.byte(1) == Some(c) && b"!#$%&*+,.:;<=>?@^~\x60".contains(&c))
                {
                    return Err(Error::Syntax);
                }
            }
        }
        self.code(self.flags.full_unicode())
    }
    fn set_atom(&mut self) -> R<Test> {
        let c = if self.eat(b'\\') {
            if let Some(test) = self.class_escape()? {
                return Ok(test);
            }
            self.escape(true)?
        } else {
            self.set_char()?
        };
        Ok(Test::Range(c, c))
    }
    fn strings(&mut self) -> R<bool> {
        self.i += 2;
        self.need(b'{')?;
        let mut more = false;
        let mut strings = false;
        loop {
            step(self.fuel)?;
            let start = self.p.strings.len();
            while !matches!(self.peek(), Some(b'}' | b'|')) {
                step(self.fuel)?;
                let c = if self.eat(b'\\') {
                    self.escape(true)?
                } else {
                    self.set_char()?
                };
                self.p.strings.try_push(c)?;
            }
            let end = self.p.strings.len();
            let len = end - start;
            strings |= len != 1;
            if len != 1 {
                self.p.lengths.try_push(len)?;
            }
            self.p.tests.try_push(Test::String(Span { start, end }))?;
            if more {
                self.p.tests.try_push(Test::Union)?;
            }
            if self.eat(b'}') {
                return Ok(strings);
            }
            self.need(b'|')?;
            more = true;
        }
    }
    pub fn set(&mut self) -> R<Op> {
        let start = self.p.tests.len();
        let lengths = self.p.lengths.len();
        let mut stack = BudgetVec::new(self.p.nodes.budget())?;
        let v = self.flags.has(Flags::UNICODE_SETS);
        let mut frame = Set {
            neg: self.eat(b'^'),
            ..Set::default()
        };
        loop {
            step(self.fuel)?;
            if self.eat(b']') {
                if !frame.has {
                    self.p.tests.try_push(Test::Empty)?;
                }
                if frame.neg {
                    if frame.strings {
                        return Err(Error::Syntax);
                    }
                    self.p.tests.try_push(Test::Not)?;
                }
                let strings = frame.strings;
                let Some(parent) = stack.pop() else {
                    break;
                };
                frame = parent;
                frame.finish_operand(strings, &mut self.p)?;
                continue;
            }
            if frame.has {
                let join = if v && self.peek() == Some(b'&') && self.byte(1) == Some(b'&') {
                    self.i += 2;
                    if self.peek() == Some(b'&') {
                        return Err(Error::Syntax);
                    }
                    Join::Intersect
                } else if v && self.peek() == Some(b'-') && self.byte(1) == Some(b'-') {
                    self.i += 2;
                    Join::Subtract
                } else {
                    Join::Union
                };
                if frame.join.is_some_and(|old| old != join) || frame.range && join != Join::Union {
                    return Err(Error::Syntax);
                }
                frame.join = Some(join);
            }
            if v && self.eat(b'[') {
                stack.try_push(frame)?;
                frame = Set {
                    neg: self.eat(b'^'),
                    ..Set::default()
                };
                continue;
            }
            if v && self.peek() == Some(b'\\') && self.byte(1) == Some(b'q') {
                let strings = self.strings()?;
                frame.finish_operand(strings, &mut self.p)?;
                continue;
            }
            let left = self.set_atom()?;
            self.p.tests.try_push(left)?;
            if self.peek() == Some(b'-')
                && self.byte(1) != Some(b']')
                && (!v || self.byte(1) != Some(b'-'))
            {
                self.i += 1;
                if frame.join.is_some_and(|j| j != Join::Union) {
                    return Err(Error::Syntax);
                }
                frame.range = true;
                let right = self.set_atom()?;
                match (left, right) {
                    (Test::Range(a, _), Test::Range(b, _)) if a <= b => {
                        *self.p.tests.last_mut().ok_or(Error::InvalidState)? = Test::Range(a, b);
                    }
                    (Test::Range(..), Test::Range(..)) => return Err(Error::Syntax),
                    _ if self.flags.full_unicode() => return Err(Error::Syntax),
                    _ => {
                        self.p.tests.try_push(right)?;
                        self.p.tests.try_push(Test::Union)?;
                        self.p.tests.try_push(Test::Range(45, 45))?;
                        self.p.tests.try_push(Test::Union)?;
                    }
                }
            }
            frame.finish_operand(false, &mut self.p)?;
        }
        if self.p.lengths.len() > lengths {
            self.p.lengths.try_push(1)?;
            let mut seen = BudgetVec::new(self.p.nodes.budget())?;
            for &len in self.p.lengths.get(lengths..).ok_or(Error::InvalidState)? {
                step(self.fuel)?;
                while seen.len() <= len {
                    step(self.fuel)?;
                    seen.try_push(false)?;
                }
                *seen.get_mut(len).ok_or(Error::InvalidState)? = true;
            }
            self.p.lengths.truncate(lengths);
            for (n, &present) in seen.iter().enumerate().rev() {
                step(self.fuel)?;
                if present {
                    self.p.lengths.try_push(n)?;
                }
            }
        }
        Ok(Op::Set(
            Span {
                start,
                end: self.p.tests.len(),
            },
            Span {
                start: lengths,
                end: self.p.lengths.len(),
            },
        ))
    }
}

fn equivalence(flags: Flags, c: u32, mut accepts: impl FnMut(u32) -> bool) -> R<bool> {
    if !flags.has(Flags::IGNORE_CASE) {
        return Ok(accepts(c));
    }
    Ok(td_unicode::regexp_equivalents(flags.canonical(c)?, flags.full_unicode()).any(&mut accepts))
}

pub(super) struct Candidate<'a> {
    pub text: Text<'a>,
    pub at: usize,
    pub rev: bool,
    pub flags: Flags,
    pub len: usize,
}
impl Candidate<'_> {
    pub fn test(
        self,
        program: &Program,
        span: Span,
        stack: &mut BudgetVec<bool>,
        fuel: Fuel<'_>,
    ) -> R<Option<usize>> {
        let mut end = self.at;
        let mut c = 0;
        for _ in 0..self.len {
            step(fuel)?;
            let Some((code, next)) = self.text.read(end, self.rev, self.flags.full_unicode())
            else {
                return Ok(None);
            };
            c = code;
            end = next;
        }
        stack.clear();
        for &test in span.slice(&program.tests)? {
            step(fuel)?;
            let result = match test {
                Test::Union | Test::Intersect | Test::Subtract => {
                    let b = stack.pop().ok_or(Error::InvalidState)?;
                    let a = stack.pop().ok_or(Error::InvalidState)?;
                    match test {
                        Test::Union => a || b,
                        Test::Intersect => a && b,
                        _ => a && !b,
                    }
                }
                Test::Not => !stack.pop().ok_or(Error::InvalidState)? && self.len == 1,
                Test::String(s) => {
                    let values = s.slice(&program.strings)?;
                    let mut ok = values.len() == self.len;
                    if ok {
                        let mut pos = if self.rev { end } else { self.at };
                        for &d in values {
                            step(fuel)?;
                            let (v, next) = self
                                .text
                                .read(pos, false, true)
                                .ok_or(Error::InvalidState)?;
                            if self.flags.canonical(v)? != self.flags.canonical(d)? {
                                ok = false;
                                break;
                            }
                            pos = next;
                        }
                    }
                    ok
                }
                _ if self.len != 1 => false,
                Test::Range(a, b) => equivalence(self.flags, c, |d| (a..=b).contains(&d))?,
                Test::Digit => (48..=57).contains(&c),
                Test::Space => {
                    matches!(c, 9..=13 | 0xfeff)
                        || line(c)
                        || char::from_u32(c).is_some_and(td_unicode::is_space_separator)
                }
                Test::Word => word(self.flags.canonical(c)?),
                Test::Property(p, neg) => equivalence(self.flags, c, |d| neg != p.accepts(d))?,
                Test::Empty => false,
            };
            stack.try_push(result)?;
        }
        if stack.len() != 1 {
            return Err(Error::InvalidState);
        }
        Ok(stack.pop().ok_or(Error::InvalidState)?.then_some(end))
    }
}
