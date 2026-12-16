//! §22.2.1, §22.2.2. Build one linked alternative at a time. A lookbehind
//! prepends each term so evaluation follows the spec's reverse direction.
use super::*;
use td_alloc::Budget;

#[derive(Default)]
struct Branch {
    head: Pc,
    tail: Pc,
    first_split: Pc,
    last_split: Pc,
}
struct Open {
    branch: Branch,
    kind: Group,
    flags: Flags,
    reverse: bool,
    first_slot: usize,
}
pub(super) struct Parser<'a> {
    pub p: Program,
    pub flags: Flags,
    src: &'a [u16],
    pub i: usize,
    total: usize,
    named: bool,
    pub fuel: Fuel<'a>,
}
impl Program {
    /// Syntax validation and compilation are one operation. The input can
    /// be released immediately after compilation.
    pub fn compile(pattern: &[u16], flags: Flags, budget: &Budget, fuel: Fuel<'_>) -> R<Self> {
        if pattern.len() > MAX_PATTERN {
            return Err(Error::TooLong);
        }
        flags.validate()?;
        let p = Program {
            flags,
            entry: None,
            nodes: BudgetVec::new(budget)?,
            tests: BudgetVec::new(budget)?,
            strings: BudgetVec::new(budget)?,
            lengths: BudgetVec::new(budget)?,
            slots: 1,
            names: BudgetVec::new(budget)?,
            text: BudgetVec::new(budget)?,
        };
        let mut parser = Parser {
            p,
            flags,
            src: pattern,
            i: 0,
            total: 0,
            named: false,
            fuel,
        };
        parser.count_captures()?;
        parser.parse(budget)
    }
}
impl Parser<'_> {
    pub fn peek(&self) -> Option<u8> {
        self.byte(0)
    }
    pub fn byte(&self, offset: usize) -> Option<u8> {
        self.src
            .get(self.i + offset)
            .and_then(|&u| u8::try_from(u).ok())
            .filter(|c| c.is_ascii())
    }
    pub fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    pub fn need(&mut self, c: u8) -> R<()> {
        if self.eat(c) {
            Ok(())
        } else {
            Err(Error::Syntax)
        }
    }
    pub fn code(&mut self, unicode: bool) -> R<u32> {
        let (c, next) = Text::Utf16(self.src)
            .read(self.i, false, unicode)
            .ok_or(Error::Syntax)?;
        self.i = next;
        Ok(c)
    }
    fn count_captures(&mut self) -> R<()> {
        let mut depth = 0usize;
        while self.i < self.src.len() {
            step(self.fuel)?;
            if self.eat(b'\\') {
                self.i += 1;
            } else if self.eat(b'[') {
                if depth == 0 || self.flags.has(Flags::UNICODE_SETS) {
                    depth += 1;
                }
            } else if self.eat(b']') {
                depth = depth.saturating_sub(1);
            } else if depth == 0 && self.eat(b'(') {
                if self.peek() != Some(b'?') {
                    self.total += 1;
                } else if self.byte(1) == Some(b'<') && !matches!(self.byte(2), Some(b'=' | b'!')) {
                    self.named = true;
                    self.total += 1;
                }
            } else {
                self.i += 1;
            }
        }
        self.i = 0;
        Ok(())
    }
    fn node(&mut self, op: Op, quant: Quant, clear: Span) -> R<usize> {
        let id = self.p.nodes.len();
        self.p.nodes.try_push(Node {
            op,
            next: None,
            quant,
            clear,
            flags: self.flags,
        })?;
        Ok(id)
    }
    fn link(&mut self, at: usize) -> R<&mut Node> {
        self.p.nodes.get_mut(at).ok_or(Error::InvalidState)
    }
    fn branch_end(&mut self, branch: &mut Branch, more: bool) -> R<Pc> {
        let mut entry = branch.head.take();
        branch.tail = None;
        if more {
            entry = Some(self.node(Op::Split(entry, None), Quant::ONCE, Span::default())?);
        }
        if let Some(prev) = branch.last_split {
            let Op::Split(_, next) = &mut self.link(prev)?.op else {
                return Err(Error::InvalidState);
            };
            *next = entry;
        }
        branch.first_split = branch.first_split.or(entry);
        branch.last_split = entry;
        Ok(branch.first_split)
    }
    fn parse(mut self, budget: &Budget) -> R<Program> {
        let mut stack = BudgetVec::<Open>::new(budget)?;
        let mut reverse = false;
        let mut branch = Branch::default();
        while self.i < self.src.len() {
            step(self.fuel)?;
            if self.eat(b'|') {
                self.branch_end(&mut branch, true)?;
                continue;
            }
            let mut first_slot = self.p.slots;
            if self.eat(b'(') {
                let flags = self.flags;
                let kind = self.group()?;
                stack.try_push(Open {
                    branch,
                    kind,
                    flags,
                    reverse,
                    first_slot,
                })?;
                branch = Branch::default();
                if let Group::Look { behind, .. } = kind {
                    reverse = behind;
                }
                continue;
            }
            let op = if self.eat(b')') {
                let saved = stack.pop().ok_or(Error::Syntax)?;
                let entry = self.branch_end(&mut branch, false)?;
                branch = saved.branch;
                reverse = saved.reverse;
                self.flags = saved.flags;
                first_slot = saved.first_slot;
                Op::Group(saved.kind, entry)
            } else {
                self.atom()?
            };
            let mut quant = Quant::ONCE;
            if let Some(q) = self.quantifier()? {
                match op {
                    Op::Begin | Op::End | Op::Boundary(_) => return Err(Error::Syntax),
                    Op::Group(Group::Look { behind, .. }, _)
                        if behind || self.flags.full_unicode() =>
                    {
                        return Err(Error::Syntax)
                    }
                    _ => quant = q,
                }
            }
            let node = self.node(
                op,
                quant,
                Span {
                    start: first_slot,
                    end: self.p.slots,
                },
            )?;
            if reverse {
                self.link(node)?.next = branch.head;
                branch.head = Some(node);
            } else {
                if let Some(tail) = branch.tail {
                    self.link(tail)?.next = Some(node);
                }
                branch.head = branch.head.or(Some(node));
                branch.tail = Some(node);
            }
        }
        if !stack.is_empty() {
            return Err(Error::Syntax);
        }
        self.p.entry = self.branch_end(&mut branch, false)?;
        if self.total + 1 != self.p.slots {
            return Err(Error::Syntax);
        }
        for i in 0..self.p.nodes.len() {
            step(self.fuel)?;
            if let Op::Named(span) = self.link(i)?.op {
                let slot = self.lookup(span)?.ok_or(Error::Syntax)?;
                self.link(i)?.op = Op::Ref(slot);
            }
        }
        Ok(self.p)
    }
    fn lookup(&mut self, name: Span) -> R<Option<usize>> {
        let text = name.slice(&self.p.text)?;
        for other in &self.p.names {
            step(self.fuel)?;
            if text == other.text.slice(&self.p.text)? {
                return Ok(Some(other.slot));
            }
        }
        Ok(None)
    }
    fn name(&mut self) -> R<Span> {
        let start = self.p.text.len();
        while !self.eat(b'>') {
            step(self.fuel)?;
            let c = if self.eat(b'\\') {
                self.need(b'u')?;
                self.unicode(true)?.ok_or(Error::Syntax)?
            } else {
                self.code(true)?
            };
            let ch = char::from_u32(c).ok_or(Error::Syntax)?;
            let valid = if self.p.text.len() == start {
                td_unicode::is_id_start(ch)
            } else {
                td_unicode::is_id_continue(ch) || matches!(c, 0x200c | 0x200d)
            };
            if !valid && !matches!(ch, '$' | '_') {
                return Err(Error::Syntax);
            }
            self.p
                .text
                .try_extend_from_slice(ch.encode_utf16(&mut [0; 2]))?;
        }
        let end = self.p.text.len();
        if start == end {
            return Err(Error::Syntax);
        }
        Ok(Span { start, end })
    }
    fn group(&mut self) -> R<Group> {
        let slot = self.p.slots;
        if self.eat(b'?') {
            if self.eat(b':') {
                return Ok(Group::Plain);
            }
            let behind = self.eat(b'<');
            if self.eat(b'=') {
                return Ok(Group::Look {
                    positive: true,
                    behind,
                });
            }
            if self.eat(b'!') {
                return Ok(Group::Look {
                    positive: false,
                    behind,
                });
            }
            if !behind {
                let mut seen = 0;
                let mut remove = false;
                loop {
                    if !remove && self.eat(b'-') {
                        remove = true;
                        if seen == 0 && self.peek() == Some(b':') {
                            return Err(Error::Syntax);
                        }
                        continue;
                    }
                    if self.eat(b':') {
                        return Ok(Group::Plain);
                    }
                    let bit = match self.peek() {
                        Some(b'i') => Flags::IGNORE_CASE,
                        Some(b'm') => Flags::MULTILINE,
                        Some(b's') => Flags::DOT_ALL,
                        _ => return Err(Error::Syntax),
                    };
                    if seen & bit != 0 {
                        return Err(Error::Syntax);
                    }
                    seen |= bit;
                    if remove {
                        self.flags.0 &= !bit;
                    } else {
                        self.flags.0 |= bit;
                    }
                    self.i += 1;
                }
            }
            let text = self.name()?;
            if self.lookup(text)?.is_some() {
                return Err(Error::Syntax);
            }
            self.p.names.try_push(Name { slot, text })?;
        }
        self.p.slots += 1;
        Ok(Group::Capture(slot))
    }
    fn decimal(&mut self) -> R<Option<(u64, Span)>> {
        let mut n = 0u64;
        let start = self.i;
        while let Some(c @ b'0'..=b'9') = self.peek() {
            step(self.fuel)?;
            n = n.saturating_mul(10).saturating_add(u64::from(c - b'0'));
            self.i += 1;
        }
        let end = self.i;
        let Some(first) = self.src.get(start..end) else {
            return Err(Error::InvalidState);
        };
        let leading = first.iter().take_while(|&&d| d == 48).count();
        Ok((self.i > start).then_some((
            n,
            Span {
                start: start + leading,
                end,
            },
        )))
    }
    fn quantifier(&mut self) -> R<Option<Quant>> {
        let (min, max) = if self.eat(b'*') {
            (0, u64::MAX)
        } else if self.eat(b'+') {
            (1, u64::MAX)
        } else if self.eat(b'?') {
            (0, 1)
        } else if self.eat(b'{') {
            let start = self.i - 1;
            let min = self.decimal()?;
            let bound = if self.eat(b',') { self.decimal()? } else { min };
            if let Some((min, digits)) = min.filter(|_| self.eat(b'}')) {
                let max = bound.map_or(u64::MAX, |(v, _)| v);
                let mut invalid = max < min;
                if let Some((u64::MAX, upper)) = bound.filter(|_| min == u64::MAX) {
                    let lo = digits.slice(self.src)?;
                    let hi = upper.slice(self.src)?;
                    invalid = (lo.len(), lo) > (hi.len(), hi);
                }
                if invalid {
                    return Err(Error::Syntax);
                }
                (min, max)
            } else {
                self.i = start;
                return Ok(None);
            }
        } else {
            return Ok(None);
        };
        Ok(Some(Quant {
            min,
            max,
            lazy: self.eat(b'?'),
        }))
    }
    fn atom(&mut self) -> R<Op> {
        if self.eat(b'^') {
            return Ok(Op::Begin);
        }
        if self.eat(b'$') {
            return Ok(Op::End);
        }
        if self.eat(b'.') {
            return Ok(Op::Dot);
        }
        if self.eat(b'[') {
            return self.set();
        }
        if self.eat(b'\\') {
            if self.eat(b'b') {
                return Ok(Op::Boundary(true));
            }
            if self.eat(b'B') {
                return Ok(Op::Boundary(false));
            }
            if (self.flags.full_unicode() || self.named) && self.eat(b'k') {
                self.need(b'<')?;
                return Ok(Op::Named(self.name()?));
            }
            if matches!(self.peek(), Some(b'1'..=b'9')) {
                let start = self.i;
                let (id, _) = self.decimal()?.ok_or(Error::Syntax)?;
                if id <= self.total as u64 {
                    return Ok(Op::Ref(id as usize));
                }
                self.i = start;
            }
            let start = self.p.tests.len();
            let lengths = self.p.lengths.len();
            if let Some(test) = self.class_escape()? {
                self.p.tests.try_push(test)?;
                return Ok(Op::Set(
                    Span {
                        start,
                        end: self.p.tests.len(),
                    },
                    Span {
                        start: lengths,
                        end: self.p.lengths.len(),
                    },
                ));
            }
            return Ok(Op::Char(self.escape(false)?));
        }
        if self.quantifier()?.is_some()
            || self.flags.full_unicode() && matches!(self.peek(), Some(b'{' | b'}' | b']'))
        {
            return Err(Error::Syntax);
        }
        Ok(Op::Char(self.code(self.flags.full_unicode())?))
    }
    fn fixed_hex(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for offset in 0..count {
            value = value * 16 + char::from(self.byte(offset)?).to_digit(16)?;
        }
        self.i += count;
        Some(value)
    }
    fn unicode(&mut self, full: bool) -> R<Option<u32>> {
        if full && self.eat(b'{') {
            let mut c = 0u32;
            let start = self.i;
            while let Some(d) = self.peek().and_then(|b| char::from(b).to_digit(16)) {
                step(self.fuel)?;
                c = c * 16 + d;
                if c > 0x10ffff {
                    return Err(Error::Syntax);
                }
                self.i += 1;
            }
            if self.i == start {
                return Err(Error::Syntax);
            }
            self.need(b'}')?;
            return Ok(Some(c));
        }
        let Some(c) = self.fixed_hex(4) else {
            return Ok(None);
        };
        if full && (0xd800..=0xdbff).contains(&c) {
            let start = self.i;
            if self.eat(b'\\') && self.eat(b'u') {
                if let Some(v) = self.fixed_hex(4).and_then(|d| pair(c, d)) {
                    return Ok(Some(v));
                }
            }
            self.i = start;
        }
        Ok(Some(c))
    }
    pub fn escape(&mut self, in_set: bool) -> R<u32> {
        let full = self.flags.full_unicode();
        let Some(c) = self.peek() else {
            if full {
                return Err(Error::Syntax);
            }
            return self.code(false);
        };
        self.i += 1;
        let value = match c {
            b'b' if in_set => 8,
            b'f' => 12,
            b'n' => 10,
            b'r' => 13,
            b't' => 9,
            b'v' => 11,
            b'0' if !self.peek().is_some_and(|v| v.is_ascii_digit()) => 0,
            b'0'..=b'7' if !full => {
                let mut v = u32::from(c - b'0');
                for _ in 0..if c <= b'3' { 2 } else { 1 } {
                    let Some(d @ b'0'..=b'7') = self.peek() else {
                        break;
                    };
                    self.i += 1;
                    v = v * 8 + u32::from(d - b'0');
                }
                v
            }
            b'c' => {
                if let Some(d) = self.peek().filter(|d| {
                    d.is_ascii_alphabetic() || in_set && !full && (*d == b'_' || d.is_ascii_digit())
                }) {
                    self.i += 1;
                    u32::from(d % 32)
                } else if full {
                    return Err(Error::Syntax);
                } else {
                    self.i -= 1;
                    92
                }
            }
            b'x' | b'u' => {
                let v = if c == b'x' {
                    self.fixed_hex(2)
                } else {
                    self.unicode(full)?
                };
                match v {
                    Some(v) => v,
                    None if !full => u32::from(c),
                    None => return Err(Error::Syntax),
                }
            }
            b'k' if self.named => return Err(Error::Syntax),
            _ if !full
                || b"^$\\.*+?()[]{}|/".contains(&c)
                || in_set
                    && (c == b'-'
                        || self.flags.has(Flags::UNICODE_SETS)
                            && b"&-!#%,:;<=>@\x60~".contains(&c)) =>
            {
                u32::from(c)
            }
            _ => return Err(Error::Syntax),
        };
        Ok(value)
    }
}
