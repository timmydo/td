use super::{regex, unescape, Bytes, Error, Result};
use td_alloc::{Budget, BudgetVec as List};

pub type Id = usize;
pub enum Node<'a> {
    Num(f64),
    Text(Bytes),
    Pattern(Bytes),
    Var(&'a str),
    Array(&'a str, Id),
    Field(Id),
    Group(Id),
    Call(&'a str, List<Id>),
    Unary(&'a str, Id),
    Binary(&'a str, Id, Id),
    Cond(Id, Id, Id),
    Block(List<Id>),
    Print(List<Id>),
    If(Id, Id, Option<Id>),
    Loop(Option<Id>, Option<Id>, Option<Id>, Id),
    Control(&'a str, Option<Id>),
}
pub struct Function<'a> {
    pub name: &'a str,
    pub params: List<&'a str>,
    pub body: Id,
}
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Phase {
    Begin,
    Record,
    End,
}
pub struct Rule {
    pub phase: Phase,
    pub pattern: Option<Id>,
    pub action: Id,
}
pub struct Program<'a> {
    pub(super) nodes: List<Node<'a>>,
    pub(super) rules: List<Rule>,
    pub(super) functions: List<Function<'a>>,
}

struct Parser<'a> {
    rest: &'a str,
    token: &'a str,
    token_start: &'a str,
    program: Program<'a>,
    depth: usize,
    print_args: bool,
}

fn name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
}
fn builtin(s: &str) -> bool {
    matches!(
        s,
        "length"
            | "substr"
            | "index"
            | "int"
            | "tolower"
            | "toupper"
            | "sub"
            | "gsub"
            | "atan2"
            | "cos"
            | "sin"
            | "exp"
            | "log"
            | "sqrt"
            | "rand"
            | "srand"
            | "match"
            | "split"
            | "sprintf"
            | "close"
            | "fflush"
            | "system"
    )
}
fn keyword(s: &str) -> bool {
    matches!(
        s,
        "BEGIN"
            | "END"
            | "if"
            | "for"
            | "while"
            | "function"
            | "break"
            | "continue"
            | "exit"
            | "return"
            | "next"
            | "nextfile"
            | "print"
            | "getline"
            | "delete"
            | "printf"
            | "do"
            | "else"
            | "in"
    )
}
pub fn identifier(s: &str) -> bool {
    !builtin(s)
        && !keyword(s)
        && name(s)
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn quoted(s: &str, delimiter: u8) -> Result<usize> {
    let mut escaped = false;
    for (i, c) in s.bytes().enumerate() {
        if c == b'\n' {
            break;
        }
        if escaped {
            escaped = false
        } else if c == delimiter {
            return Ok(i + 1);
        } else if c == b'\\' {
            escaped = true
        }
    }
    Err(Error::Syntax)
}

fn token_len(s: &str) -> Result<usize> {
    if name(s) {
        return Ok(s
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count());
    }
    if let Some(t) = s.strip_prefix('"') {
        return Ok(1 + quoted(t, b'"')?);
    }
    if s.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        let digits = |c: char| c.is_ascii_digit();
        let mut tail = s.trim_start_matches(digits);
        if let Some(t) = tail.strip_prefix('.') {
            tail = t.trim_start_matches(digits)
        }
        if let Some(t) = tail.strip_prefix(['e', 'E']) {
            tail = t
                .strip_prefix(['+', '-'])
                .unwrap_or(t)
                .trim_start_matches(digits)
        }
        return Ok(s.len() - tail.len());
    }
    for op in [
        "&&", "||", "==", "!=", "<=", ">=", "++", "--", "!~", "+=", "-=", "*=", "/=", "%=",
    ] {
        if s.starts_with(op) {
            return Ok(2);
        }
    }
    Ok(s.chars().next().map_or(0, char::len_utf8))
}

impl<'a> Program<'a> {
    pub fn parse(b: &Budget, source: &'a str) -> Result<Self> {
        let mut p = Parser {
            rest: source,
            token: "",
            token_start: "",
            depth: 0,
            print_args: false,
            program: Self {
                nodes: List::new(b)?,
                rules: List::new(b)?,
                functions: List::new(b)?,
            },
        };
        p.advance()?;
        p.separators()?;
        while !p.token.is_empty() {
            if p.take("function")? {
                let name = p.ident()?;
                p.need("(")?;
                let mut params = List::new(b)?;
                if p.token != ")" {
                    loop {
                        let param = p.ident()?;
                        if params.contains(&param) {
                            return Err(Error::Syntax);
                        }
                        params.try_push(param)?;
                        if !p.take(",")? {
                            break;
                        }
                    }
                }
                p.need(")")?;
                p.lines()?;
                let body = p.block()?;
                if p.program.functions.iter().any(|f| f.name == name) {
                    return Err(Error::Syntax);
                }
                p.program
                    .functions
                    .try_push(Function { name, params, body })?;
            } else {
                let phase = if p.take("BEGIN")? {
                    Phase::Begin
                } else if p.take("END")? {
                    Phase::End
                } else {
                    Phase::Record
                };
                let pattern = if phase == Phase::Record && p.token != "{" {
                    Some(p.expr(0)?)
                } else {
                    None
                };
                let action = if p.token == "{" {
                    p.block()?
                } else if pattern.is_some() && p.at_end() {
                    p.node(Node::Print(List::new(b)?))?
                } else {
                    return Err(Error::Syntax);
                };
                p.program.rules.try_push(Rule {
                    phase,
                    pattern,
                    action,
                })?;
            }
            p.separators()?;
        }
        Ok(p.program)
    }
}

impl<'a> Parser<'a> {
    fn budget(&self) -> &Budget {
        self.program.nodes.budget()
    }
    fn assignable(&self, id: Id) -> bool {
        matches!(
            self.program.nodes.get(id),
            Some(Node::Var(_) | Node::Field(_) | Node::Array(..))
        )
    }
    fn grouped(&mut self, id: Id) -> Result<Id> {
        if self.assignable(id) {
            self.node(Node::Group(id))
        } else {
            Ok(id)
        }
    }
    fn node(&mut self, n: Node<'a>) -> Result<Id> {
        match &n {
            Node::Binary("=" | "+=" | "-=" | "*=" | "/=" | "%=", target, _)
            | Node::Unary("++" | "--" | "post++" | "post--", target)
                if !self.assignable(*target) =>
            {
                return Err(Error::Syntax);
            }
            _ => {}
        }
        let id = self.program.nodes.len();
        self.program.nodes.try_push(n)?;
        Ok(id)
    }
    fn advance(&mut self) -> Result<&'a str> {
        let old = self.token;
        loop {
            self.rest = self.rest.trim_start_matches([' ', '\t', '\r']);
            if let Some(t) = self.rest.strip_prefix("\\\n") {
                self.rest = t;
                continue;
            }
            if self.rest.starts_with('#') {
                self.rest = self
                    .rest
                    .find('\n')
                    .and_then(|i| self.rest.get(i..))
                    .unwrap_or("")
            }
            break;
        }
        self.token_start = self.rest;
        (self.token, self.rest) = self
            .rest
            .split_at_checked(token_len(self.rest)?)
            .ok_or(Error::Syntax)?;
        Ok(old)
    }
    fn ident(&mut self) -> Result<&'a str> {
        if identifier(self.token) {
            self.advance()
        } else {
            Err(Error::Syntax)
        }
    }
    fn take(&mut self, s: &str) -> Result<bool> {
        if self.token == s {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
    fn need(&mut self, s: &str) -> Result<()> {
        if self.take(s)? {
            Ok(())
        } else {
            Err(Error::Syntax)
        }
    }
    fn lines(&mut self) -> Result<()> {
        while self.take("\n")? {}
        Ok(())
    }
    fn separators(&mut self) -> Result<()> {
        while matches!(self.token, "\n" | ";") {
            self.advance()?;
        }
        Ok(())
    }
    fn at_end(&self) -> bool {
        matches!(self.token, "" | ";" | "\n" | "}")
    }
    fn nested(&mut self, f: impl FnOnce(&mut Self) -> Result<Id>) -> Result<Id> {
        if self.depth >= 64 {
            return Err(Error::Depth);
        }
        self.depth += 1;
        let id = f(self)?;
        self.depth -= 1;
        Ok(id)
    }
    fn block(&mut self) -> Result<Id> {
        self.need("{")?;
        let mut items = List::new(self.budget())?;
        self.separators()?;
        while !self.take("}")? {
            items.try_push(self.statement()?)?;
            self.separators()?;
        }
        self.node(Node::Block(items))
    }
    fn parens(&mut self) -> Result<Id> {
        self.need("(")?;
        let printing = core::mem::take(&mut self.print_args);
        let id = self.expr(0)?;
        self.print_args = printing;
        self.need(")")?;
        Ok(id)
    }
    fn optional(&mut self, end: &str) -> Result<Option<Id>> {
        let id = if self.token == end {
            None
        } else {
            Some(self.expr(0)?)
        };
        self.need(end)?;
        Ok(id)
    }
    fn statement(&mut self) -> Result<Id> {
        self.lines()?;
        self.nested(|p| {
            if p.take(";")? {
                return p.node(Node::Block(List::new(p.budget())?));
            }
            if p.token == "{" {
                return p.block();
            }
            if p.take("if")? {
                let test = p.parens()?;
                let yes = p.statement()?;
                p.lines()?;
                let no = if p.take("else")? {
                    Some(p.statement()?)
                } else {
                    None
                };
                return p.node(Node::If(test, yes, no));
            }
            if matches!(p.token, "for" | "while") {
                let (init, test, step) = if p.advance()? == "for" {
                    p.need("(")?;
                    (p.optional(";")?, p.optional(";")?, p.optional(")")?)
                } else {
                    (None, Some(p.parens()?), None)
                };
                let body = p.statement()?;
                return p.node(Node::Loop(init, test, step, body));
            }
            let id = if p.take("print")? {
                let args = if p.at_end() {
                    List::new(p.budget())?
                } else {
                    p.print_args = true;
                    let args = p.print_list()?;
                    p.print_args = false;
                    args
                };
                p.node(Node::Print(args))?
            } else if matches!(p.token, "next" | "exit" | "break" | "continue" | "return") {
                let op = p.advance()?;
                let v = if !p.at_end() && matches!(op, "exit" | "return") {
                    Some(p.expr(0)?)
                } else {
                    None
                };
                p.node(Node::Control(op, v))?
            } else {
                p.expr(0)?
            };
            if !p.at_end() {
                return Err(Error::Syntax);
            }
            p.take(";")?;
            Ok(id)
        })
    }
    fn print_list(&mut self) -> Result<List<Id>> {
        if !self.take("(")? {
            return self.args();
        }
        self.print_args = false;
        let mut args = self.args()?;
        self.need(")")?;
        self.print_args = true;
        // A single parenthesized expression may start a longer expression.
        if let [first] = &mut *args {
            let grouped = self.grouped(*first)?;
            *first = self.tail(grouped, 0)?;
            while self.take(",")? {
                self.lines()?;
                args.try_push(self.expr(0)?)?;
            }
        }
        Ok(args)
    }
    fn args(&mut self) -> Result<List<Id>> {
        let mut args = List::new(self.budget())?;
        loop {
            self.lines()?;
            args.try_push(self.expr(0)?)?;
            if !self.take(",")? {
                return Ok(args);
            }
        }
    }
    fn primary(&mut self) -> Result<Id> {
        if matches!(self.token, "/" | "/=") {
            let rest = self.token_start.strip_prefix('/').ok_or(Error::Syntax)?;
            let (s, tail) = rest
                .split_at_checked(quoted(rest, b'/')?)
                .ok_or(Error::Syntax)?;
            self.rest = tail;
            self.advance()?;
            let pat = unescape(
                self.budget(),
                s.strip_suffix('/').ok_or(Error::Syntax)?.as_bytes(),
                true,
            )?;
            regex(&pat)?;
            return self.node(Node::Pattern(pat));
        }
        if self.token == "(" {
            let id = self.parens()?;
            return self.grouped(id);
        }
        let adjacent = self.rest.trim_start_matches("\\\n").starts_with('(');
        let t = self.advance()?;
        let n = match t {
            "$" => Node::Field(self.expr(12)?),
            "-" | "+" | "!" | "++" | "--" => Node::Unary(t, self.expr(10)?),
            _ if keyword(t) => return Err(Error::Syntax),
            _ if name(t) => {
                if (adjacent || builtin(t)) && self.take("(")? {
                    let printing = core::mem::take(&mut self.print_args);
                    let args = if self.token == ")" {
                        List::new(self.budget())?
                    } else {
                        self.args()?
                    };
                    self.need(")")?;
                    self.print_args = printing;
                    Node::Call(t, args)
                } else if builtin(t) && t != "length" {
                    return Err(Error::Syntax);
                } else if self.take("[")? {
                    if builtin(t) {
                        return Err(Error::Syntax);
                    }
                    let printing = core::mem::take(&mut self.print_args);
                    let key = self.expr(0)?;
                    self.need("]")?;
                    self.print_args = printing;
                    Node::Array(t, key)
                } else if t == "length" {
                    Node::Call(t, List::new(self.budget())?)
                } else {
                    Node::Var(t)
                }
            }
            _ if t.starts_with('"') => Node::Text(unescape(
                self.budget(),
                t.get(1..t.len() - 1).ok_or(Error::Syntax)?.as_bytes(),
                false,
            )?),
            _ => Node::Num(t.parse().map_err(|_| Error::Syntax)?),
        };
        self.node(n)
    }
    fn expr(&mut self, min: u8) -> Result<Id> {
        self.nested(|p| {
            let left = p.primary()?;
            p.tail(left, min)
        })
    }
    fn tail(&mut self, mut left: Id, min: u8) -> Result<Id> {
        loop {
            let op = self.token;
            // Unparenthesized > in print is redirection, not a comparison.
            if self.print_args && op == ">" {
                return Err(Error::Syntax);
            }
            let prec = match op {
                "=" | "+=" | "-=" | "*=" | "/=" | "%=" => 1,
                "?" => 2,
                "||" => 3,
                "&&" => 4,
                "~" | "!~" => 5,
                "==" | "!=" | "<" | ">" | "<=" | ">=" => 6,
                "+" | "-" => 8,
                "*" | "/" | "%" => 9,
                "++" | "--" if self.assignable(left) => 11,
                "++" | "--" => 7,
                "(" | "$" | "!" => 7,
                _ if name(op)
                    || op.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '"' | '.')) =>
                {
                    7
                }
                _ => break,
            };
            if prec < min {
                break;
            }
            if prec != 7 {
                self.advance()?;
            }
            if prec == 11 {
                left = self.node(Node::Unary(
                    if op == "++" { "post++" } else { "post--" },
                    left,
                ))?;
            } else if op == "?" {
                let yes = self.expr(0)?;
                self.need(":")?;
                let no = self.expr(1)?;
                left = self.node(Node::Cond(left, yes, no))?;
            } else {
                if matches!(op, "||" | "&&") {
                    self.lines()?;
                }
                let right = self.expr(if prec == 1 { 1 } else { prec + 1 })?;
                left = self.node(Node::Binary(
                    if prec == 7 { "cat" } else { op },
                    left,
                    right,
                ))?;
            }
        }
        Ok(left)
    }
}
