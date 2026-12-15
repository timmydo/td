//! Seeded generators: random programs of the subset printed and parsed
//! again to the same tree, noise that must not panic and must cost work
//! linear in its length, and the nesting and memory bounds.

use super::tree::{dump, print, same};
use super::{err, ok, parse, parse_with, Parsed};
use crate::{parse_script, Ast, ParseErrorKind as K, ParseOptions, Scratch, MAX_NESTING};
use td_alloc::Budget;

/// xorshift64*, as the lexer's generators use.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const REFS: &[&str] = &["a", "b", "c", "o", "f", "x0", "async", "of"];
const NUMBERS: &[&str] = &[
    "0", "1", "42", "3.14", ".5", "5.", "1e3", "2E-7", "0x1F", "0o17", "0b101", "1_000", "7n",
    "0xffn", "1e999",
];
const STRINGS: &[&str] = &[
    "''",
    "\"\"",
    "'a'",
    "\"b c\"",
    "'\\n\\t'",
    "'\\x41\\u0042\\u{1F600}'",
    "\"\\\"\"",
    "'\\\\'",
    "'\\\n'",
];
const REGEXPS: &[&str] = &[
    "/a/",
    "/[/]/g",
    "/\\//i",
    "/a+b*?/gimsy",
    "/x/u",
    "/x/dv",
    "/=/",
];
const PIECES: &[&str] = &[
    "", "a", "\\n", "x y", "\\u0041", "\\`", "$", "{", "\\${", "\n",
];
const NAMES: &[&str] = &["p", "q", "if", "class", "get", "set", "new", "of", "length"];
const BINARY: &[&str] = &[
    "+",
    "-",
    "*",
    "/",
    "%",
    "**",
    "<<",
    ">>",
    ">>>",
    "<",
    ">",
    "<=",
    ">=",
    "==",
    "!=",
    "===",
    "!==",
    "&",
    "|",
    "^",
    "&&",
    "||",
    "in",
    "instanceof",
];
const ASSIGN: &[&str] = &[
    "=", "+=", "-=", "*=", "/=", "%=", "**=", "<<=", ">>=", ">>>=", "&=", "|=", "^=", "&&=", "||=",
    "??=",
];
const UNARY: &[&str] = &["! ", "~ ", "+ ", "- ", "typeof ", "void "];

/// A generator of valid programs of the subset. Declared names are
/// fresh, so no declaration conflicts; jumps are emitted only where
/// they have a target.
struct Gen {
    rng: Rng,
    fresh: u32,
    loops: u32,
    breakables: u32,
    labels: Vec<(String, bool)>,
    function: bool,
    plain_function: bool,
}

/// A statement's text, and whether its `;` may be left to automatic
/// insertion.
struct Stmt {
    text: String,
    asi: bool,
}

impl Gen {
    fn new(seed: u64) -> Gen {
        Gen {
            rng: Rng(seed | 1),
            fresh: 0,
            loops: 0,
            breakables: 0,
            labels: Vec::new(),
            function: false,
            plain_function: false,
        }
    }

    fn name(&mut self, prefix: &str) -> String {
        self.fresh += 1;
        format!("{prefix}{}", self.fresh)
    }

