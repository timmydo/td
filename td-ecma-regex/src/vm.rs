//! Ordered backtracking. Choices retain indices into the group and
//! capture histories, never copies of an entire register file.
use super::*;
use sets::Candidate;
use td_alloc::Budget;

#[derive(Clone, Copy)]
enum Phase {
    Next,
    Repeat(u64),
    Enter(u64),
    Length(u64, usize),
}
#[derive(Clone, Copy)]
struct State {
    pc: Pc,
    at: usize,
    reverse: bool,
    parent: Pc,
    phase: Phase,
}
impl State {
    fn jump(self, pc: Pc) -> Self {
        Self {
            pc,
            phase: Phase::Next,
            ..self
        }
    }
}
#[derive(Clone, Copy)]
struct Frame {
    state: State,
    count: u64,
    choices: usize,
}
struct Choice {
    state: State,
    frames: usize,
    undo: usize,
}
struct Undo {
    slot: usize,
    old: Option<Span>,
}

pub struct Scratch {
    captures: BudgetVec<Option<Span>>,
    choices: BudgetVec<Choice>,
    frames: BudgetVec<Frame>,
    undo: BudgetVec<Undo>,
    tests: BudgetVec<bool>,
}
impl Scratch {
    pub fn new(budget: &Budget) -> R<Self> {
        Ok(Self {
            captures: BudgetVec::new(budget)?,
            choices: BudgetVec::new(budget)?,
            frames: BudgetVec::new(budget)?,
            undo: BudgetVec::new(budget)?,
            tests: BudgetVec::new(budget)?,
        })
    }
    /// A successful match's whole span (slot zero) and participating captures.
    pub fn captures(&self) -> &[Option<Span>] {
        &self.captures
    }
    fn reset(&mut self) {
        self.captures.clear();
        self.choices.clear();
        self.frames.clear();
        self.undo.clear();
        self.tests.clear();
    }
    fn set(&mut self, slot: usize, value: Option<Span>) -> R<()> {
        let dst = self.captures.get_mut(slot).ok_or(Error::InvalidState)?;
        if *dst != value {
            self.undo.try_push(Undo { slot, old: *dst })?;
            *dst = value;
        }
        Ok(())
    }
    fn save(&mut self, state: State) -> R<()> {
        self.choices.try_push(Choice {
            state,
            frames: self.frames.len(),
            undo: self.undo.len(),
        })?;
        Ok(())
    }
    fn resume(&mut self, fuel: Fuel<'_>) -> R<Option<State>> {
        let choice = self.choices.pop();
        let keep = choice.as_ref().map_or(0, |c| c.undo);
        while self.undo.len() > keep {
            step(fuel)?;
            let undo = self.undo.pop().ok_or(Error::InvalidState)?;
            *self
                .captures
                .get_mut(undo.slot)
                .ok_or(Error::InvalidState)? = undo.old;
        }
        self.frames
            .truncate(choice.as_ref().map_or(0, |c| c.frames));
        Ok(choice.map(|c| c.state))
    }
}

impl Program {
    /// Search from a UTF-16 offset. Sticky searches try only the first
    /// position. Under full Unicode a position inside a pair maps to its
    /// leading surrogate. The caller owns lastIndex and empty-match advance.
    pub fn find(
        &self,
        text: Text<'_>,
        from: usize,
        sticky: bool,
        scratch: &mut Scratch,
        fuel: Fuel<'_>,
    ) -> R<bool> {
        scratch.reset();
        let result = self.run(text, from, sticky, scratch, fuel);
        if !matches!(result, Ok(true)) {
            scratch.reset();
        }
        result
    }
    fn run(
        &self,
        text: Text<'_>,
        mut start: usize,
        sticky: bool,
        s: &mut Scratch,
        fuel: Fuel<'_>,
    ) -> R<bool> {
        if start > text.len() {
            return Ok(false);
        }
        let full = self.flags.full_unicode();
        if full
            && start > 0
            && text
                .unit(start - 1)
                .zip(text.unit(start))
                .and_then(|(a, b)| pair(a, b))
                .is_some()
        {
            start -= 1;
        }
        for _ in 0..self.slots {
            step(fuel)?;
            s.captures.try_push(None)?;
        }
        loop {
            let mut state = State {
                pc: self.entry,
                at: start,
                reverse: false,
                parent: None,
                phase: Phase::Next,
            };
            loop {
                step(fuel)?;
                if state.pc.is_none() && state.parent.is_none() {
                    *s.captures.first_mut().ok_or(Error::InvalidState)? = Some(Span {
                        start,
                        end: state.at,
                    });
                    return Ok(true);
                }
                if !self.transition(text, &mut state, s, fuel)? {
                    let Some(saved) = s.resume(fuel)? else {
                        break;
                    };
                    state = saved;
                }
            }
            if sticky || start == text.len() {
                return Ok(false);
            }
            start = text.advance(start, full);
        }
    }
    fn node_at(&self, id: usize) -> R<Node> {
        self.nodes.get(id).copied().ok_or(Error::InvalidState)
    }
    fn exit_possible(&self, next: Pc, text: Text<'_>, at: usize) -> R<bool> {
        let Some(id) = next else { return Ok(true) };
        let node = self.node_at(id)?;
        Ok(assert_anchor(node, text, at).unwrap_or(true))
    }

