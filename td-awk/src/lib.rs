//! Streaming byte-oriented AWK. The caller supplies records, variables and output.
#![no_std]
#![forbid(unsafe_code)]

mod parse;
use core::cmp::Ordering;
pub use parse::{identifier, Program};
use parse::{Id, Node, Phase};
use td_alloc::{Budget, BudgetError, BudgetMap as Map, BudgetVec as List};
use td_regex::{Options, Regex};

type Bytes = List<u8>;
pub type Result<T> = core::result::Result<T, Error>;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Memory,
    Syntax,
    Depth,
    InvalidArgument,
    InvalidRegex,
    DivisionByZero,
    Output,
    UnknownFunction,
    Break,
    Continue,
    Next,
    Exit,
    Return,
}
impl From<BudgetError> for Error {
    fn from(_: BudgetError) -> Self {
        Self::Memory
    }
}

fn bytes(b: &Budget, s: &[u8]) -> Result<Bytes> {
    let mut out = td_alloc::BudgetVec::with_capacity(b, s.len())?;
    out.try_extend_from_slice(s)?;
    Ok(out)
}

fn unescape(b: &Budget, s: &[u8], pattern: bool) -> Result<Bytes> {
    let mut out = List::new(b)?;
    let mut input = s.iter().copied().peekable();
    while let Some(c) = input.next() {
        let byte = if c != b'\\' {
            c
        } else {
            // The lexer already checks delimiters. A CLI value can end in '\'.
            match input.next().unwrap_or(b'\\') {
                b'n' => b'\n',
                b't' => b'\t',
                b'r' => b'\r',
                b'b' => 8,
                b'f' => 12,
                b'v' => 11,
                b'a' => 7,
                c @ b'0'..=b'7' => {
                    let mut n = c - b'0';
                    for _ in 0..2 {
                        if let Some(d) = input.next_if(|v| matches!(v, b'0'..=b'7')) {
                            n = n.wrapping_mul(8) + (d - b'0')
                        } else {
                            break;
                        }
                    }
                    n
                }
                other => {
                    // Keep ERE quoting (including a literal backslash).
                    if pattern && !matches!(other, b'/' | b'"') {
                        out.try_push(b'\\')?;
                    }
                    other
                }
            }
        };
        out.try_push(byte)?;
    }
    Ok(out)
}

fn regex(s: &[u8]) -> Result<Regex> {
    Regex::compile(
        s,
        Options {
            ere: true,
            ..Default::default()
        },
    )
    .map_err(|_| Error::InvalidRegex)
}

enum Value {
    Empty,
    Num(f64),
    Text(Bytes, bool),
}
fn number(s: &[u8], strict: bool) -> Option<f64> {
    let s = s.trim_ascii();
    let mut tail = s
        .strip_prefix(b"-")
        .or_else(|| s.strip_prefix(b"+"))
        .unwrap_or(s);
    let digits = |v: &[u8]| v.iter().take_while(|c| c.is_ascii_digit()).count();
    tail = tail.get(digits(tail)..)?;
    if let Some(frac) = tail.strip_prefix(b".") {
        tail = frac.get(digits(frac)..)?;
    }
    if let [b'e' | b'E', rest @ ..] = tail {
        let rest = rest
            .strip_prefix(b"+")
            .or_else(|| rest.strip_prefix(b"-"))
            .unwrap_or(rest);
        if digits(rest) > 0 {
            tail = rest.get(digits(rest)..)?;
        }
    }
    if strict && !tail.is_empty() {
        return None;
    }
    core::str::from_utf8(s.get(..s.len() - tail.len())?)
        .ok()?
        .parse()
        .ok()
}