    fn space(&mut self) -> &'static str {
        match self.rng.below(8) {
            0 => " /* c */ ",
            1 => "  ",
            2 => "\t",
            _ => " ",
        }
    }

    fn program(&mut self) -> String {
        let mut out = String::new();
        if self.rng.one_in(6) {
            out.push_str("'use strict';\n");
        }
        let n = self.rng.below(6) + 1;
        let stmts: Vec<Stmt> = (0..n).map(|_| self.stmt(3, true)).collect();
        join(&mut self.rng, &stmts, &mut out);
        out
    }

    fn block(&mut self, depth: u32) -> String {
        let n = self.rng.below(4);
        let stmts: Vec<Stmt> = (0..n).map(|_| self.stmt(depth, true)).collect();
        let mut out = "{\n".to_string();
        join(&mut self.rng, &stmts, &mut out);
        out.push('}');
        out
    }

    fn function_body(&mut self, depth: u32, plain: bool) -> String {
        let saved = (
            self.loops,
            self.breakables,
            std::mem::take(&mut self.labels),
            self.function,
            self.plain_function,
        );
        self.loops = 0;
        self.breakables = 0;
        self.function = true;
        self.plain_function = plain || self.plain_function;
        let mut out = "{\n".to_string();
        if self.rng.one_in(5) {
            out.push_str("\"use strict\";\n");
        }
        let n = self.rng.below(4);
        let stmts: Vec<Stmt> = (0..n).map(|_| self.stmt(depth, true)).collect();
        join(&mut self.rng, &stmts, &mut out);
        out.push('}');
        (
            self.loops,
            self.breakables,
            self.labels,
            self.function,
            self.plain_function,
        ) = saved;
        out
    }

    fn params(&mut self) -> String {
        let n = self.rng.below(4);
        let names: Vec<String> = (0..n).map(|_| self.name("p")).collect();
        let trailing = if n > 0 && self.rng.one_in(4) { "," } else { "" };
        format!("({}{trailing})", names.join(", "))
    }

    fn stmt(&mut self, depth: u32, item: bool) -> Stmt {
        let simple = |text: String| Stmt { text, asi: true };
        let compound = |text: String| Stmt { text, asi: false };
        if depth == 0 {
            return simple(format!("{};", self.statement_expression(0)));
        }
        let d = depth - 1;
        match self.rng.below(20) {
            0 | 1 => simple(format!("{};", self.statement_expression(d))),
            2 => {
                let kind = if item {
                    self.rng.pick(&["var", "let", "const"])
                } else {
                    "var"
                };
                let n = self.rng.below(3) + 1;
                let parts: Vec<String> = (0..n)
                    .map(|_| {
                        let name = self.name("v");
                        if kind == "const" || self.rng.one_in(2) {
                            format!("{name} = {}", self.expr(d))
                        } else {
                            name
                        }
                    })
                    .collect();
                simple(format!("{kind} {};", parts.join(", ")))
            }
            3 => {
                let test = self.expression(d);
                let then = self.stmt(d, false).text;
                if self.rng.one_in(2) {
                    let alt = self.stmt(d, false).text;
                    compound(format!("if ({test}) {then}\nelse {alt}"))
                } else {
                    compound(format!("if ({test}) {then}"))
                }
            }
            4 => {
                let init = match self.rng.below(5) {
                    0 => String::new(),
                    1 => format!("var {} = {}", self.name("v"), self.operand(d)),
                    2 => format!("let {} = 0, {}", self.name("v"), self.name("v")),
                    3 => format!("const {} = 1", self.name("v")),
                    _ => format!("{} = {}", self.target(), self.operand(d)),
                };
                let test = if self.rng.one_in(3) {
                    String::new()
                } else {
                    self.expression(d)
                };
                let update = if self.rng.one_in(3) {
                    String::new()
                } else {
                    self.expression(d)
                };
                let body = self.loop_body(d);
                compound(format!("for ({init}; {test}; {update}) {body}"))
            }
            5 => {
                let left = match self.rng.below(5) {
                    0 => format!("var {}", self.name("v")),
                    1 => format!("let {}", self.name("v")),
                    2 => format!("const {}", self.name("v")),
                    3 => "o.p".to_string(),
                    _ => self.target(),
                };
                let right = self.expression(d);
                let body = self.loop_body(d);
                if self.rng.one_in(2) {
                    compound(format!("for ({left} in {right}) {body}"))
                } else {
                    compound(format!("for ({left} of ({right})) {body}"))
                }
            }
            6 => {
                let test = self.expression(d);
                let body = self.loop_body(d);
                compound(format!("while ({test}) {body}"))
            }
            7 => {
                let body = self.loop_body(d);
                let test = self.expression(d);
                simple(format!("do {body}\nwhile ({test});"))
            }
            8 => compound(self.block(d)),
            9 if item => {
                let name = self.name("fn");
                let params = self.params();
                let body = self.function_body(d, true);
                compound(format!("function {name}{params} {body}"))
            }
            10 if self.function => {
                if self.rng.one_in(3) {
                    simple("return;".into())
                } else {
                    simple(format!("return {};", self.expression(d)))
                }
            }
            11 if self.breakables > 0 || !self.labels.is_empty() => {
                let label = if self.labels.is_empty() || (self.breakables > 0 && self.rng.one_in(2))
                {
                    String::new()
                } else {
                    let i = self.rng.below(self.labels.len());
                    format!(" {}", self.labels[i].0)
                };
                simple(format!("break{label};"))
            }
            12 if self.loops > 0 => {
                let loop_labels: Vec<String> = self
                    .labels
                    .iter()
                    .filter(|(_, l)| *l)
                    .map(|(n, _)| n.clone())
                    .collect();
                if loop_labels.is_empty() || self.rng.one_in(2) {
                    simple("continue;".into())
                } else {
                    let i = self.rng.below(loop_labels.len());
                    simple(format!("continue {};", loop_labels[i]))
                }
            }
            13 => simple(format!("throw {};", self.expression(d))),
            14 => {
                let block = self.block(d);
                let text = match self.rng.below(4) {
                    0 => format!("try {block} finally {}", self.block(d)),
                    1 => format!("try {block} catch {}", self.block(d)),
                    2 => format!(
                        "try {block} catch ({}) {} finally {}",
                        self.name("e"),
                        self.block(d),
                        self.block(d)
                    ),
                    _ => format!("try {block} catch ({}) {}", self.name("e"), self.block(d)),
                };
                compound(text)
            }
            15 => {
                let disc = self.expression(d);
                self.breakables += 1;
                let mut out = format!("switch ({disc}) {{\n");
                let n = self.rng.below(4);
                let default_at = self.rng.below(n + 2);
                for i in 0..n {
                    if i == default_at {
                        out.push_str("default:\n");
                    } else {
                        out.push_str(&format!("case {}:\n", self.expression(d)));
                    }
                    let m = self.rng.below(3);
                    let stmts: Vec<Stmt> = (0..m).map(|_| self.stmt(d, true)).collect();
                    join(&mut self.rng, &stmts, &mut out);
                }
                self.breakables -= 1;
                out.push('}');
                compound(out)
            }
            16 => {
                let label = self.name("L");
                let is_loop = self.rng.one_in(2);
                self.labels.push((label.clone(), is_loop));
                let body = if is_loop {
                    let test = self.expression(d);
                    let body = self.loop_body(d);
                    format!("while ({test}) {body}")
                } else {
                    self.stmt(d, false).text
                };
                self.labels.pop();
                compound(format!("{label}: {body}"))
            }
            17 => simple(";".into()),
            18 => simple("debugger;".into()),
            _ => simple(format!("{};", self.statement_expression(d))),
        }
    }

    fn loop_body(&mut self, d: u32) -> String {
        self.loops += 1;
        self.breakables += 1;
        let body = self.stmt(d, false).text;
        self.loops -= 1;
        self.breakables -= 1;
        body
    }

    /// An expression that may begin an ExpressionStatement.
    fn statement_expression(&mut self, d: u32) -> String {
        let e = self.expression(d);
        let risky = ["{", "function", "let", "async", "class"]
            .iter()
            .any(|p| e.starts_with(p));
        if risky {
            format!("({e})")
        } else {
            e
        }
    }

    /// An Expression: an AssignmentExpression or a comma list of them.
    fn expression(&mut self, d: u32) -> String {
        if self.rng.one_in(6) {
            format!("{}, {}", self.expr(d), self.expr(d))
        } else {
            self.expr(d)
        }
    }

    /// An AssignmentExpression.
    fn expr(&mut self, d: u32) -> String {
        if d == 0 {
            return self.operand(0);
        }
        let d = d - 1;
        match self.rng.below(9) {
            0 | 1 => self.chain(d),
            2 => {
                let target = self.target();
                let op = self.rng.pick(ASSIGN);
                format!("{target} {op} {}", self.expr(d))
            }
            3 => format!("{} ? {} : {}", self.chain(d), self.expr(d), self.expr(d)),
            4 => {
                let params = self.params();
                if self.rng.one_in(2) {
                    let body = self.function_body(d, false);
                    format!("{params} => {body}")
                } else {
                    let body = self.expr(d);
                    let body = if body.starts_with('{') {
                        format!("({body})")
                    } else {
                        body
                    };
                    format!("{params} =>{}{body}", self.space())
                }
            }
            5 => {
                let name = self.name("q");
                format!("{name} => {name}")
            }
            6 => {
                let op = self.rng.pick(UNARY);
                format!("{op}{}", self.operand(d))
            }
            _ => self.operand(d),
        }
    }

    /// A chain of binary operators over operands; `??` never beside `||`
    /// or `&&`, and a unary operand before `**` parenthesized.
    fn chain(&mut self, d: u32) -> String {
        let n = self.rng.below(4) + 1;
        let coalesce = self.rng.one_in(4);
        let mut out = String::new();
        let mut left_unary = false;
        let first = if self.rng.one_in(5) {
            left_unary = true;
            format!("{}{}", self.rng.pick(UNARY), self.operand(d))
        } else {
            self.operand(d)
        };
        let mut pending = first;
        for _ in 0..n {
            let mut op = if coalesce && self.rng.one_in(2) {
                "??"
            } else {
                self.rng.pick(BINARY)
            };
            if coalesce && (op == "||" || op == "&&") {
                op = "|";
            }
            if op == "**" && left_unary {
                pending = format!("({pending})");
            }
            out.push_str(&pending);
            out.push_str(self.space());
            out.push_str(op);
            out.push(' ');
            left_unary = false;
            pending = if self.rng.one_in(5) {
                left_unary = true;
                format!("{}{}", self.rng.pick(UNARY), self.operand(d))
            } else {
                self.operand(d)
            };
        }
        out.push_str(&pending);
        out
    }

    /// Something assignable.
    fn target(&mut self) -> String {
        match self.rng.below(4) {
            0 => format!("o.{}", self.rng.pick(NAMES)),
            1 => "o[0]".to_string(),
            2 => "(a)".to_string(),
            _ => self.rng.pick(&["a", "b", "c", "x0"]).to_string(),
        }
    }

    /// A LeftHandSideExpression or UpdateExpression: a primary with
    /// suffixes.
    fn operand(&mut self, d: u32) -> String {
        if self.rng.one_in(12) {
            let op = self.rng.pick(&["++", "--"]);
            return format!("{op}{}", self.target());
        }
        if self.rng.one_in(12) {
            let t = self.target();
            return format!("{t}{}", self.rng.pick(&["++", "--"]));
        }
        if self.rng.one_in(10) {
            let callee = self.rng.pick(&["X", "a.b", "a[0]", "(f())"]);
            if self.rng.one_in(2) {
                return format!("new {callee}");
            }
            let args = self.args(d);
            return format!("new {callee}{args}");
        }
        let (mut out, mut can_tag) = self.primary(d);
        let mut chain = false;
        let n = if d == 0 { 0 } else { self.rng.below(4) };
        for _ in 0..n {
            match self.rng.below(7) {
                0 => out.push_str(&format!(" .{}", self.rng.pick(NAMES))),
                1 => out.push_str(&format!("[{}]", self.expression(d - 1))),
                2 => out.push_str(&self.args(d - 1)),
                3 if can_tag && !chain => out.push_str(&self.template(d - 1)),
                4 => {
                    chain = true;
                    out.push_str(&format!("?.{}", self.rng.pick(NAMES)));
                }
                5 => {
                    chain = true;
                    out.push_str(&format!("?.({})", self.expr(d - 1)));
                }
                _ => {
                    chain = true;
                    out.push_str(&format!("?.[{}]", self.expr(d - 1)));
                }
            }
            can_tag = true;
        }
        out
    }

    fn args(&mut self, d: u32) -> String {
        let n = self.rng.below(3);
        let items: Vec<String> = (0..n).map(|_| self.expr(d)).collect();
        format!("({})", items.join(", "))
    }

    fn template(&mut self, d: u32) -> String {
        let n = self.rng.below(3);
        let mut out = format!("`{}", self.rng.pick(PIECES));
        for _ in 0..n {
            out.push_str(&format!(
                "${{{}}}{}",
                self.expression(d),
                self.rng.pick(PIECES)
            ));
        }
        out.push('`');
        out
    }

    /// A PrimaryExpression, and whether a member suffix may follow it
    /// directly (a number may not be followed by a template tag here
    /// for no reason but readability; all others may).
    fn primary(&mut self, d: u32) -> (String, bool) {
        let leaf = d == 0;
        let choice = if leaf {
            self.rng.below(8)
        } else {
            self.rng.below(16)
        };
        let text = match choice {
            0 | 1 => self.rng.pick(REFS).to_string(),
            2 => self.rng.pick(NUMBERS).to_string(),
            3 => self.rng.pick(STRINGS).to_string(),
            4 => self.rng.pick(REGEXPS).to_string(),
            5 => self
                .rng
                .pick(&["this", "null", "true", "false"])
                .to_string(),
            6 if self.plain_function => "new.target".to_string(),
            7 => self.template(0),
            8 => format!("({})", self.expression(d - 1)),
            9 => {
                let n = self.rng.below(4);
                let mut out = "[".to_string();
                for i in 0..n {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    if !self.rng.one_in(4) {
                        out.push_str(&self.expr(d - 1));
                    }
                }
                if self.rng.one_in(3) {
                    out.push(',');
                }
                out.push(']');
                out
            }
            10 | 11 => {
                let n = self.rng.below(4);
                let props: Vec<String> = (0..n).map(|_| self.property(d - 1)).collect();
                let trailing = if n > 0 && self.rng.one_in(3) { "," } else { "" };
                format!("{{{}{trailing}}}", props.join(", "))
            }
            12 => {
                let name = if self.rng.one_in(2) {
                    format!(" {}", self.name("g"))
                } else {
                    String::new()
                };
                let params = self.params();
                let body = self.function_body(d - 1, true);
                format!("(function{name}{params} {body})")
            }
            13 => self.template(d - 1),
            _ => self.rng.pick(REFS).to_string(),
        };
        (text, true)
    }

    fn property(&mut self, d: u32) -> String {
        let key = match self.rng.below(5) {
            0 => format!("'{}'", self.rng.pick(NAMES)),
            1 => self.rng.pick(&["1", "0x2", "3n", ".5"]).to_string(),
            2 => format!("[{}]", self.expr(d)),
            _ => self.rng.pick(NAMES).to_string(),
        };
        match self.rng.below(6) {
            0 => format!("get {key}() {}", self.function_body(d, true)),
            1 => {
                let p = self.name("p");
                format!("set {key}({p}) {}", self.function_body(d, true))
            }
            2 => {
                let params = self.params();
                format!("{key}{params} {}", self.function_body(d, true))
            }
            3 => self
                .rng
                .pick(&["a", "b", "get", "set", "async", "of"])
                .to_string(),
            _ => format!("{key}: {}", self.expr(d)),
        }
    }
}