    fn transition(
        &self,
        text: Text<'_>,
        state: &mut State,
        s: &mut Scratch,
        fuel: Fuel<'_>,
    ) -> R<bool> {
        let Some(id) = state.pc else {
            let parent = state.parent.ok_or(Error::InvalidState)?;
            let frame = *s.frames.get(parent).ok_or(Error::InvalidState)?;
            let end = state.at;
            *state = frame.state;
            let node = self.node_at(state.pc.ok_or(Error::InvalidState)?)?;
            let Op::Group(kind, _) = node.op else {
                return Err(Error::InvalidState);
            };
            if let Group::Look { positive, .. } = kind {
                // A successful lookaround is atomic. Drop all choices made
                // inside, including a negative assertion's success fallback.
                s.choices.truncate(frame.choices);
                s.frames.truncate(parent);
                return Ok(positive && finish(state, node, frame.count, state.at));
            }
            if s.choices.len() == frame.choices {
                s.frames.truncate(parent);
            }
            if let Group::Capture(slot) = kind {
                s.set(
                    slot,
                    Some(Span {
                        start: state.at.min(end),
                        end: state.at.max(end),
                    }),
                )?;
            }
            return Ok(finish(state, node, frame.count, end));
        };
        let node = self.node_at(id)?;
        if let Op::Split(first, next) = node.op {
            s.save(state.jump(next))?;
            *state = state.jump(first);
            return Ok(true);
        }
        let q = node.quant;
        let (count, length) = match state.phase {
            Phase::Enter(n) => (n, 0),
            Phase::Length(n, i) => (n, i),
            phase => {
                let count = if let Phase::Repeat(n) = phase { n } else { 0 };
                if count >= q.max {
                    *state = state.jump(node.next);
                    return Ok(true);
                }
                // An immediate anchor excludes most exit positions.
                // Never save choices for those, even on a lazy repeat.
                if count >= q.min && self.exit_possible(node.next, text, state.at)? {
                    let exit = state.jump(node.next);
                    if q.lazy {
                        s.save(State {
                            phase: Phase::Enter(count),
                            ..*state
                        })?;
                        *state = exit;
                        return Ok(true);
                    }
                    s.save(exit)?;
                }
                (count, 0)
            }
        };
        if count != 0 {
            for slot in node.clear.start..node.clear.end {
                step(fuel)?;
                s.set(slot, None)?;
            }
        }
        let flags = node.flags;
        let full = flags.full_unicode();
        let at = state.at;
        let end = match node.op {
            Op::Group(kind, entry) => {
                let choices = s.choices.len();
                let mut reverse = state.reverse;
                if let Group::Look { positive, behind } = kind {
                    reverse = behind;
                    if !positive {
                        let mut fallback = *state;
                        if finish(&mut fallback, node, count, at) {
                            s.save(fallback)?;
                        }
                    }
                }
                let parent = s.frames.len();
                s.frames.try_push(Frame {
                    state: *state,
                    count,
                    choices,
                })?;
                *state = State {
                    pc: entry,
                    at,
                    parent: Some(parent),
                    reverse,
                    phase: Phase::Next,
                };
                return Ok(true);
            }
            Op::Begin | Op::End => assert_anchor(node, text, at)
                .ok_or(Error::InvalidState)?
                .then_some(at),
            Op::Boundary(want) => {
                let is_word = |reverse| -> R<bool> {
                    let Some((c, _)) = text.read(at, reverse, full) else {
                        return Ok(false);
                    };
                    Ok(word(flags.canonical(c)?))
                };
                ((is_word(false)? != is_word(true)?) == want).then_some(at)
            }
            Op::Ref(slot) => {
                let mut pos = at;
                if let Some(span) = s.captures.get(slot).ok_or(Error::InvalidState)? {
                    let mut src = if state.reverse { span.end } else { span.start };
                    let stop = if state.reverse { span.start } else { span.end };
                    while src != stop {
                        step(fuel)?;
                        let Some((c, next)) = text.read(pos, state.reverse, full) else {
                            return Ok(false);
                        };
                        let (d, other) = text
                            .read(src, state.reverse, full)
                            .ok_or(Error::InvalidState)?;
                        if flags.canonical(c)? != flags.canonical(d)? {
                            return Ok(false);
                        }
                        src = other;
                        pos = next;
                    }
                }
                Some(pos)
            }
            Op::Set(span, lengths) => {
                let choices = lengths.slice(&self.lengths)?;
                let len = choices.get(length).copied().unwrap_or(1);
                if length + 1 < choices.len() {
                    s.save(State {
                        phase: Phase::Length(count, length + 1),
                        ..*state
                    })?;
                }
                Candidate {
                    text,
                    at,
                    rev: state.reverse,
                    flags,
                    len,
                }
                .test(self, span, &mut s.tests, fuel)?
            }
            Op::Char(_) | Op::Dot => {
                let Some((c, next)) = text.read(at, state.reverse, full) else {
                    return Ok(false);
                };
                let ok = if let Op::Char(d) = node.op {
                    flags.canonical(c)? == flags.canonical(d)?
                } else {
                    flags.has(Flags::DOT_ALL) || !line(c)
                };
                ok.then_some(next)
            }
            Op::Split(..) | Op::Named(_) => return Err(Error::InvalidState),
        };
        Ok(end.is_some_and(|pos| finish(state, node, count, pos)))
    }
}

fn assert_anchor(node: Node, text: Text<'_>, at: usize) -> Option<bool> {
    let multiline = node.flags.has(Flags::MULTILINE);
    match node.op {
        Op::Begin => Some(at == 0 || multiline && text.unit(at - 1).is_some_and(line)),
        Op::End => Some(at == text.len() || multiline && text.unit(at).is_some_and(line)),
        _ => None,
    }
}

// RepeatMatcher refuses a zero-length iteration once the required
// minimum has been met. Alternatives within that iteration can still run.
fn finish(state: &mut State, node: Node, count: u64, end: usize) -> bool {
    if state.at == end && count >= node.quant.min {
        return false;
    }
    state.at = end;
    if count + 1 == node.quant.max {
        *state = state.jump(node.next);
    } else {
        state.phase = Phase::Repeat(count + 1);
    }
    true
}