impl Value {
    fn copy(&self) -> Result<Self> {
        Ok(match self {
            Self::Empty => Self::Empty,
            Self::Num(n) => Self::Num(*n),
            Self::Text(s, input) => Self::Text(bytes(s.budget(), s)?, *input),
        })
    }
    fn numeric(&self) -> Option<f64> {
        match self {
            Self::Empty => Some(0.),
            Self::Num(n) => Some(*n),
            Self::Text(s, true) => number(s, true),
            _ => None,
        }
    }
    fn num(&self) -> f64 {
        match self {
            Self::Num(n) => *n,
            Self::Text(s, _) => number(s, false).unwrap_or(0.),
            Self::Empty => 0.,
        }
    }
    fn truth(&self) -> bool {
        self.numeric().map_or_else(
            || matches!(self, Self::Text(s, _) if !s.is_empty()),
            |n| n != 0.,
        )
    }
    fn boolean(t: bool) -> Self {
        Self::Num(if t { 1. } else { 0. })
    }
    fn text(self, b: &Budget) -> Result<Bytes> {
        match self {
            Self::Text(s, _) => Ok(s),
            Self::Empty => Ok(List::new(b)?),
            Self::Num(n) => {
                let mut buf = [0; 384];
                let s = td_alloc::format_into(&mut buf, format_args!("{n}"))
                    .map_err(|_| Error::InvalidArgument)?;
                bytes(b, s.as_bytes())
            }
        }
    }
}
struct Key(Bytes);
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.as_slice().cmp(&other.0)
    }
}