/// Joins statements one to a line, leaving some semicolons to automatic
/// insertion where the next line cannot continue the statement (§12.10).
fn join(rng: &mut Rng, stmts: &[Stmt], out: &mut String) {
    for (i, s) in stmts.iter().enumerate() {
        let next_ok = stmts.get(i + 1).is_none_or(|n| {
            n.text
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        });
        if s.asi && next_ok && s.text.ends_with(';') && s.text != ";" && rng.one_in(3) {
            out.push_str(&s.text[..s.text.len() - 1]);
        } else {
            out.push_str(&s.text);
        }
        out.push('\n');
    }
}

fn parsed(src: &str) -> Parsed {
    match parse(src) {
        Ok(p) => p,
        Err(e) => panic!(
            "{:?} ({}) at {:?} in\n{src}",
            e.kind,
            e.kind.message(),
            src.get(e.span.start as usize..e.span.end as usize)
        ),
    }
}

/// Bounded work: tokens lexed (re-lexes counted) and loop steps grow
/// linearly with the source.
fn assert_linear(p_work: crate::Work, len: usize, src: &str) {
    let len = len as u64 + 2;
    assert!(
        p_work.tokens <= 3 * len,
        "{p_work:?} for {len} bytes: {src:?}"
    );
    assert!(
        p_work.steps <= 24 * len,
        "{p_work:?} for {len} bytes: {src:?}"
    );
    assert!(
        p_work.probes <= 8 * len,
        "{p_work:?} for {len} bytes: {src:?}"
    );
}

/// Each construct that nests, as an opening, a middle and a closing.
const NESTING: &[(&str, &str, &str)] = &[
    ("(", "a", ")"),
    ("[", "a", "]"),
    ("{", "", "}"),
    ("!", "a", ""),
    ("- ", "a", ""),
    ("a = ", "b", ""),
    ("a ? b : ", "c", ""),
    ("a ** ", "b", ""),
    ("new ", "X", ""),
    ("if (a) ", ";", ""),
    ("while (a) ", ";", ""),
    ("x => ", "x", ""),
    ("f(", "a", ")"),
    ("a[", "b", "]"),
    ("`${", "a", "}`"),
    ("function f() {", "", "}"),
    ("if (a) ; else ", ";", ""),
    ("do ", ";", " while (a)"),
    ("for (;;) ", ";", ""),
    ("for (a in b) ", ";", ""),
    ("for (a of b) ", ";", ""),
    ("switch (a) { case 1: ", "", "}"),
    ("a ? ", "b", " : c"),
];

/// Sources nested exactly `n` deep in each way something nests.
fn deepest(n: usize) -> Vec<String> {
    let mut out: Vec<String> = NESTING
        .iter()
        .map(|(open, middle, close)| nested(open, middle, close, n))
        .collect();
    // An object's value and a computed key nest once each, inside the
    // one construct that makes them expressions.
    out.push(format!("({})", nested("{a:", "1", "}", n - 1)));
    out.push(format!("x = {}", nested("{[", "a", "]: 1}", n - 1)));
    let labels: String = (0..n).map(|i| format!("l{i}: ")).collect();
    out.push(format!("{labels};"));
    out
}