pub trait Output {
    fn write(&mut self, s: &[u8]) -> Result<()>;
}
type Scope<'a> = Map<&'a str, Value>;
enum Place<'a> {
    Var(&'a str),
    Array(&'a str, Key),
    Field(usize),
}

pub struct Machine<'a, 'o> {
    program: &'a Program<'a>,
    b: &'a Budget,
    out: &'o mut dyn Output,
    vars: Scope<'a>,
    locals: Scope<'a>,
    arrays: Map<&'a str, Map<Key, Value>>,
    fields: List<Value>,
    depth: usize,
    status: u8,
    returned: Value,
}

impl<'a, 'o> Machine<'a, 'o> {
    pub fn new(program: &'a Program<'a>, b: &'a Budget, out: &'o mut dyn Output) -> Result<Self> {
        let mut m = Self {
            program,
            b,
            out,
            vars: Map::new(b)?,
            locals: Map::new(b)?,
            arrays: Map::new(b)?,
            fields: List::new(b)?,
            depth: 0,
            status: 0,
            returned: Value::Empty,
        };
        for (k, v) in [("FS", " "), ("OFS", " "), ("ORS", "\n")] {
            m.assign(k, v.as_bytes())?;
        }
        for name in ["NR", "FNR", "NF"] {
            m.vars.try_insert(name, Value::Num(0.))?;
        }
        m.vars.try_insert("FILENAME", Value::Empty)?;
        m.arrays.try_insert("ENVIRON", Map::new(b)?)?;
        Ok(m)
    }
    pub fn assign(&mut self, name: &'a str, value: &[u8]) -> Result<()> {
        if !identifier(name) {
            return Err(Error::InvalidArgument);
        }
        self.store(
            Place::Var(name),
            Value::Text(unescape(self.b, value, false)?, true),
        )
    }
    pub fn environment(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.store(
            Place::Array("ENVIRON", Key(bytes(self.b, key)?)),
            Value::Text(bytes(self.b, value)?, true),
        )
    }
    pub fn begin(&mut self) -> Result<bool> {
        Ok(self.phase(Phase::Begin)? && self.program.rules.iter().any(|r| r.phase != Phase::Begin))
    }
    pub fn file(&mut self, name: &[u8]) -> Result<()> {
        self.vars
            .try_insert("FILENAME", Value::Text(bytes(self.b, name)?, false))?;
        self.vars.try_insert("FNR", Value::Num(0.))?;
        Ok(())
    }
    pub fn record(&mut self, s: &[u8]) -> Result<bool> {
        for name in ["NR", "FNR"] {
            self.vars
                .try_insert(name, Value::Num(self.var(name)?.num() + 1.))?;
        }
        self.split(bytes(self.b, s)?, true)?;
        self.phase(Phase::Record)
    }
    pub fn end(&mut self) -> Result<u8> {
        self.phase(Phase::End)?;
        Ok(self.status)
    }
    fn phase(&mut self, phase: Phase) -> Result<bool> {
        for r in &self.program.rules {
            if r.phase != phase {
                continue;
            }
            let mut run = || {
                if self.test(r.pattern)? {
                    self.eval(r.action)?;
                }
                Ok(())
            };
            match (run)() {
                Err(Error::Next) if phase == Phase::Record => break,
                Err(Error::Exit) => return Ok(false),
                result => result?,
            }
        }
        Ok(true)
    }
    fn split(&mut self, s: Bytes, numeric_string: bool) -> Result<()> {
        self.fields.clear();
        self.fields.try_push(Value::Empty)?;
        let fs = self.var("FS")?.text(self.b)?;
        let b = self.b;
        let mut add = |v: &[u8]| -> Result<()> {
            self.fields.try_push(Value::Text(bytes(b, v)?, true))?;
            Ok(())
        };
        if !s.is_empty() {
            match fs.as_slice() {
                b" " => {
                    for v in s
                        .split(|c| matches!(c, b' ' | b'\t' | b'\n'))
                        .filter(|v| !v.is_empty())
                    {
                        add(v)?
                    }
                }
                [] => {
                    for v in s.chunks(1) {
                        add(v)?
                    }
                }
                [sep] => {
                    for v in s.split(|c| c == sep) {
                        add(v)?
                    }
                }
                _ => {
                    let re = regex(&fs)?;
                    let (mut start, mut from) = (0, 0);
                    while from <= s.len() {
                        let Some(m) = re.search(&s, from).map_err(|_| Error::InvalidRegex)? else {
                            break;
                        };
                        if m.start() == m.end() {
                            from = m.end() + 1;
                            continue;
                        }
                        add(s.get(start..m.start()).ok_or(Error::InvalidRegex)?)?;
                        start = m.end();
                        from = start;
                    }
                    add(s.get(start..).ok_or(Error::InvalidRegex)?)?;
                }
            }
        }
        *self.fields.first_mut().ok_or(Error::InvalidArgument)? = Value::Text(s, numeric_string);
        self.vars
            .try_insert("NF", Value::Num((self.fields.len() - 1) as f64))?;
        Ok(())
    }
    fn var(&self, name: &str) -> Result<Value> {
        self.locals
            .get(name)
            .or_else(|| self.vars.get(name))
            .unwrap_or(&Value::Empty)
            .copy()
    }
    fn node(&self, id: Id) -> Result<&'a Node<'a>> {
        self.program.nodes.get(id).ok_or(Error::Syntax)
    }
    fn place(&mut self, id: Id) -> Result<Place<'a>> {
        Ok(match self.node(id)? {
            Node::Var(name) => {
                if !self.locals.contains_key(*name) && !self.vars.contains_key(*name) {
                    self.store(Place::Var(name), Value::Empty)?;
                }
                Place::Var(name)
            }
            Node::Array(name, idx) => {
                let key = Key(self.string(*idx)?);
                if self.vars.contains_key(*name) || self.locals.contains_key(*name) {
                    return Err(Error::InvalidArgument);
                }
                if !self.arrays.contains_key(*name) {
                    self.arrays.try_insert(name, Map::new(self.b)?)?;
                }
                Place::Array(name, key)
            }
            Node::Field(idx) => Place::Field(field_number(self.eval(*idx)?.num())?),
            _ => return Err(Error::InvalidArgument),
        })
    }
    fn load(&self, p: &Place<'a>) -> Result<Value> {
        match p {
            Place::Var(name) => self.var(name),
            Place::Array(name, k) => self
                .arrays
                .get(*name)
                .and_then(|a| a.get(k))
                .unwrap_or(&Value::Empty)
                .copy(),
            Place::Field(i) => self.fields.get(*i).unwrap_or(&Value::Empty).copy(),
        }
    }
    fn store(&mut self, p: Place<'a>, v: Value) -> Result<()> {
        match p {
            Place::Var(name) => {
                if let Some(old) = self.locals.get_mut(name) {
                    *old = v
                } else if self.arrays.contains_key(name) {
                    return Err(Error::InvalidArgument);
                } else if name == "NF" {
                    let n = field_number(v.num())?;
                    self.fields.truncate(n + 1);
                    self.extend_fields(n)?;
                    self.rebuild()?;
                } else {
                    self.vars.try_insert(name, v)?;
                }
            }
            Place::Array(name, key) => {
                self.arrays
                    .get_mut(name)
                    .ok_or(Error::InvalidArgument)?
                    .try_insert(key, v)?;
            }
            Place::Field(0) if matches!(v, Value::Empty) => {
                self.fields.clear();
                self.fields.try_push(v)?;
                self.vars.try_insert("NF", Value::Num(0.))?;
            }
            Place::Field(0) => {
                let numeric_string = !matches!(v, Value::Text(_, false));
                self.split(v.text(self.b)?, numeric_string)?;
            }
            Place::Field(i) => {
                self.extend_fields(i)?;
                *self.fields.get_mut(i).ok_or(Error::InvalidArgument)? = v;
                self.rebuild()?;
            }
        }
        Ok(())
    }
    fn extend_fields(&mut self, i: usize) -> Result<()> {
        while self.fields.len() <= i {
            self.fields.try_push(Value::Empty)?;
        }
        Ok(())
    }
    fn rebuild(&mut self) -> Result<()> {
        let sep = self.var("OFS")?.text(self.b)?;
        let mut s = List::new(self.b)?;
        for (j, field) in self.fields.iter().enumerate().skip(1) {
            if j > 1 {
                s.try_extend_from_slice(&sep)?;
            }
            s.try_extend_from_slice(&field.copy()?.text(self.b)?)?;
        }
        *self.fields.first_mut().ok_or(Error::InvalidArgument)? = Value::Text(s, false);
        self.vars
            .try_insert("NF", Value::Num((self.fields.len() - 1) as f64))?;
        Ok(())
    }
    fn string(&mut self, id: Id) -> Result<Bytes> {
        self.eval(id)?.text(self.b)
    }
    fn test(&mut self, id: Option<Id>) -> Result<bool> {
        match id {
            Some(id) => Ok(self.eval(id)?.truth()),
            None => Ok(true),
        }
    }
    fn eval(&mut self, id: Id) -> Result<Value> {
        if self.depth >= 64 {
            return Err(Error::Depth);
        }
        self.depth += 1;
        let result = self.execute(id);
        self.depth -= 1;
        result
    }
    fn execute(&mut self, id: Id) -> Result<Value> {
        let b = self.b;
        match self.node(id)? {
            Node::Num(n) => return Ok(Value::Num(*n)),
            Node::Text(s) => return Ok(Value::Text(bytes(b, s)?, false)),
            Node::Pattern(p) => return matches_regex(&self.load(&Place::Field(0))?.text(b)?, p),
            Node::Var(_) | Node::Field(_) | Node::Array(..) => {
                let p = self.place(id)?;
                return self.load(&p);
            }
            Node::Call(name, args) => return self.call(name, args),
            Node::Group(i) => return self.eval(*i),
            Node::Unary(op, i) => {
                if matches!(*op, "++" | "--" | "post++" | "post--") {
                    let p = self.place(*i)?;
                    let old = self.load(&p)?.num();
                    let new = old + if op.ends_with("++") { 1. } else { -1. };
                    self.store(p, Value::Num(new))?;
                    return Ok(Value::Num(if op.starts_with("post") { old } else { new }));
                }
                let v = self.eval(*i)?;
                return Ok(match *op {
                    "!" => Value::boolean(!v.truth()),
                    "-" => Value::Num(-v.num()),
                    _ => Value::Num(v.num()),
                });
            }
            Node::Binary(op, l, r) => return self.binary(op, *l, *r),
            Node::Cond(t, y, n) => {
                return if self.eval(*t)?.truth() {
                    self.eval(*y)
                } else {
                    self.eval(*n)
                }
            }
            Node::Block(items) => {
                for i in items {
                    self.eval(*i)?;
                }
            }
            Node::Print(args) => {
                if args.is_empty() {
                    self.out.write(&self.load(&Place::Field(0))?.text(b)?)?;
                }
                let mut values = td_alloc::BudgetVec::with_capacity(b, args.len())?;
                for arg in args {
                    values.try_push(self.string(*arg)?)?;
                }
                for (j, s) in values.iter().enumerate() {
                    if j > 0 {
                        self.out.write(&self.var("OFS")?.text(b)?)?;
                    }
                    self.out.write(s)?;
                }
                self.out.write(&self.var("ORS")?.text(b)?)?;
            }
            Node::If(t, y, n) => {
                if self.eval(*t)?.truth() {
                    self.eval(*y)?;
                } else if let Some(i) = n {
                    self.eval(*i)?;
                }
            }
            Node::Loop(init, t, step, body) => {
                if let Some(i) = init {
                    self.eval(*i)?;
                }
                while self.test(*t)? {
                    match self.eval(*body) {
                        Ok(_) | Err(Error::Continue) => (),
                        Err(Error::Break) => break,
                        Err(e) => return Err(e),
                    }
                    if let Some(i) = step {
                        self.eval(*i)?;
                    }
                }
            }
            Node::Control(op, v) => {
                let value = v.map(|i| self.eval(i)).transpose()?;
                return Err(match *op {
                    "next" => Error::Next,
                    "break" => Error::Break,
                    "continue" => Error::Continue,
                    "return" => {
                        self.returned = value.unwrap_or(Value::Empty);
                        Error::Return
                    }
                    "exit" => {
                        if let Some(val) = value {
                            self.status = val.num() as i64 as u8;
                        }
                        Error::Exit
                    }
                    _ => Error::Syntax,
                });
            }
        }
        Ok(Value::Empty)
    }

    fn binary(&mut self, op: &str, l: Id, r: Id) -> Result<Value> {
        let b = self.b;
        if matches!(op, "=" | "+=" | "-=" | "*=" | "/=" | "%=") {
            let p = self.place(l)?;
            let mut value = self.eval(r)?;
            if op != "=" {
                value = arithmetic(op.trim_end_matches('='), self.load(&p)?.num(), value.num())?;
            }
            self.store(p, value.copy()?)?;
            return Ok(value);
        }
        let lhs = self.eval(l)?;
        match op {
            "&&" => return Ok(Value::boolean(lhs.truth() && self.eval(r)?.truth())),
            "||" => return Ok(Value::boolean(lhs.truth() || self.eval(r)?.truth())),
            "~" | "!~" => {
                let matched = matches_regex(&lhs.text(b)?, &self.pattern(r)?)?;
                return Ok(Value::boolean(matched.truth() == (op == "~")));
            }
            _ => (),
        }
        let rhs = self.eval(r)?;
        match op {
            "cat" => {
                let mut s = lhs.text(b)?;
                s.try_extend_from_slice(&rhs.text(b)?)?;
                Ok(Value::Text(s, false))
            }
            "==" | "!=" | "<" | ">" | "<=" | ">=" => {
                let ord = if let (Some(x), Some(y)) = (lhs.numeric(), rhs.numeric()) {
                    x.partial_cmp(&y).ok_or(Error::InvalidArgument)?
                } else {
                    lhs.text(b)?.as_slice().cmp(&rhs.text(b)?)
                };
                Ok(Value::boolean(match op {
                    "==" => ord.is_eq(),
                    "!=" => ord.is_ne(),
                    "<" => ord.is_lt(),
                    ">" => ord.is_gt(),
                    "<=" => ord.is_le(),
                    _ => ord.is_ge(),
                }))
            }
            _ => arithmetic(op, lhs.num(), rhs.num()),
        }
    }
    fn pattern(&mut self, id: Id) -> Result<Bytes> {
        if let Node::Pattern(s) = self.node(id)? {
            bytes(self.b, s)
        } else {
            self.string(id)
        }
    }
    // A record scanner commonly calls length($0) and substr($0,i,1) per byte.
    // Avoid copying the entire record for either operation.
    fn record_bytes(&self) -> &[u8] {
        match self.fields.first() {
            Some(Value::Text(s, _)) => s,
            _ => b"",
        }
    }
    fn operand(&self, id: Id) -> Result<&'a Node<'a>> {
        match self.node(id)? {
            Node::Group(inner) => self.node(*inner),
            node => Ok(node),
        }
    }
    fn current_record(&self, id: Id) -> Result<bool> {
        Ok(matches!(self.operand(id)?, Node::Field(n) if matches!(self.node(*n)?, Node::Num(0.))))
    }
    fn call(&mut self, name: &str, args: &[Id]) -> Result<Value> {
        let b = self.b;
        match (name, args) {
            ("length", []) => Ok(Value::Num(self.record_bytes().len() as f64)),
            ("length", [i]) if self.current_record(*i)? => {
                Ok(Value::Num(self.record_bytes().len() as f64))
            }
            ("length", [i]) => Ok(Value::Num(self.string(*i)?.len() as f64)),
            ("int", [i]) => {
                let n = self.eval(*i)?.num();
                Ok(Value::Num(if n.abs() >= (1u64 << 52) as f64 {
                    n
                } else {
                    n as i64 as f64
                }))
            }
            ("tolower" | "toupper", [i]) => {
                let mut s = self.string(*i)?;
                if name == "tolower" {
                    s.make_ascii_lowercase()
                } else {
                    s.make_ascii_uppercase()
                }
                Ok(Value::Text(s, false))
            }
            ("substr", [i, start] | [i, start, _]) => {
                let direct = self.current_record(*i)?
                    && matches!(self.operand(*start)?, Node::Var(_) | Node::Num(_))
                    && match args.get(2) {
                        Some(n) => matches!(self.node(*n)?, Node::Num(_)),
                        None => true,
                    };
                let owned = if direct { None } else { Some(self.string(*i)?) };
                let start = self.eval(*start)?.num() as usize;
                let count = if let Some(n) = args.get(2) {
                    self.eval(*n)?.num() as usize
                } else {
                    usize::MAX
                };
                let s = owned.as_deref().unwrap_or_else(|| self.record_bytes());
                let from = start.saturating_sub(1).min(s.len());
                Ok(Value::Text(
                    bytes(
                        b,
                        s.get(from..from.saturating_add(count).min(s.len()))
                            .ok_or(Error::InvalidArgument)?,
                    )?,
                    false,
                ))
            }
            ("index", [i, j]) => {
                let s = self.string(*i)?;
                let part = self.string(*j)?;
                let pos = if part.is_empty() {
                    1
                } else {
                    s.windows(part.len())
                        .position(|v| v == part.as_slice())
                        .map_or(0, |p| p + 1)
                };
                Ok(Value::Num(pos as f64))
            }
            ("sub" | "gsub", [i, j] | [i, j, _]) => {
                let re = regex(&self.pattern(*i)?)?;
                let replacement = self.string(*j)?;
                let p = if let Some(idx) = args.get(2) {
                    self.place(*idx)?
                } else {
                    Place::Field(0)
                };
                let s = self.load(&p)?.text(b)?;
                let mut out = List::new(b)?;
                let (mut n, mut start, mut from) = (0, 0, 0);
                while from <= s.len() {
                    let Some(m) = re.search(&s, from).map_err(|_| Error::InvalidRegex)? else {
                        break;
                    };
                    let empty = m.start() == m.end();
                    from = m.end() + usize::from(empty);
                    if empty && n != 0 && m.start() == start {
                        continue;
                    }
                    out.try_extend_from_slice(s.get(start..m.start()).ok_or(Error::InvalidRegex)?)?;
                    let mut iter = replacement.iter().copied().peekable();
                    while let Some(c) = iter.next() {
                        match c {
                            b'&' => out.try_extend_from_slice(
                                s.get(m.start()..m.end()).ok_or(Error::InvalidRegex)?,
                            )?,
                            b'\\' => out.try_push(
                                iter.next_if(|v| matches!(v, b'&' | b'\\')).unwrap_or(c),
                            )?,
                            _ => out.try_push(c)?,
                        }
                    }
                    start = m.end();
                    n += 1;
                    if name == "sub" {
                        break;
                    }
                }
                if n != 0 {
                    out.try_extend_from_slice(s.get(start..).ok_or(Error::InvalidRegex)?)?;
                    self.store(p, Value::Text(out, false))?;
                }
                Ok(Value::Num(n as f64))
            }
            _ => {
                let f = self
                    .program
                    .functions
                    .iter()
                    .find(|f| f.name == name)
                    .ok_or(Error::UnknownFunction)?;
                if args.len() > f.params.len() {
                    return Err(Error::InvalidArgument);
                }
                let mut scope = Map::new(b)?;
                for (j, param) in f.params.iter().enumerate() {
                    let arg = if let Some(id) = args.get(j) {
                        self.eval(*id)?
                    } else {
                        Value::Empty
                    };
                    scope.try_insert(*param, arg)?;
                }
                let prev = core::mem::replace(&mut self.locals, scope);
                let result = self.eval(f.body);
                self.locals = prev;
                match result {
                    Err(Error::Return) => Ok(core::mem::replace(&mut self.returned, Value::Empty)),
                    Ok(_) => Ok(Value::Empty),
                    Err(e) => Err(e),
                }
            }
        }
    }
}

fn field_number(n: f64) -> Result<usize> {
    if !(0.0..=1_000_000.).contains(&n) {
        return Err(Error::InvalidArgument);
    }
    Ok(n as usize)
}

fn matches_regex(s: &[u8], pat: &[u8]) -> Result<Value> {
    Ok(Value::boolean(
        regex(pat)?.is_match(s).map_err(|_| Error::InvalidRegex)?,
    ))
}

fn arithmetic(op: &str, x: f64, y: f64) -> Result<Value> {
    Ok(Value::Num(match op {
        "+" => x + y,
        "-" => x - y,
        "*" => x * y,
        "/" | "%" if y == 0. => return Err(Error::DivisionByZero),
        "/" => x / y,
        "%" => x % y,
        _ => return Err(Error::Syntax),
    }))
}