// Grammar-based programs print and parse again to the same tree, and the
// printed text is a fixed point (td-js/DESIGN.md, "Testing", "Fuzzing").
#[test]
fn generated_programs_round_trip() {
    let mut programs = 0;
    let mut kinds = std::collections::BTreeSet::new();
    let mut bytes = 0;
    for seed in 0..600u64 {
        let mut gen = Gen::new(0x9E37_79B9_7F4A_7C15 ^ seed.wrapping_mul(0x1000_0000_01B3));
        let src = gen.program();
        let first = parsed(&src);
        assert_linear(first.work, src.len(), &src);
        let printed = print(&first);
        let second = parsed(&printed);
        assert!(
            same(&first, first.root, &second, second.root),
            "round trip changed the tree:\n{src}\n---\n{printed}\n---\n{}\n---\n{}",
            dump(&first, first.root),
            dump(&second, second.root)
        );
        assert_eq!(print(&second), printed, "{src}");
        programs += 1;
        bytes += src.len();
        for i in 0..first.ast.len() {
            let node = first.ast.node(crate::NodeId(i as u32)).unwrap();
            let name = format!("{:?}", node.kind);
            let end = name.find([' ', '(', '{']).unwrap_or(name.len());
            kinds.insert(name[..end].to_string());
            if let crate::Kind::Function(f) = node.kind {
                kinds.insert(format!(
                    "{:?}{}",
                    f.kind,
                    if f.strict { "Strict" } else { "" }
                ));
            }
            if let crate::Kind::Property { kind, .. } = node.kind {
                kinds.insert(format!("Property{kind:?}"));
            }
        }
    }
    assert_eq!(programs, 600);
    assert!(bytes > 600 * 300, "{bytes}");
    // Every kind of node but the cover-only one is generated, and every
    // kind of function and property.
    let expected = [
        "Script",
        "Expression",
        "Declaration",
        "Declarator",
        "Empty",
        "Block",
        "If",
        "For",
        "ForIn",
        "ForOf",
        "While",
        "DoWhile",
        "Continue",
        "Break",
        "Return",
        "Throw",
        "Try",
        "Catch",
        "Switch",
        "Case",
        "Labeled",
        "Debugger",
        "Function",
        "Identifier",
        "Name",
        "This",
        "Null",
        "Boolean",
        "Number",
        "String",
        "BigInt",
        "RegExp",
        "Template",
        "TemplateElement",
        "TaggedTemplate",
        "Array",
        "Hole",
        "Object",
        "Property",
        "Paren",
        "Sequence",
        "Unary",
        "Update",
        "Binary",
        "Assign",
        "Conditional",
        "Call",
        "New",
        "Member",
        "Index",
        "Chain",
        "NewTarget",
        "Declaration",
        "Expression",
        "Arrow",
        "ArrowExpression",
        "Method",
        "Getter",
        "Setter",
        "DeclarationStrict",
        "ArrowStrict",
        "PropertyInit",
        "PropertyShorthand",
        "PropertyMethod",
        "PropertyGet",
        "PropertySet",
    ];
    for kind in expected {
        assert!(kinds.contains(kind), "{kind} never generated: {kinds:?}");
    }
}

// The parser keeps its state on its own stacks: a thread with a small
// Rust stack parses the deepest nesting allowed and the longest chains.
#[test]
fn parser_does_not_recurse() {
    let handle = std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(|| {
            let n = MAX_NESTING as usize;
            let long = 100_000;
            let mut sources = deepest(n);
            sources.extend([
                format!("f{}", "()".repeat(long)),
                format!("f{}", "(a)".repeat(long)),
                format!("a{}", "?.b".repeat(long)),
                format!("({{{}}})", "a, ".repeat(long)),
                format!("({{{}}})", "a: 1, ".repeat(long)),
                format!("var {};", "a, ".repeat(long) + "a"),
                format!("var {};", "a = 1, ".repeat(long) + "a"),
                format!("[{}]", ",".repeat(long)),
                format!("a{}", ", a".repeat(long)),
                format!("a{}", " + a".repeat(long)),
                format!("switch (a) {{ {} }}", "case 1: ".repeat(long)),
                format!("`{}`", "${a}".repeat(long)),
                "a;".repeat(long),
            ]);
            for src in &sources {
                let p = parse(src);
                assert!(p.is_ok(), "{:?}", p.err());
            }
        })
        .unwrap();
    handle.join().unwrap();
}

const FRAGMENTS: &[&str] = &[
    "(",
    ")",
    "{",
    "}",
    "[",
    "]",
    ";",
    ",",
    "=>",
    "a",
    "b",
    "let",
    "var",
    "const",
    "function",
    "if",
    "else",
    "for",
    "in",
    "of",
    "new",
    "`x${",
    "}`",
    "`",
    "/",
    "/re/g",
    "'s'",
    "\"\\07\"",
    "1",
    "010",
    "0x",
    "\n",
    " ",
    "++",
    "--",
    "?.",
    "?",
    ":",
    "=",
    "+=",
    "+",
    "**",
    "-",
    "!",
    "typeof",
    "delete",
    "return",
    "break",
    "continue",
    "l:",
    "'use strict';",
    "async",
    "yield",
    "class",
    "...",
    "#p",
    ".",
    "\\u0061",
    "/*",
    "*/",
    "//",
    "do",
    "while",
    "switch",
    "case",
    "default",
    "try",
    "catch",
    "finally",
    "throw",
    "this",
    "get",
    "set",
    "eval",
    "arguments",
    "??",
    "||",
    "&&",
    "with",
    "debugger",
    "\u{2028}",
    "é",
    "\0",
];

// Noise never panics, and costs work linear in its length.
#[test]
fn noise_is_refused_in_linear_work() {
    let mut rng = Rng(0xDEAD_BEEF_CAFE_F00D);
    for i in 0..4000 {
        let n = rng.below(60);
        let mut src = String::new();
        for _ in 0..n {
            if rng.one_in(10) {
                src.push(char::from(rng.below(128) as u8));
            } else {
                src.push_str(rng.pick(FRAGMENTS));
            }
            if rng.one_in(2) {
                src.push(' ');
            }
        }
        let options = ParseOptions {
            strict: i % 3 == 0,
            hash_key: [rng.next(), rng.next()],
        };
        let budget = Budget::new(64 << 20).unwrap();
        let mut ast = Ast::new(&budget).unwrap();
        let mut scratch = Scratch::new(&budget).unwrap();
        let result = parse_script(src.as_bytes(), &options, &mut ast, &mut scratch);
        assert_linear(scratch.work(), src.len(), &src);
        if let Err(e) = result {
            assert!(e.span.start <= e.span.end && e.span.end as usize <= src.len());
        }
    }
}

// Valid programs with one byte changed never panic either.
#[test]
fn mutated_programs_are_refused_in_linear_work() {
    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    for seed in 0..400u64 {
        let mut gen = Gen::new(seed.wrapping_mul(0x9E37_79B9) ^ 0x55);
        let src = gen.program().into_bytes();
        for _ in 0..4 {
            let mut bytes = src.clone();
            let at = rng.below(bytes.len().max(1));
            match rng.below(3) {
                0 if !bytes.is_empty() => {
                    bytes.remove(at);
                }
                1 => bytes.insert(at, *b"(){}[];,=/`'\"\n.?:!".get(rng.below(18)).unwrap()),
                _ => {
                    if let Some(b) = bytes.get_mut(at) {
                        *b = rng.below(128) as u8;
                    }
                }
            }
            let budget = Budget::new(64 << 20).unwrap();
            let mut ast = Ast::new(&budget).unwrap();
            let mut scratch = Scratch::new(&budget).unwrap();
            let _ = parse_script(&bytes, &super::options(false), &mut ast, &mut scratch);
            assert_linear(
                scratch.work(),
                bytes.len(),
                &String::from_utf8_lossy(&bytes),
            );
        }
    }
}

fn nested(open: &str, middle: &str, close: &str, n: usize) -> String {
    format!("{}{middle}{}", open.repeat(n), close.repeat(n))
}

// td-js/DESIGN.md, "Bounded work": nesting past MAX_NESTING is refused,
// for each construct that nests; iterated chains are not nesting.
#[test]
fn nesting_is_bounded() {
    let n = MAX_NESTING as usize;
    // Each construct is taken MAX_NESTING deep and refused one deeper.
    for (deep, deeper) in deepest(n).iter().zip(deepest(n + 1)) {
        ok(deep);
        assert_eq!(err(&deeper), K::TooDeep, "{}", &deep[..20]);
    }
    // Left-associative chains and lists are iterated.
    let long = 200_000;
    ok(&format!("a{}", " + a".repeat(long)));
    ok(&format!("a{}", ".b".repeat(long)));
    ok(&format!("f{}", "()".repeat(long)));
    ok(&format!("a{}", ", a".repeat(long)));
    ok(&"a;\n".repeat(long));
    ok(&format!("[{}]", "a,".repeat(long)));
    ok(&format!("a{}", " || a && a".repeat(long / 2)));
}

// Each token is lexed once where the grammar already knows its goal: a
// statement or an operand that begins with a regular expression costs no
// second lex (§12, the goal symbols).
#[test]
fn tokens_are_lexed_once_under_the_known_goal() {
    let p = ok("/a/.test(b);\nif (x) /b/.c;\nx = [/d/, (/e/)];");
    // 7 + 8 + 10 tokens and the end.
    assert_eq!(p.work.tokens, 26);
    // A `}` closing a substitution is lexed again, once, as the
    // template's next piece: head, `a`, `}`, its tail, the end.
    let p = ok("`${a}b`");
    assert_eq!(p.work.tokens, 5);
    // One name looked up three times: three probes of a table holding it
    // alone.
    assert_eq!(ok("a; a; a;").work.probes, 3);
}

// Work is linear: ten times the source costs about ten times the work.
#[test]
fn work_is_linear() {
    let small = ok(&"x = a ? (b, [c, {d: e}]) : f(g)`h${i}` / 2;\n".repeat(1_000));
    let large = ok(&"x = a ? (b, [c, {d: e}]) : f(g)`h${i}` / 2;\n".repeat(10_000));
    assert!(large.work.tokens <= small.work.tokens * 11);
    assert!(large.work.steps <= small.work.steps * 11);
    assert!(small.work.tokens >= 20_000);
}

// The tree and the parser's stacks live in the caller's budget: a budget
// too small is refused as out of memory, never a panic, and the same
// storage parses again once it is large enough.
#[test]
fn storage_is_the_callers() {
    let src = "function f(a) { var b = [a, {c: `d${a}`}]; return b; }\n".repeat(50);
    let mut refused = 0;
    let mut limit = 256;
    let fitted = loop {
        let Ok(budget) = Budget::new(limit) else {
            limit *= 2;
            continue;
        };
        let storage = Ast::new(&budget).and_then(|ast| Ok((ast, Scratch::new(&budget)?)));
        if let Ok((mut ast, mut scratch)) = storage {
            match parse_script(
                src.as_bytes(),
                &super::options(false),
                &mut ast,
                &mut scratch,
            ) {
                Ok(_) => break limit,
                Err(e) => {
                    assert_eq!(e.kind, K::OutOfMemory);
                    assert!(e.span.end as usize <= src.len());
                    refused += 1;
                }
            }
        }
        limit *= 2;
        assert!(limit < 64 << 20);
    };
    assert!(refused > 3, "{refused}");
    assert!(fitted >= 4096);
    // Reused storage: a second parse into the same Ast and Scratch is
    // independent of the first.
    let budget = Budget::new(16 << 20).unwrap();
    let mut ast = Ast::new(&budget).unwrap();
    let mut scratch = Scratch::new(&budget).unwrap();
    let first = parse_script(
        src.as_bytes(),
        &super::options(false),
        &mut ast,
        &mut scratch,
    )
    .unwrap();
    assert!(ast.len() > 500);
    let small = "let q = 1;";
    let root = parse_script(
        small.as_bytes(),
        &super::options(false),
        &mut ast,
        &mut scratch,
    )
    .unwrap();
    let again = Parsed {
        source: small.to_string(),
        ast,
        root,
        work: scratch.work(),
    };
    assert_eq!(dump(&again, again.root), "(script (let (q 1)))");
    assert!(again.ast.len() < 10);
    assert_eq!(again.ast.atom_count(), 1);
    let _ = first;
}

// Names are interned: equal names are one atom, whatever their spelling.
#[test]
fn names_are_interned() {
    let p = ok("abc; abc; a\\u0062c; ({abc: 1}).abc; xyz;");
    assert_eq!(p.ast.atom_count(), 2);
    // Under any hash key.
    for key in [[0, 0], [1, 2], [u64::MAX, 7]] {
        let p = parse_with(
            "a; b; a; c; b;",
            ParseOptions {
                strict: false,
                hash_key: key,
            },
        )
        .unwrap();
        assert_eq!(p.ast.atom_count(), 3);
    }
    // Many names grow the table and stay distinct, in linear probes.
    let many: String = (0..5000).map(|i| format!("n{i};")).collect();
    let src = format!("{many}{many}");
    let p = ok(&src);
    assert_eq!(p.ast.atom_count(), 5000);
    assert_linear(p.work, src.len(), "many names");
    let distinct: String = (0..200_000).map(|i| format!("v{i},")).collect();
    let src = format!("[{distinct}]");
    let p = ok(&src);
    assert_eq!(p.ast.atom_count(), 200_000);
    assert_linear(p.work, src.len(), "distinct names");
}

// A parse after a large one clears in time proportional to what the
// large one built, once: its grown name table is let go.
#[test]
fn reuse_clears_the_name_table() {
    let budget = Budget::new(64 << 20).unwrap();
    let mut ast = Ast::new(&budget).unwrap();
    let mut scratch = Scratch::new(&budget).unwrap();
    let options = super::options(false);
    let big: String = (0..50_000).map(|i| format!("v{i};")).collect();
    parse_script(big.as_bytes(), &options, &mut ast, &mut scratch).unwrap();
    assert!(scratch.table.len() >= 100_000);
    parse_script(b"a; b;", &options, &mut ast, &mut scratch).unwrap();
    parse_script(b"a; b;", &options, &mut ast, &mut scratch).unwrap();
    assert_eq!(scratch.table.len(), 64);
    assert_eq!(ast.atom_count(), 2);
}

// The source bound and encoding are the lexer's, refused before any
// token (td-js/DESIGN.md, "Lexer").
#[test]
fn source_bounds() {
    let long = " ".repeat(crate::MAX_SOURCE + 1);
    assert_eq!(err(&long), K::Lex(crate::ErrorKind::SourceTooLong));
    let budget = Budget::new(1 << 20).unwrap();
    let mut ast = Ast::new(&budget).unwrap();
    let mut scratch = Scratch::new(&budget).unwrap();
    let e = parse_script(b"a\xff", &super::options(false), &mut ast, &mut scratch).unwrap_err();
    assert_eq!(e.kind, K::Lex(crate::ErrorKind::InvalidUtf8));
    ok("#!/usr/bin/env js\na");
}

// Every node carries the span of its source text.
#[test]
fn spans_cover_their_source() {
    let src = "function f(a, b) { return a + b * 2; }\nvar x = { m() {}, get g() { return 1; } };\nx => x;\n`a${b}c`;";
    let p = ok(src);
    let text = |kind_name: &str| -> Vec<String> {
        let mut out = Vec::new();
        for i in 0..p.ast.len() {
            let node = p.ast.node(crate::NodeId(i as u32)).unwrap();
            let name = format!("{:?}", node.kind);
            if name.starts_with(kind_name) {
                out.push(src[node.span.start as usize..node.span.end as usize].to_string());
            }
        }
        out
    };
    assert!(text("Function").contains(&"function f(a, b) { return a + b * 2; }".to_string()));
    assert!(text("Function").contains(&"m() {}".to_string()));
    assert!(text("Function").contains(&"get g() { return 1; }".to_string()));
    assert!(text("Function").contains(&"x => x".to_string()));
    assert!(text("Binary").contains(&"a + b * 2".to_string()));
    assert!(text("Binary").contains(&"b * 2".to_string()));
    assert!(text("Return").contains(&"return a + b * 2;".to_string()));
    assert!(text("Declaration").contains(&"var x = { m() {}, get g() { return 1; } };".to_string()));
    assert!(text("Template").contains(&"`a${b}c`".to_string()));
    assert_eq!(text("Script"), vec![src.to_string()]);
    for i in 0..p.ast.len() {
        let span = p.ast.node(crate::NodeId(i as u32)).unwrap().span;
        assert!(span.start <= span.end && span.end as usize <= src.len());
    }
}
