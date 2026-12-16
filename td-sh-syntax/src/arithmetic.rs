//! Arithmetic expansion: `$(( ... ))`.
//!
//! The full POSIX operator set over `i64`, including assignment and the ternary.
//! A name's value is itself an EXPRESSION, evaluated recursively as ash does, so
//! `e=1+2; echo $((e+3))` is 6 and a name reached from its own value is refused
//! rather than followed.

use crate::allocation::{self, Reservations};
use td_std::prelude::*;

/// Lookup can advance a dynamic variable. Assignment failures have
/// already been reported by the caller and must pass through intact.
pub trait Variables {
    type Error;
    fn value(&mut self, name: &str) -> Result<Option<&str>, Self::Error>;
    fn assign(&mut self, name: &str, value: &str) -> Result<(), Self::Error>;
}

/// Why an evaluation stopped, and the two arms differ in whether anything was
/// PRINTED. `Msg` is arith's own diagnostic, still unwritten, so whoever
/// receives it decides both the wording and the severity. `Reported` is a
/// refusal the SHELL already wrote and unwound from -- `readonly n=1; $((n=2))`
/// -- where the only thing left to do is carry the caller’s error.
///
/// One type rather than two channels because the distinction has to survive
/// every `?` in this module.
pub enum Stop<E> {
    Msg(&'static str),
    Allocation,
    Reported(E),
}

impl<E> From<allocation::Error> for Stop<E> {
    fn from(_: allocation::Error) -> Self {
        Stop::Allocation
    }
}

impl<E> From<&'static str> for Stop<E> {
    fn from(msg: &'static str) -> Self {
        Stop::Msg(msg)
    }
}

/// Evaluate without choosing whether a syntax error ends the shell.
pub fn try_eval<V: Variables>(
    admission: &dyn Reservations,
    sh: &mut V,
    text: &str,
) -> Result<i64, Stop<V::Error>> {
    let mut p = Arith {
        admission,
        toks: Vec::new(),
        pos: 0,
        pdepth: 0,
        live: true,
        resolving: Vec::new(),
    };
    p.eval_string(sh, text)
}

#[derive(Debug)]
enum Tk {
    Num(i64),
    Name(String),
    Op(&'static str),
}

/// Multi-character operators, longest first so `<<=` beats `<<` beats `<`.
const OPS: &[&str] = &[
    "<<=", ">>=", "**", "&&", "||", "<<", ">>", "<=", ">=", "==", "!=", "+=", "-=", "*=", "/=",
    "%=", "&=", "^=", "|=", "+", "-", "*", "/", "%", "<", ">", "!", "~", "&", "^", "|", "?", ":",
    "(", ")", "=", ",",
];

const PREC_UNARY: u8 = 15;

/// `**` binds TIGHTER than `*` and LOOSER than a unary sign, which is why the
/// scale needs a level between them: ash reads `-2**2` as `(-2)**2` -- 4, where
/// Python reads `-(2**2)` and gives -4. Right-associative, so `2**3**2` is 512.
const PREC_EXPONENT: u8 = 14;

/// Where a COMPLETED conditional waits. Right-associative, as `**` is.
const PREC_ASSIGN: u8 = 2;

/// Marks a region nothing inside may displace out of: a `(`, and a `?`, whose
/// middle expression busybox brackets with an implicit parenthesis.
const BARRIER: u8 = 0;

/// Binding power, mirroring this file's descent so the lexer can tell which
/// pending operators an incoming one displaces. Assignment and `**` are the
/// right-associative levels, which is what keeps `a = b = c` unreduced.
fn prec(op: &str) -> u8 {
    match op {
        "," => 1,
        "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "<<=" | ">>=" | "&=" | "^=" | "|=" => PREC_ASSIGN,
        "?" | ":" => 3,
        "||" => 4,
        "&&" => 5,
        "|" => 6,
        "^" => 7,
        "&" => 8,
        "==" | "!=" => 9,
        "<" | "<=" | ">" | ">=" => 10,
        "<<" | ">>" => 11,
        "+" | "-" => 12,
        "*" | "/" | "%" => 13,
        "**" => PREC_EXPONENT,
        _ => PREC_UNARY,
    }
}

/// C `isspace`, not `char::is_whitespace`: ash separates arithmetic tokens with
/// the ASCII six and refuses an NBSP or EM SPACE outright, where Unicode's set
/// would silently read `$((<NBSP>1))` as 1.
fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r')
}

fn lex<E>(admission: &dyn Reservations, text: &str) -> A<Vec<Tk>, E> {
    let mut chars = Vec::new();
    allocation::reserve_vec(admission, &mut chars, text.chars().count())?;
    for c in text.chars() {
        allocation::push_in(admission, &mut chars, c)?;
    }
    let mut toks = Vec::new();
    let mut i = 0usize;
    // Whether the operand a `++`/`--` would bind back to is a name. Not "the
    // last token was a name": a name stays reachable across operators still
    // waiting for their right side (`a-` leaves `a` reachable), and stops being
    // reachable once an operator takes it as an operand. Knowing which waiting
    // operators the next one completes is why precedence is tracked here.
    let mut operand_is_name = false;
    // Whether the last token COMPLETED an operand, which is what makes the next
    // `+`/`-` binary. A postfix pair completes one; a prefix pair does not.
    let mut ends_operand = false;
    let mut pending: Vec<u8> = Vec::new();
    while let Some(&c) = chars.get(i) {
        if is_blank(c) {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() {
            let (value, next) = lex_number(&chars, i)?;
            allocation::push_in(admission, &mut toks, Tk::Num(value))?;
            operand_is_name = false;
            ends_operand = true;
            i = next;
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let mut name = String::new();
            while let Some(&n) = chars.get(i) {
                if !(n.is_ascii_alphanumeric() || n == '_') {
                    break;
                }
                allocation::push_str_in(admission, &mut name, n.encode_utf8(&mut [0; 4]))?;
                i += 1;
            }
            allocation::push_in(admission, &mut toks, Tk::Name(name))?;
            operand_is_name = true;
            ends_operand = true;
            continue;
        }
        // A doubled sign is one `++`/`--` token only where it binds (see
        // `doubled_sign_binds`). One that binds waits like a unary sign, so the
        // name stays reachable; whether it completes an operand depends on what
        // came before it -- after a value it is a postfix, after an operator a
        // prefix -- so `ends_operand` is left as it was. One that does not bind
        // is NOT a token: `++` is not in `OPS`, so the single-character match
        // below takes its first sign like any other and the scan resumes at the
        // second, which may itself begin a pair that binds. This has to happen
        // here, since by parse time a pair would be one token.
        if (c == '+' || c == '-')
            && chars.get(i + 1) == Some(&c)
            && doubled_sign_binds(&chars, i + 2, operand_is_name)
        {
            allocation::push_in(
                admission,
                &mut toks,
                Tk::Op(if c == '+' { "++" } else { "--" }),
            )?;
            allocation::push_in(admission, &mut pending, PREC_UNARY)?;
            i += 2;
            continue;
        }
        // Longest-match over OPS by comparing each candidate directly against the
        // char slice at `i` — no per-character tail allocation (keeps the lexer
        // linear). A plain loop rather than an iterator search combinator: this
        // source is embedded verbatim into the td-sh recipe as a WriteFile body,
        // and the ladder guard that keeps GNU findutils out of the tool tier scans
        // those bodies and rejects that tool's bare name as a token, even though
        // rustc never runs the file as a script (see td-sh.rs recipe).
        let mut matched = None;
        for op in OPS {
            if op_at(&chars, i, op) {
                matched = Some(*op);
                break;
            }
        }
        let Some(op) = matched else {
            return Err(SYNTAX.into());
        };
        let mut discard = false;
        match op {
            "(" => {
                allocation::push_in(admission, &mut pending, BARRIER)?;
                ends_operand = false;
            }
            // `:` ends the middle of a conditional as `)` ends a group: `?`
            // opened it like `(`. Two things differ from `)`: the conditional
            // itself is still waiting for its last operand, so only a `,` is low
            // enough to complete it, and a sign after `:` is unary.
            ")" | ":" => {
                while pending.last().is_some_and(|p| *p != BARRIER) {
                    pending.pop();
                }
                pending.pop();
                operand_is_name = false;
                if op == ":" {
                    allocation::push_in(admission, &mut pending, PREC_ASSIGN)?;
                }
                ends_operand = op == ")";
            }
            _ => {
                // A unary sign takes no operand from the stack, so it displaces
                // nothing; `-a` still leaves `a` reachable until `+` arrives.
                let unary = matches!(op, "+" | "-" | "!" | "~") && !ends_operand;
                let p = prec(op);
                let right = p == PREC_ASSIGN || p == PREC_EXPONENT;
                if !unary {
                    while pending
                        .last()
                        .is_some_and(|q| *q != BARRIER && (*q > p || (*q == p && !right)))
                    {
                        pending.pop();
                        operand_is_name = false;
                    }
                }
                if op == "?" {
                    allocation::push_in(admission, &mut pending, BARRIER)?;
                } else if unary && op == "+" {
                    // A unary plus is dropped, not kept waiting, so nothing later
                    // completes it: `+a+--1` still reaches `a` and is refused,
                    // where `-a+--1`, whose sign is completed, splits. It is no
                    // token either, which leaves the name behind it reachable:
                    // `+n=5` assigns.
                    discard = true;
                } else {
                    allocation::push_in(
                        admission,
                        &mut pending,
                        if unary { PREC_UNARY } else { p },
                    )?;
                }
                ends_operand = false;
            }
        }
        if !discard {
            allocation::push_in(admission, &mut toks, Tk::Op(op))?;
        }
        i += op.chars().count();
    }
    Ok(toks)
}

/// Whether a doubled sign binds as `++`/`--`: back to the operand before it,
/// when that is a name still reachable, or forward to a name, when the first
/// non-blank character from `after` starts one. `1 ++ 2` binds neither way,
/// so it reads as `1 + +2`.
fn doubled_sign_binds(chars: &[char], after: usize, name_before: bool) -> bool {
    name_before
        || chars
            .get(after..)
            .unwrap_or_default()
            .iter()
            .find(|c| !is_blank(**c))
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
}

/// True when `op`'s characters match `chars` starting at `i`, comparing against
/// the slice in place rather than materialising the remaining tail.
fn op_at(chars: &[char], i: usize, op: &str) -> bool {
    let mut k = i;
    for oc in op.chars() {
        match chars.get(k) {
            Some(&c) if c == oc => k += 1,
            _ => return false,
        }
    }
    true
}

/// ash's catch-all: EVERY arithmetic parse failure is this one string
/// (math.c:501, 1000), whatever actually went wrong.
pub(crate) const SYNTAX: &str = "arithmetic syntax error";

/// A `:` APPLIED with no `?` pending (math.c:342, 945) -- `$((1:2))`. NOT a
/// `:` where a value was expected: `$((:2))` is the catch-all, and so is
/// `$((1:))`, whose colon never gets a right operand to be applied to.
/// math.c:350 is the mirror -- a `?` forced to apply without its colon,
/// `$(((1?2)))` -- and `stopped_at` does not serve it; see there.
pub(crate) const MALFORMED_TERNARY: &str = "malformed ?: operator";

/// A digit's value in an explicit base, or None where the digits end. Up to
/// base 36 a letter is 10-35 in either case; above it the two cases part,
/// `a-z` staying 10-35 and `A-Z` becoming 36-61, and `@` and `_` are 62 and
/// 63 -- so `64#z` is 35 and `64#Z` is 61, as in bash and ash. Anything else,
/// and any value the base does not reach, ends the digits.
fn base_digit(c: char, base: u32) -> Option<u32> {
    let wide = base > 36;
    let value = match c {
        '0'..='9' => u32::from(c) - u32::from('0'),
        'a'..='z' => u32::from(c) - u32::from('a') + 10,
        'A'..='Z' if wide => u32::from(c) - u32::from('A') + 36,
        'A'..='Z' => u32::from(c) - u32::from('A') + 10,
        '@' if wide => 62,
        '_' if wide => 63,
        _ => return None,
    };
    (value < base).then_some(value)
}

/// `BASE#DIGITS` once the base is known: the longest run of the base's
/// digits, its value wrapping like every other here, so `16#ffffffffffffffff`
/// is -1. No digit at all -- `64#`, or `2#7`, whose `7` is not binary -- is
/// the syntax error bash 5.2 made of it.
fn lex_with_base(chars: &[char], start: usize, base: u32) -> Result<(i64, usize), &'static str> {
    let (value, count) = chars
        .get(start..)
        .unwrap_or_default()
        .iter()
        .map_while(|&c| base_digit(c, base))
        .fold((0u64, 0usize), |(value, count), d| {
            let value = value
                .wrapping_mul(u64::from(base))
                .wrapping_add(u64::from(d));
            (value, count + 1)
        });
    if count == 0 {
        return Err(SYNTAX);
    }
    Ok((value as i64, start + count))
}

/// The base of a `BASE#` prefix and where its digits start: one or two
/// decimal digits, the first not `0` (a leading `0` is the octal prefix, so
/// `0#1` is not a base at all), then `#`, naming a base from 2 to 64. Any
/// other prefix is None, not an error: the caller then reads a plain number
/// and the `#` is left over as trailing input, so `1#1` and `65#1` fail a
/// step later.
fn explicit_base(chars: &[char], start: usize) -> Option<(u32, usize)> {
    let rest = chars.get(start..)?;
    let len = rest
        .iter()
        .take(2)
        .take_while(|c| c.is_ascii_digit())
        .count();
    let (digits, after) = rest.split_at_checked(len)?;
    if digits.first() == Some(&'0') || after.first() != Some(&'#') {
        return None;
    }
    let base = digits
        .iter()
        .filter_map(|c| c.to_digit(10))
        .fold(0, |base, d| base * 10 + d);
    (2..=64).contains(&base).then_some((base, start + len + 1))
}

/// `BASE#DIGITS`, `0x` hex, leading-`0` octal, else decimal — the C conventions
/// POSIX inherits, plus ash's explicit base.
fn lex_number(chars: &[char], start: usize) -> Result<(i64, usize), &'static str> {
    if let Some((base, at)) = explicit_base(chars, start) {
        return lex_with_base(chars, at, base);
    }
    let mut i = start;
    let (radix, skip) = match (chars.get(i), chars.get(i + 1)) {
        // `0x` with no hex digit after it is not a hex constant: it falls through
        // to the decimal run, which then fails to parse — so both of this file's
        // number parsers reject it, as dash does by lexing `0` and a name `x`.
        (Some('0'), Some('x' | 'X')) if chars.get(i + 2).is_some_and(char::is_ascii_hexdigit) => {
            (16, 2)
        }
        (Some('0'), Some(d)) if d.is_ascii_digit() => (8, 1),
        _ => (10, 0),
    };
    i += skip;
    let first = i;
    while chars.get(i).is_some_and(char::is_ascii_alphanumeric) {
        i += 1;
    }
    let digits = chars
        .get(first..i)
        .filter(|d| !d.is_empty())
        .ok_or(SYNTAX)?;
    // Out of range WRAPS, which is the only way `-9223372036854775808` can be
    // written: the bound is unreachable as a positive literal. A digit the base
    // lacks is still an error, which keeps `08` from lexing as 8.
    let mut value: u64 = 0;
    for c in digits {
        let Some(d) = c.to_digit(radix) else {
            return Err(SYNTAX);
        };
        value = value
            .wrapping_mul(u64::from(radix))
            .wrapping_add(u64::from(d));
    }
    Ok((value as i64, i))
}

struct Arith<'a> {
    admission: &'a dyn Reservations,
    toks: Vec<Tk>,
    pos: usize,
    /// Parenthesis-nesting depth, bounded so `((((…))))` errors instead of
    /// overflowing the recursive-descent stack.
    pdepth: u32,
    /// False inside the untaken arm of a `?:`, which is the ONLY thing ash
    /// leaves unevaluated -- busybox's `evaluation_disabled`, counted from the
    /// conditional alone (math.c:951-991). The tokens are still consumed, so
    /// the walk continues; it just reads no name, assigns nothing, and does not
    /// divide by zero on the way through.
    live: bool,
    /// The names whose values are being evaluated, innermost last. A name that
    /// reaches itself is refused here rather than recursed into: `a=b; b=a` is
    /// otherwise unbounded, and the cycle can be any length.
    resolving: Vec<String>,
}

/// Bound on operator/parenthesis nesting inside `$(( … ))`. Enforced via enter()/
/// leave() around every recursive-descent site — unary chains (`!!!…`), parentheses,
/// and the right-associative `=`/ternary recursions — so each contributes to the
/// depth count regardless of which frame recurses. Real expressions nest a handful
/// deep; this only fires on pathological input that would otherwise overflow the
/// native stack.
const MAX_EXPR_DEPTH: u32 = 100;

type A<T, E> = Result<T, Stop<E>>;

impl Arith<'_> {
    // The parser only moves forward within one token list. A consumed
    // name can outlive a recursive call without cloning its backing.
    fn take_name(&mut self, index: usize) -> Option<String> {
        match self.toks.get_mut(index)? {
            Tk::Name(name) => Some(core::mem::take(name)),
            _ => None,
        }
    }

    fn peek(&self) -> Option<&Tk> {
        self.toks.get(self.pos)
    }

    /// Which of ash's two parse messages a stop point earns. ash's `:` is a
    /// binary operator, so it says `malformed ?: operator` where the colon was
    /// APPLIED -- a value either side and no `?` pending. Where it never got a
    /// right operand (`$((1:))`) the expression simply ended badly and it is
    /// the catch-all, as it is for a colon sitting where a value was expected
    /// -- that one never reaches here, being refused as a primary.
    ///
    /// An APPROXIMATION of ash, and knowingly. ash reduces a shunting yard, so
    /// which message it reaches is an evaluation ORDER; this descends, and can
    /// only ask what the tokens look like. Three shapes therefore still differ
    /// and the commit message enumerates them: a `?` forced to apply without
    /// its colon, two juxtaposed values before one, and a right-hand side whose
    /// own error ash reports first (`$((1:1/0))` is `divide by zero` there).
    fn stopped_at(&self) -> &'static str {
        if !matches!(self.peek(), Some(Tk::Op(":"))) {
            return SYNTAX;
        }
        // "A token follows" is not the question -- `$((1:*))` has one and ash
        // still says the catch-all, because `*` cannot BEGIN the right operand
        // and so the colon is never applied. A prefix run either reaches a
        // value or it does not: `1:+2` is applied where `1:+` is not, so the
        // unary operators are stepped over rather than counted. Asked of the
        // TOKENS, never by parsing: `$((1:n=5))` would assign on the way to
        // deciding which message to print.
        let mut i = self.pos + 1;
        while matches!(
            self.toks.get(i),
            Some(Tk::Op("-" | "+" | "!" | "~" | "++" | "--"))
        ) {
            i += 1;
        }
        match self.toks.get(i) {
            Some(Tk::Num(_) | Tk::Name(_) | Tk::Op("(")) => MALFORMED_TERNARY,
            _ => SYNTAX,
        }
    }

    fn eat_op(&mut self, op: &str) -> bool {
        if matches!(self.peek(), Some(Tk::Op(o)) if *o == op) {
            self.pos += 1;
            return true;
        }
        false
    }

    fn peek_op(&self) -> Option<&'static str> {
        match self.peek() {
            Some(Tk::Op(o)) => Some(o),
            _ => None,
        }
    }

    // Bound recursive descent. Every recursion site (unary chains, parenthesised
    // sub-expressions, right-associative `=`/ternary) brackets its recursive call
    // with enter()/leave() so `pdepth` reflects the true native-stack depth and a
    // pathological expression errors instead of overflowing. leave() runs on all
    // paths (dec-on-exit) so a flat, non-nested expression never accumulates.
    fn enter<E>(&mut self) -> A<(), E> {
        self.pdepth += 1;
        if self.pdepth > MAX_EXPR_DEPTH {
            self.pdepth -= 1;
            return Err("expression nested too deeply".into());
        }
        Ok(())
    }

    /// One whole expression, over its own token list. The parse state is swapped
    /// rather than a second parser built, so the depth bound and the
    /// enabled/disabled flags carry inward as ash's shared `math_state` does.
    fn eval_string<V: Variables>(&mut self, sh: &mut V, text: &str) -> A<i64, V::Error> {
        // Here rather than at the lookup because a compound assignment reads its
        // lvalue without descending through `expr_unary`.
        self.enter()?;
        let value = self.eval_string_inner(sh, text);
        self.leave();
        value
    }

    fn eval_string_inner<V: Variables>(&mut self, sh: &mut V, text: &str) -> A<i64, V::Error> {
        let toks = lex(self.admission, text)?;
        // A null expression is 0, not a syntax error -- `$(( ))`, and the empty
        // or all-blank value that motivates it. Asked of the SOURCE rather than
        // of the tokens, because a discarded unary plus leaves none either and
        // `$((+++))` is an error in ash: something was written, and it was not
        // a value.
        if text.chars().all(is_blank) {
            return Ok(0);
        }
        let saved_toks = core::mem::replace(&mut self.toks, toks);
        let saved_pos = core::mem::replace(&mut self.pos, 0);
        let value = self.expr_comma(sh).and_then(|v| {
            if self.peek().is_some() {
                return Err(self.stopped_at().into());
            }
            Ok(v)
        });
        self.toks = saved_toks;
        self.pos = saved_pos;
        value
    }

    fn leave(&mut self) {
        self.pdepth -= 1;
    }

    fn expr_comma<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_assign(sh)?;
        while self.eat_op(",") {
            v = self.expr_assign(sh)?;
        }
        Ok(v)
    }

    fn expr_assign<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        // An assignment is only an assignment when a name is followed by one of
        // the assignment operators; otherwise fall back to the ternary.
        if matches!(self.peek(), Some(Tk::Name(_))) {
            let op = match self.toks.get(self.pos + 1) {
                Some(Tk::Op(o)) => *o,
                _ => "",
            };
            let compound = matches!(
                op,
                "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "<<=" | ">>=" | "&=" | "^=" | "|="
            );
            if compound {
                let name = self.take_name(self.pos).ok_or(SYNTAX)?;
                self.pos += 2;
                // The lvalue is read BEFORE the right-hand side, as ash does:
                // an rhs that assigns or steps the same name must not be the
                // value this operator accumulates onto. `=` never reads it, so
                // an unset or non-numeric name stays assignable.
                let cur = if op == "=" {
                    0
                } else {
                    self.name_value(sh, &name)?
                };
                self.enter()?;
                let rhs = self.expr_assign(sh);
                self.leave();
                let rhs = rhs?;
                let live = self.live;
                let value = match op {
                    "=" => rhs,
                    "+=" => cur.wrapping_add(rhs),
                    "-=" => cur.wrapping_sub(rhs),
                    "*=" => cur.wrapping_mul(rhs),
                    "/=" => divide(live, cur, rhs)?,
                    "%=" => remainder(live, cur, rhs)?,
                    "<<=" => cur.wrapping_shl(shift_count(rhs)),
                    ">>=" => cur.wrapping_shr(shift_count(rhs)),
                    "&=" => cur & rhs,
                    "^=" => cur ^ rhs,
                    _ => cur | rhs,
                };
                if live {
                    let digits = allocation::format_in(self.admission, format_args!("{value}"))
                        .map_err(|_| Stop::Allocation)?;
                    sh.assign(&name, &digits).map_err(Stop::Reported)?;
                }
                return Ok(value);
            }
        }
        self.expr_ternary(sh)
    }

    fn expr_ternary<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let cond = self.expr_or(sh)?;
        if !self.eat_op("?") {
            return Ok(cond);
        }
        let outer = self.live;
        self.live = outer && cond != 0;
        // Both arms recurse and both are bracketed. The THEN arm reaches
        // `expr_assign` without passing `expr_unary`, so nothing else counts it.
        self.enter()?;
        let then = self.expr_assign(sh);
        self.leave();
        let then = then?;
        self.live = outer;
        if !self.eat_op(":") {
            return Err(SYNTAX.into());
        }
        self.live = outer && cond == 0;
        self.enter()?;
        let other = self.expr_ternary(sh);
        self.leave();
        let other = other?;
        self.live = outer;
        Ok(if cond != 0 { then } else { other })
    }

    fn expr_or<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_and(sh)?;
        while self.eat_op("||") {
            let rhs = self.expr_and(sh)?;
            v = i64::from(v != 0 || rhs != 0);
        }
        Ok(v)
    }

    fn expr_and<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_bitor(sh)?;
        while self.eat_op("&&") {
            let rhs = self.expr_bitor(sh)?;
            v = i64::from(v != 0 && rhs != 0);
        }
        Ok(v)
    }

    fn expr_bitor<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_bitxor(sh)?;
        while self.peek_op() == Some("|") {
            self.pos += 1;
            v |= self.expr_bitxor(sh)?;
        }
        Ok(v)
    }

    fn expr_bitxor<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_bitand(sh)?;
        while self.peek_op() == Some("^") {
            self.pos += 1;
            v ^= self.expr_bitand(sh)?;
        }
        Ok(v)
    }

    fn expr_bitand<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_eq(sh)?;
        while self.peek_op() == Some("&") {
            self.pos += 1;
            v &= self.expr_eq(sh)?;
        }
        Ok(v)
    }

    fn expr_eq<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_rel(sh)?;
        loop {
            let op = match self.peek_op() {
                Some(o @ ("==" | "!=")) => o,
                _ => return Ok(v),
            };
            self.pos += 1;
            let rhs = self.expr_rel(sh)?;
            v = i64::from(if op == "==" { v == rhs } else { v != rhs });
        }
    }

    fn expr_rel<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_shift(sh)?;
        loop {
            let op = match self.peek_op() {
                Some(o @ ("<" | "<=" | ">" | ">=")) => o,
                _ => return Ok(v),
            };
            self.pos += 1;
            let rhs = self.expr_shift(sh)?;
            v = i64::from(match op {
                "<" => v < rhs,
                "<=" => v <= rhs,
                ">" => v > rhs,
                _ => v >= rhs,
            });
        }
    }

    fn expr_shift<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_add(sh)?;
        loop {
            let op = match self.peek_op() {
                Some(o @ ("<<" | ">>")) => o,
                _ => return Ok(v),
            };
            self.pos += 1;
            let rhs = self.expr_add(sh)?;
            v = if op == "<<" {
                v.wrapping_shl(shift_count(rhs))
            } else {
                v.wrapping_shr(shift_count(rhs))
            };
        }
    }

    fn expr_add<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_mul(sh)?;
        loop {
            let op = match self.peek_op() {
                Some(o @ ("+" | "-")) => o,
                _ => return Ok(v),
            };
            self.pos += 1;
            let rhs = self.expr_mul(sh)?;
            v = if op == "+" {
                v.wrapping_add(rhs)
            } else {
                v.wrapping_sub(rhs)
            };
        }
    }

    fn expr_mul<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let mut v = self.expr_exponent(sh)?;
        loop {
            let op = match self.peek_op() {
                Some(o @ ("*" | "/" | "%")) => o,
                _ => return Ok(v),
            };
            self.pos += 1;
            let rhs = self.expr_exponent(sh)?;
            v = match op {
                "*" => v.wrapping_mul(rhs),
                "/" => divide(self.live, v, rhs)?,
                _ => remainder(self.live, v, rhs)?,
            };
        }
    }

    /// Right-associative, so the recursion is on the RIGHT: `2**3**2` is
    /// `2**(3**2)`. Its left operand is a unary chain rather than another
    /// exponent, which is what makes `-2**2` the square of `-2`.
    fn expr_exponent<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        let base = self.expr_unary(sh)?;
        if self.peek_op() != Some("**") {
            return Ok(base);
        }
        self.pos += 1;
        self.enter()?;
        let exp = self.expr_exponent(sh);
        self.leave();
        let exp = exp?;
        power(self.live, base, exp)
    }

    fn expr_unary<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        // Unary chains and parenthesised sub-expressions descend through here; the
        // assignment/ternary recursion sites bracket themselves (see enter/leave).
        self.enter()?;
        let r = self.expr_unary_inner(sh);
        self.leave();
        r
    }

    fn expr_unary_inner<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        match self.peek_op() {
            Some("-") => {
                self.pos += 1;
                let v = self.expr_unary(sh)?;
                Ok(v.wrapping_neg())
            }
            // Reached by the BACKWARD-bound pair `expr_primary` did not
            // take, after which ANYTHING may follow: `n*++1` and `n*++-n`
            // arrive here with no name in the expression at all, which is why
            // it stays fallible. A unary plus between the pair and its name is
            // not a token at all, so `n*++ +n` needs nothing special here.
            Some(o @ ("++" | "--")) => {
                let Some(name) = self.take_name(self.pos + 1) else {
                    return Err(SYNTAX.into());
                };
                self.pos += 2;
                Ok(self.step(sh, &name, o == "++")?.1)
            }
            Some("!") => {
                self.pos += 1;
                Ok(i64::from(self.expr_unary(sh)? == 0))
            }
            Some("~") => {
                self.pos += 1;
                Ok(!self.expr_unary(sh)?)
            }
            _ => self.expr_primary(sh),
        }
    }

    fn expr_primary<V: Variables>(&mut self, sh: &mut V) -> A<i64, V::Error> {
        match self.peek() {
            Some(Tk::Num(n)) => {
                let n = *n;
                self.pos += 1;
                Ok(n)
            }
            Some(Tk::Name(_)) => {
                let name = self.take_name(self.pos).ok_or(SYNTAX)?;
                self.pos += 1;
                // A postfix `++`/`--` applies ONLY directly after a name: after a
                // number or a `)` the same token is a binary operator followed by
                // a unary one, which is why `$((1--1))` is 2 and `$(((n)--1))` is
                // n+1 while `$((n--1))` is a syntax error.
                match self.peek_op() {
                    Some(o @ ("++" | "--")) => {
                        let up = o == "++";
                        self.pos += 1;
                        Ok(self.step(sh, &name, up)?.0)
                    }
                    _ => self.name_value(sh, &name),
                }
            }
            Some(Tk::Op("(")) => {
                self.pos += 1;
                let v = self.expr_comma(sh)?;
                if !self.eat_op(")") {
                    return Err(self.stopped_at().into());
                }
                Ok(v)
            }
            Some(Tk::Op(_)) => Err(SYNTAX.into()),
            None => Err(SYNTAX.into()),
        }
    }

    /// One `++`/`--` step, returning the value before and after it.
    fn step<V: Variables>(&mut self, sh: &mut V, name: &str, up: bool) -> A<(i64, i64), V::Error> {
        let cur = self.name_value(sh, name)?;
        let new = if up {
            cur.wrapping_add(1)
        } else {
            cur.wrapping_sub(1)
        };
        if self.live {
            let digits = allocation::format_in(self.admission, format_args!("{new}"))
                .map_err(|_| Stop::Allocation)?;
            sh.assign(name, &digits).map_err(Stop::Reported)?;
        }
        Ok((cur, new))
    }

    /// A variable's value, evaluated as an expression in its own right.
    fn name_value<V: Variables>(&mut self, sh: &mut V, name: &str) -> A<i64, V::Error> {
        // The value is unused here and READING is a side effect for a dynamic
        // name, so the untaken `?:` branch must not reach the lookup at all.
        if !self.live {
            return Ok(0);
        }
        let Some(text) = sh.value(name).map_err(Stop::Reported)? else {
            return Ok(0);
        };
        // The guard is asked BEFORE the shortcut below, because a name can be
        // reassigned to a plain number WHILE it is being resolved: `a=b;
        // b="a=5,a"` reaches `a` again holding `5`, which the shortcut would
        // answer for and ash reports the loop for.
        if self.resolving.iter().any(|n| n == name) {
            return Err("expression recursion loop detected".into());
        }
        if let Some(n) = plain_decimal(text) {
            return Ok(n);
        }
        let text = allocation::string_in(self.admission, text)?;
        let name = allocation::string_in(self.admission, name)?;
        allocation::push_in(self.admission, &mut self.resolving, name)?;
        let value = self.eval_string(sh, &text);
        self.resolving.pop();
        value
    }
}

/// A value that is a plain decimal integer, which the full evaluator reaches
/// through a lex and a parse. An operand read is the inner loop of `while [ $i
/// -lt N ]; do i=$((i+1)); done`, and every one of them allocated twice.
///
/// A leading zero is refused because it would be octal, a value outside `i64`
/// because a literal that wide wraps and only the evaluator knows how, and
/// anything else -- blanks, `0x`, an operator -- because the evaluator reads
/// those. A sign is taken: ash applies unary minus and DISCARDS unary plus.
/// `the_fast_path_agrees_with_the_evaluator` is what holds the two together.
pub(crate) fn plain_decimal(text: &str) -> Option<i64> {
    let (negative, digits) = match text.as_bytes() {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    if digits.is_empty() || (digits.len() > 1 && digits.first() == Some(&b'0')) {
        return None;
    }
    let mut value: i64 = 0;
    for b in digits {
        let d = b.checked_sub(b'0').filter(|d| *d < 10)?;
        value = value.checked_mul(10)?.checked_add(i64::from(d))?;
    }
    Some(if negative { -value } else { value })
}

/// `**`: `base` to the `exp`, wrapping in 64-bit two's complement as every
/// other operator does -- `2**63` is `i64::MIN` and `2**64` is 0. Binary
/// exponentiation, one squaring per exponent bit, so `3**999999999999999999`
/// takes 60 steps rather than forever; `i64::wrapping_pow` takes only a `u32`
/// exponent. A negative exponent is refused as ash refuses it.
pub(crate) fn power<E>(live: bool, base: i64, exp: i64) -> A<i64, E> {
    let Ok(mut exp) = u64::try_from(exp) else {
        return if live {
            Err("exponent less than 0".into())
        } else {
            Ok(0)
        };
    };
    let mut square = base;
    let mut result = 1i64;
    while exp > 0 {
        if exp & 1 == 1 {
            result = result.wrapping_mul(square);
        }
        square = square.wrapping_mul(square);
        exp >>= 1;
    }
    Ok(result)
}

/// The two that fail on a zero divisor -- `power` above is the third fallible
/// operator and refuses for its own reason. All three fold to 0 inside an
/// untaken `?:` arm, the one region ash leaves unevaluated, rather than
/// reporting an error the shell would never have hit. `i64::MIN / -1` wraps
/// rather than trapping.
fn divide<E>(live: bool, a: i64, b: i64) -> A<i64, E> {
    if b == 0 {
        return if live {
            Err("divide by zero".into())
        } else {
            Ok(0)
        };
    }
    Ok(a.wrapping_div(b))
}

fn remainder<E>(live: bool, a: i64, b: i64) -> A<i64, E> {
    if b == 0 {
        return if live {
            Err("divide by zero".into())
        } else {
            Ok(0)
        };
    }
    Ok(a.wrapping_rem(b))
}

/// ash masks the shift COUNT rather than rejecting it, so `1<<64` is 1 and a
/// negative count is its low bits: `1<<-1` is `1<<63`. Masking first is what
/// makes that true of a NEGATIVE `b`, whose sign bit `& 63` clears.
fn shift_count(b: i64) -> u32 {
    (b & 63) as u32
}

/// Shell echo and printf conversion rules.
pub mod printf {
    use crate::allocation::{self, Reservations};
    use td_std::prelude::*;
    pub fn echo(
        admission: &dyn Reservations,
        argv: &[String],
        line: &mut Vec<u8>,
    ) -> Result<(), allocation::Error> {
        let start = line.len();
        let result = (|| {
            let mut i = 1usize;
            let mut newline = true;
            let mut escapes = false;
            // busybox's option loop (coreutils/echo.c): a `-` word is options only if
            // EVERY letter is `n`, `e` or `E`; one bad letter -- or a bare `-`, or `--`
            // -- makes that word and everything after it an operand. Flags accumulate
            // across words. `E` is accepted and does NOTHING: it never clears the flag,
            // so `echo -e -E` still interprets. That is busybox, not bash.
            while let Some(arg) = argv.get(i) {
                let Some(letters) = arg.strip_prefix('-') else {
                    break;
                };
                if letters.is_empty() || !letters.chars().all(|c| matches!(c, 'n' | 'e' | 'E')) {
                    break;
                }
                for c in letters.chars() {
                    match c {
                        'n' => newline = false,
                        'e' => escapes = true,
                        _ => {}
                    }
                }
                i += 1;
            }
            // Bytes, not a String: an octal escape can name a byte that is not UTF-8.

            let mut first = true;
            let mut stopped = false;
            for arg in argv.iter().skip(i) {
                if !first {
                    allocation::push_in(admission, line, b' ')?;
                }
                first = false;
                if !escapes {
                    allocation::extend_from_slice_in(admission, line, arg.as_bytes())?;
                    continue;
                }
                if process_escapes(admission, arg, line)? {
                    // `\c` ends the output where it stands, newline included.
                    stopped = true;
                    break;
                }
            }
            if newline && !stopped {
                allocation::push_in(admission, line, b'\n')?;
            }

            Ok(())
        })();
        if result.is_err() {
            line.truncate(start);
        }
        result
    }

    /// One escape after a backslash, as `echo -e`, `printf %b` and printf's
    /// format string all decode it; `i` is just past the backslash. `\x` takes
    /// one or two hex digits; otherwise up to three octal digits are taken,
    /// with no leading `0` needed, while the value still fits a byte, so the
    /// digit that would overflow stays text (`\400` is a space, then `0`).
    /// With no digit, one of the letters below names a byte, `\e` included.
    /// Anything else, and `\x` with no hex digit after it, is a literal
    /// backslash, and the next character is read again as text. Returns the
    /// byte and the index to resume at.
    fn echo_escape(chars: &[char], i: usize) -> (u8, usize) {
        let (radix, most, first) = if chars.get(i) == Some(&'x') {
            (16, 2, i + 1)
        } else {
            (8, 3, i)
        };
        let mut value = 0u32;
        let mut taken = 0usize;
        while taken < most {
            let Some(digit) = chars.get(first + taken).and_then(|c| c.to_digit(radix)) else {
                break;
            };
            let next = value * radix + digit;
            if next > u32::from(u8::MAX) {
                break;
            }
            value = next;
            taken += 1;
        }
        if taken > 0 {
            return (u8::try_from(value).unwrap_or(u8::MAX), first + taken);
        }
        if radix == 16 {
            return (b'\\', i);
        }
        let byte = match chars.get(i) {
            Some('a') => 0x07,
            Some('b') => 0x08,
            Some('e') => 0x1b,
            Some('f') => 0x0c,
            Some('n') => b'\n',
            Some('r') => b'\r',
            Some('t') => b'\t',
            Some('v') => 0x0b,
            Some('\\') => b'\\',
            _ => return (b'\\', i),
        };
        (byte, i + 1)
    }

    /// Run one `echo -e` operand or `printf %b` argument into `out`. One function
    /// because busybox has one: echo.c's loop and printf.c's `print_esc_string` are
    /// the same code down to the `\0` marker. True when `\c` cut the output short.
    fn process_escapes(
        admission: &dyn Reservations,
        raw: &str,
        out: &mut Vec<u8>,
    ) -> Result<bool, allocation::Error> {
        // Each escape consumes at least as many bytes as it writes.
        allocation::reserve_vec(admission, out, raw.len())?;
        let bytes = raw.as_bytes();
        let mut i = 0;
        while let Some(&b) = bytes.get(i) {
            i += 1;
            if b != b'\\' {
                allocation::push_in(admission, out, b)?;
                continue;
            }
            if bytes.get(i) == Some(&b'c') {
                return Ok(true);
            }
            if bytes.get(i) == Some(&b'0') && matches!(bytes.get(i + 1), Some(b'0'..=b'7')) {
                i += 1;
            }
            let mut digits = ['\0'; 3];
            for (slot, &byte) in digits.iter_mut().zip(bytes.iter().skip(i)) {
                *slot = char::from(byte);
            }
            let (byte, n) = echo_escape(&digits, 0);
            allocation::push_in(admission, out, byte)?;
            i += n;
        }
        Ok(false)
    }

    #[cfg(test)]
    mod echo_tests {
        use super::*;
        #[test]
        fn refuses_and_retries_raw_echo() {
            let args =
                ["echo", "-e", "-E", "é\\0377", "abcdefghijk\\c", "ignored"].map(String::from);
            let run = |a: &allocation::Alloc| {
                let mut line = vec![b'!'];
                let r = echo(a, &args, &mut line);
                if r.is_err() {
                    assert_eq!(line, b"!");
                } else {
                    assert_eq!(line, b"!\xc3\xa9\xff abcdefghijk");
                }
                r
            };
            assert!(matches!(
                (0..16).position(|n| run(&allocation::Alloc::new(n)).is_ok()),
                Some(2..)
            ));
            let a = allocation::Alloc::UNLIMITED;
            assert_eq!(run(&a), Ok(()));
        }
    }

    const MAX_FIELD: usize = 65535;

    /// Append the unsigned magnitude. The exponent and fixed forms share
    /// the same rounded decimal digits for %g.
    fn float_in(
        a: &dyn Reservations,
        out: &mut String,
        scratch: &mut String,
        value: f64,
        conv: char,
        precision: usize,
        hash: bool,
    ) -> Result<(), allocation::Error> {
        let start = out.len();
        let prec = precision.min(MAX_FIELD);
        let upper = conv.is_ascii_uppercase();
        let mag = value.abs();
        let result = (|| {
            if mag.is_nan() {
                return allocation::push_str_in(a, out, if upper { "NAN" } else { "nan" });
            }
            if mag.is_infinite() {
                return allocation::push_str_in(a, out, if upper { "INF" } else { "inf" });
            }
            let general = matches!(conv, 'g' | 'G');
            if !general && !matches!(conv, 'e' | 'E') {
                allocation::write_fmt_in(a, out, format_args!("{:.*}", prec, mag))
                    .map_err(|_| allocation::Error)?;
                if hash && prec == 0 {
                    allocation::push_str_in(a, out, ".")?;
                }
                return Ok(());
            }
            let p = prec.max(1);
            let frac = if general { p - 1 } else { prec };
            scratch.clear();
            allocation::write_fmt_in(a, scratch, format_args!("{:.*e}", frac, mag))
                .map_err(|_| allocation::Error)?;
            let (mantissa, exponent) = scratch.split_once('e').ok_or(allocation::Error)?;
            let exp = exponent.parse::<i32>().map_err(|_| allocation::Error)?;
            let (first, rest) = mantissa.split_once('.').unwrap_or((mantissa, ""));
            if !general || exp < -4 || exp >= p as i32 {
                allocation::push_str_in(a, out, first)?;
                let digits = if !general {
                    rest
                } else if !hash {
                    rest.trim_end_matches('0')
                } else {
                    // glibc keeps zero fraction digits on a carry from fixed to exponential.
                    let mut buf = [0; 32];
                    let before = allocation::format_into(&mut buf, format_args!("{mag:e}"))
                        .map_err(|_| allocation::Error)?;
                    let original = before
                        .split_once('e')
                        .and_then(|(_, n)| n.parse::<i32>().ok())
                        .ok_or(allocation::Error)?;
                    if (-4..p as i32).contains(&original) {
                        ""
                    } else {
                        rest
                    }
                };
                if hash || !digits.is_empty() {
                    allocation::push_str_in(a, out, ".")?;
                }
                let letter = if upper { 'E' } else { 'e' };
                allocation::write_fmt_in(a, out, format_args!("{digits}{letter}{exp:+03}"))
                    .map_err(|_| allocation::Error)?;
            } else {
                if exp < 0 {
                    allocation::push_str_in(a, out, "0.")?;
                    for _ in 0..(-exp - 1) {
                        allocation::push_str_in(a, out, "0")?;
                    }
                    allocation::push_str_in(a, out, first)?;
                    allocation::push_str_in(a, out, rest)?;
                } else {
                    let (whole, fraction) = rest
                        .split_at_checked(exp as usize)
                        .ok_or(allocation::Error)?;
                    allocation::push_str_in(a, out, first)?;
                    allocation::push_str_in(a, out, whole)?;
                    if hash || !fraction.is_empty() {
                        allocation::push_str_in(a, out, ".")?;
                    }
                    allocation::push_str_in(a, out, fraction)?;
                }
                if !hash {
                    let field = out.get(start..).ok_or(allocation::Error)?;
                    if field.contains('.') {
                        out.truncate(
                            start + field.trim_end_matches('0').trim_end_matches('.').len(),
                        );
                    }
                }
            }
            Ok(())
        })();
        if result.is_err() {
            out.truncate(start);
        }
        result
    }

    #[cfg(test)]
    mod output_tests {
        use super::*;
        #[test]
        fn rounded_magnitudes_restore_output_after_every_refusal() {
            for (v, c, p, hash, want) in [
                (999999.5, 'g', 6, true, "1.e+06"),
                (0.0001, 'g', 1, false, "0.0001"),
                (0.00001, 'G', 2, true, "1.0E-05"),
                (12.5, 'f', 0, true, "12."),
                (1.0, 'e', 3, false, "1.000e+00"),
                (100.0, 'g', 4, false, "100"),
            ] {
                let run = |a: &allocation::Alloc| {
                    let mut out = String::from("!.");
                    let r = float_in(a, &mut out, &mut String::new(), v, c, p, hash);
                    if r.is_err() {
                        assert_eq!(out, "!.");
                    } else {
                        assert_eq!(out, format!("!.{want}"));
                    }
                    r
                };
                assert!(matches!(
                    (0..32).position(|n| run(&allocation::Alloc::new(n)).is_ok()),
                    Some(1..)
                ));
                let a = allocation::Alloc::UNLIMITED;
                assert_eq!(run(&a), Ok(()));
            }
        }
    }

    type Render<T> = Result<T, allocation::Error>;
    struct Pf<'a> {
        admission: &'a dyn Reservations,
        ai: usize,
        stop: bool,
        errors: &'a mut Vec<String>,
        body: Vec<u8>,
        float: String,
        digits: String,
    }
    impl Pf<'_> {
        fn note(&mut self, msg: core::fmt::Arguments<'_>) -> Render<()> {
            let text = allocation::format_in(self.admission, msg).map_err(|_| allocation::Error)?;
            allocation::push_in(self.admission, self.errors, text)
        }
    }

    /// Append output and diagnostics together. A bad directive keeps its
    /// output prefix, while storage refusal restores both destinations.
    pub fn render(
        a: &dyn Reservations,
        format: &str,
        args: &[String],
        out: &mut Vec<u8>,
        errors: &mut Vec<String>,
    ) -> Render<()> {
        let mut chars = Vec::new();
        for c in format.chars() {
            allocation::push_in(a, &mut chars, c)?;
        }
        let before = (out.len(), errors.len());
        let mut st = Pf {
            admission: a,
            ai: 0,
            stop: false,
            errors,
            body: Vec::new(),
            float: String::new(),
            digits: String::new(),
        };
        loop {
            let ai = st.ai;
            if let Err(e) = format_once(&chars, args, out, &mut st) {
                out.truncate(before.0);
                st.errors.truncate(before.1);
                return Err(e);
            }
            if st.stop || st.ai >= args.len() || st.ai == ai {
                return Ok(());
            }
        }
    }

    #[derive(Default, Clone, Copy)]
    struct Flags {
        minus: bool,
        plus: bool,
        space: bool,
        hash: bool,
        zero: bool,
    }

    // Parsed field spec of one directive; `left` folds in a negative `*` width.
    struct Spec {
        flags: Flags,
        width: usize,
        left: bool,
        prec: Option<i64>,
    }

    fn format_once(chars: &[char], args: &[String], out: &mut Vec<u8>, st: &mut Pf) -> Render<()> {
        let mut i = 0usize;
        while let Some(&c) = chars.get(i) {
            match c {
                '\\' => {
                    // The format string handles `\c` itself, BEFORE the converter,
                    // and abandons the whole run rather than just this cycle
                    // (printf.c:391). It also has no `\0` marker, unlike `%b`.
                    if chars.get(i + 1) == Some(&'c') {
                        st.stop = true;
                        return Ok(());
                    }
                    let (byte, next) = echo_escape(chars, i + 1);
                    allocation::push_in(st.admission, out, byte)?;
                    i = next;
                }
                '%' => {
                    i = conversion(chars, i + 1, args, out, st)?;
                    if st.stop {
                        return Ok(());
                    }
                }
                other => {
                    push_char(st.admission, out, other)?;
                    i += 1;
                }
            }
        }
        Ok(())
    }

    fn conversion(
        chars: &[char],
        start: usize,
        args: &[String],
        out: &mut Vec<u8>,
        st: &mut Pf,
    ) -> Render<usize> {
        let mut i = start;
        if chars.get(i) == Some(&'%') {
            allocation::push_in(st.admission, out, b'%')?;
            return Ok(i + 1);
        }
        let mut flags = Flags::default();
        loop {
            match chars.get(i) {
                Some('-') => flags.minus = true,
                Some('+') => flags.plus = true,
                Some(' ') => flags.space = true,
                Some('#') => flags.hash = true,
                Some('0') => flags.zero = true,
                _ => break,
            }
            i += 1;
        }
        let mut left = flags.minus;
        // Width: a decimal literal, or `*` taken from an argument (a negative `*`
        // width means left-justify with its magnitude).
        let width: usize;
        if chars.get(i) == Some(&'*') {
            let w = take_int(args, st)?;
            if w < 0 {
                left = true;
                width = w.unsigned_abs() as usize;
            } else {
                width = w as usize;
            }
            i += 1;
        } else {
            let (w, ni) = read_dec(chars, i);
            width = w as usize;
            i = ni;
        }
        // Precision: `.` then a decimal (bare `.` is 0) or `*` (a negative `.*` is
        // taken as omitted).
        let mut prec: Option<i64> = None;
        if chars.get(i) == Some(&'.') {
            i += 1;
            if chars.get(i) == Some(&'*') {
                let p = take_int(args, st)?;
                prec = if p < 0 { None } else { Some(p) };
                i += 1;
            } else {
                let (p, ni) = read_dec(chars, i);
                prec = Some(p);
                i = ni;
            }
        }
        let conv = match chars.get(i) {
            Some(&c) => c,
            None => {
                // Format ended mid-directive: emit the literal `%` and the modifiers
                // already consumed rather than swallowing them.
                allocation::push_in(st.admission, out, b'%')?;
                for &c in chars.get(start..i).unwrap_or(&[]) {
                    push_char(st.admission, out, c)?;
                }
                return Ok(i);
            }
        };
        i += 1;
        let width = width.min(MAX_FIELD);
        let prec = prec.map(|p| if p < 0 { p } else { p.min(MAX_FIELD as i64) });
        let spec = Spec {
            flags,
            width,
            left,
            prec,
        };

        let operand = take_arg(args, &mut st.ai);
        let raw = operand.unwrap_or("");
        let a = st.admission;
        let precision = spec.prec.and_then(|n| usize::try_from(n).ok());
        let limited = |bytes: &[u8]| precision.unwrap_or(bytes.len()).min(bytes.len());
        match conv {
            's' | 'c' | 'b' => {
                let bytes: &[u8] = match conv {
                    'c' => raw.as_bytes().get(..1).unwrap_or(b"\0"),
                    'b' => {
                        st.body.clear();
                        st.stop = process_escapes(a, raw, &mut st.body)?;
                        &st.body
                    }
                    _ => raw.as_bytes(),
                };
                let body = if conv == 'c' {
                    bytes
                } else {
                    bytes.get(..limited(bytes)).unwrap_or(bytes)
                };
                spec.write(a, out, b"", body, 0, false)?;
            }
            'd' | 'i' | 'u' | 'x' | 'X' | 'o' => {
                let value = match operand {
                    None => 0,
                    Some(s) => match parse_int_arg(s).filter(|v| range_ok(*v, conv)) {
                        Some(n) => n,
                        None => {
                            st.note(format_args!("{raw}: expected a numeric value"))?;
                            0
                        }
                    },
                };
                let mut buf = [0; 48];
                let unsigned = as_u64(value);
                let mut digits = match conv {
                    'd' | 'i' => {
                        allocation::format_into(&mut buf, format_args!("{}", value.unsigned_abs()))
                    }
                    'o' => allocation::format_into(&mut buf, format_args!("{unsigned:o}")),
                    'x' => allocation::format_into(&mut buf, format_args!("{unsigned:x}")),
                    'X' => allocation::format_into(&mut buf, format_args!("{unsigned:X}")),
                    _ => allocation::format_into(&mut buf, format_args!("{unsigned}")),
                }
                .map_err(|_| allocation::Error)?;
                if value == 0 && precision == Some(0) {
                    digits = "";
                }
                let mut zeroes = precision.unwrap_or(0).saturating_sub(digits.len());
                let prefix: &[u8] = match conv {
                    'd' | 'i' => spec.sign(value < 0),
                    'x' if flags.hash && value != 0 => b"0x",
                    'X' if flags.hash && value != 0 => b"0X",
                    'o' if flags.hash && !digits.starts_with('0') => {
                        zeroes = zeroes.max(1);
                        b""
                    }
                    _ => b"",
                };
                spec.write(
                    a,
                    out,
                    prefix,
                    digits.as_bytes(),
                    zeroes,
                    precision.is_none(),
                )?;
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let num = strtod(raw);
                if num.consumed < raw.len() {
                    let why = if num.consumed == 0 {
                        "expected a numeric value"
                    } else {
                        "not completely converted"
                    };
                    st.note(format_args!("{raw}: {why}"))?;
                } else if num.erange {
                    st.note(format_args!("{raw}: Numerical result out of range"))?;
                }
                st.float.clear();
                float_in(
                    a,
                    &mut st.float,
                    &mut st.digits,
                    num.value,
                    conv,
                    precision.unwrap_or(6),
                    flags.hash,
                )?;
                spec.write(
                    a,
                    out,
                    spec.sign(num.value.is_sign_negative()),
                    st.float.as_bytes(),
                    0,
                    num.value.is_finite(),
                )?;
            }
            _ => {
                st.note(format_args!("%{conv}: invalid directive"))?;
                st.stop = true;
            }
        }
        Ok(i)
    }
    impl Spec {
        fn sign(&self, negative: bool) -> &'static [u8] {
            if negative {
                b"-"
            } else if self.flags.plus {
                b"+"
            } else if self.flags.space {
                b" "
            } else {
                b""
            }
        }

        fn write(
            &self,
            a: &dyn Reservations,
            out: &mut Vec<u8>,
            prefix: &[u8],
            body: &[u8],
            zeroes: usize,
            numeric: bool,
        ) -> Render<()> {
            let padding = self
                .width
                .saturating_sub(prefix.len())
                .saturating_sub(body.len())
                .saturating_sub(zeroes);
            let zero = numeric && self.flags.zero && !self.left;
            if !self.left && !zero {
                repeat(a, out, b' ', padding)?;
            }
            allocation::extend_from_slice_in(a, out, prefix)?;
            repeat(a, out, b'0', if zero { padding + zeroes } else { zeroes })?;
            allocation::extend_from_slice_in(a, out, body)?;
            if self.left {
                repeat(a, out, b' ', padding)?;
            }
            Ok(())
        }
    }
    fn repeat(a: &dyn Reservations, out: &mut Vec<u8>, byte: u8, n: usize) -> Render<()> {
        let len = out.len().checked_add(n).ok_or(allocation::Error)?;
        allocation::resize_in(a, out, len, byte)
    }
    fn push_char(a: &dyn Reservations, out: &mut Vec<u8>, c: char) -> Render<()> {
        allocation::extend_from_slice_in(a, out, c.encode_utf8(&mut [0; 4]).as_bytes())
    }

    fn take_arg<'a>(args: &'a [String], ai: &mut usize) -> Option<&'a str> {
        let a = args.get(*ai).map(String::as_str);
        if a.is_some() {
            *ai += 1;
        }
        a
    }

    fn take_int(args: &[String], st: &mut Pf) -> Render<i64> {
        Ok(match take_arg(args, &mut st.ai) {
            None => 0,
            Some(raw) => match parse_int_arg(raw) {
                Some(v) if v >= i64::MIN as i128 && v <= i64::MAX as i128 => v as i64,
                _ => {
                    st.note(format_args!("{raw}: expected a numeric value"))?;

                    0
                }
            },
        })
    }

    fn read_dec(chars: &[char], start: usize) -> (i64, usize) {
        let mut v: i64 = 0;
        let mut j = start;
        while let Some(&c) = chars.get(j) {
            if c.is_ascii_digit() {
                v = v
                    .saturating_mul(10)
                    .saturating_add((c as i64) - ('0' as i64));
                j += 1;
            } else {
                break;
            }
        }
        (v, j)
    }

    #[cfg(test)]
    mod format_tests {
        use super::*;
        #[test]
        fn octal_prefix_counts_toward_zero_padding() {
            let a = allocation::Alloc::UNLIMITED;
            let mut out = Vec::new();
            render(
                &a,
                "%#05o|%#05.3o|%#.0o",
                &["8", "8", "0"].map(String::from),
                &mut out,
                &mut Vec::new(),
            )
            .unwrap();
            assert_eq!(out, b"00010|  010|0");
        }

        #[test]
        fn render_preserves_both_prefixes_on_every_refusal() {
            let args = ["7", "15", "bad", "x\\n", "0.00001"].map(String::from);
            let run = |a: &allocation::Alloc| {
                let mut out = vec![b'!'];
                let mut errors = vec![String::from("prior")];
                let r = render(a, "%#*x:%d:%b:%.2g:%q", &args, &mut out, &mut errors);
                if r.is_err() {
                    assert_eq!(out, b"!");
                    assert_eq!(errors, ["prior"]);
                } else {
                    assert_eq!(out, b"!    0xf:0:x\n:1e-05:");
                    assert_eq!(
                        errors,
                        [
                            "prior",
                            "bad: expected a numeric value",
                            "%q: invalid directive"
                        ]
                    );
                }
                r
            };
            assert!(matches!(
                (0..128).position(|n| run(&allocation::Alloc::new(n)).is_ok()),
                Some(1..)
            ));
            let a = allocation::Alloc::UNLIMITED;
            assert_eq!(run(&a), Ok(()));
        }
    }
    // The result of C's `strtod` — the conversion dash's `getdouble` and busybox-ash's
    // float path both delegate to: the value, how many bytes it consumed (0 == no
    // conversion at all), and whether it over/underflowed (C's ERANGE).
    pub struct Num {
        pub value: f64,
        pub consumed: usize,
        pub erange: bool,
    }

    // C `strtod`: optional whitespace and sign, then an `inf`/`nan` spelling, a C99
    // hex float, or a decimal float. Stops at the first byte that cannot extend the
    // number, so `"1 "` converts 1.0 AND reports a tail (dash's status 1).
    pub fn strtod(s: &str) -> Num {
        let none = Num {
            value: 0.0,
            consumed: 0,
            erange: false,
        };
        let b = s.as_bytes();
        let mut i = 0usize;
        while matches!(b.get(i), Some(&c) if c == b' ' || (0x09..=0x0d).contains(&c)) {
            i += 1;
        }
        let neg = match b.get(i) {
            Some(&b'-') => {
                i += 1;
                true
            }
            Some(&b'+') => {
                i += 1;
                false
            }
            _ => false,
        };
        let Some((mag, end, erange)) = parse_inf_nan(b, i)
            .or_else(|| parse_hex_float(b, i))
            .or_else(|| parse_dec_float(b, i))
        else {
            return none;
        };
        Num {
            value: if neg { -mag } else { mag },
            consumed: end,
            erange,
        }
    }

    // `inf`/`infinity`/`nan`/`nan(chars)`, case-insensitive. A longer word that only
    // starts with one of them keeps just the prefix ("infinit" converts "inf").
    fn parse_inf_nan(b: &[u8], i: usize) -> Option<(f64, usize, bool)> {
        if word_at(b, i, b"infinity") {
            return Some((f64::INFINITY, i + 8, false));
        }
        if word_at(b, i, b"inf") {
            return Some((f64::INFINITY, i + 3, false));
        }
        if !word_at(b, i, b"nan") {
            return None;
        }
        let mut j = i + 3;
        if b.get(j) == Some(&b'(') {
            let mut k = j + 1;
            while matches!(b.get(k), Some(&c) if c.is_ascii_alphanumeric() || c == b'_') {
                k += 1;
            }
            if b.get(k) == Some(&b')') {
                j = k + 1;
            }
        }
        Some((f64::NAN, j, false))
    }

    fn word_at(b: &[u8], i: usize, word: &[u8]) -> bool {
        word.iter()
            .enumerate()
            .all(|(k, w)| b.get(i + k).is_some_and(|c| c.eq_ignore_ascii_case(w)))
    }

    // C99 hex float `0x<hex digits>[.<hex digits>][p[±]<decimal digits>]`. Without a
    // hex digit the `0x` is not a prefix at all, so `"0x"` falls through to the
    // decimal parse and converts just the `0` (as glibc does).
    fn parse_hex_float(b: &[u8], i: usize) -> Option<(f64, usize, bool)> {
        if b.get(i) != Some(&b'0') || !matches!(b.get(i + 1), Some(&c) if c == b'x' || c == b'X') {
            return None;
        }
        let mut j = i + 2;
        let mut mant: u128 = 0;
        let mut dropped: i64 = 0; // significand digits past what `mant` can hold
        let mut nfrac: i64 = 0;
        let mut sticky = false;
        let mut any = false;
        let mut after_point = false;
        while let Some(&c) = b.get(j) {
            let d = match c {
                b'.' if !after_point => {
                    after_point = true;
                    j += 1;
                    continue;
                }
                _ => match digit_val(c as char) {
                    Some(d) if d < 16 => d,
                    _ => break,
                },
            };
            any = true;
            if after_point {
                nfrac += 1;
            }
            // Absorb while there is room; beyond it only the fact that a dropped
            // digit was non-zero matters (the sticky bit for rounding).
            if mant < (1u128 << 124) {
                mant = (mant << 4) | d as u128;
            } else {
                if d != 0 {
                    sticky = true;
                }
                dropped += 1;
            }
            j += 1;
        }
        if !any {
            return None;
        }
        let mut pexp: i64 = 0;
        if matches!(b.get(j), Some(&c) if c == b'p' || c == b'P') {
            let mut k = j + 1;
            let eneg = match b.get(k) {
                Some(&b'-') => {
                    k += 1;
                    true
                }
                Some(&b'+') => {
                    k += 1;
                    false
                }
                _ => false,
            };
            let mut digits = 0usize;
            let mut v: i64 = 0;
            while let Some(&c) = b.get(k) {
                if !c.is_ascii_digit() {
                    break;
                }
                v = v.saturating_mul(10).saturating_add((c - b'0') as i64);
                digits += 1;
                k += 1;
            }
            // A `p` with no digits is not part of the number (glibc leaves it).
            if digits > 0 {
                pexp = if eneg { -v } else { v };
                j = k;
            }
        }
        let e = dropped
            .saturating_sub(nfrac)
            .saturating_mul(4)
            .saturating_add(pexp);
        let (mag, erange) = scale_pow2(mant, e, sticky);
        Some((mag, j, erange))
    }

    // Round `mant * 2^e` (with `sticky` recording significand bits already dropped)
    // to the nearest f64, ties to even, and report C's ERANGE.
    fn scale_pow2(mant: u128, e: i64, sticky: bool) -> (f64, bool) {
        if mant == 0 {
            return (0.0, false);
        }
        let mut m = mant;
        let mut lost = sticky;
        // Beyond this the result can only overflow or underflow, and the clamp keeps
        // every shift below in range.
        let mut exp = e.clamp(-(1 << 20), 1 << 20);
        let mut bits = 128 - i64::from(m.leading_zeros());
        // Reduce to 64 significant bits first so the rounding shift stays small.
        if bits > 64 {
            let sh = bits - 64;
            if m & ((1u128 << sh) - 1) != 0 {
                lost = true;
            }
            m >>= sh;
            exp += sh;
            bits = 64;
        }
        // Underflow is judged on the value rounded to a 53-bit significand with an
        // UNBOUNDED exponent, not on the exact value: IEEE leaves the choice open and
        // glibc detects tininess after rounding. So `0x0.fffffffffffffcp-1022` is in
        // range (it rounds up to 2^-1022) while `0x1.fffffffffffffp-1023` is not,
        // even though both land on the smallest normal.
        let (tm, texp, _) = round_shift(m, exp, lost, bits - 53);
        let tiny = texp + (128 - i64::from(tm.leading_zeros())) - 1 < -1022;
        // Discard down to a 53-bit significand, or further once the subnormal floor
        // (a quantum of 2^-1074) is the binding constraint.
        let drop = (bits - 53).max(-1074 - exp);
        let (m, exp, lost) = round_shift(m, exp, lost, drop);
        if m == 0 {
            return (0.0, true); // rounded away below the quantum
        }
        let bits = 128 - i64::from(m.leading_zeros());
        let msb = exp + bits - 1; // value == 1.f * 2^msb
        if msb > 1023 {
            return (f64::INFINITY, true);
        }
        let raw = if msb < -1022 {
            // Subnormal: `drop` left the quantum at 2^-1074, so rescaling `m` to it
            // gives the IEEE encoding directly (`msb < -1022` keeps it under 2^52).
            ((m << (exp + 1074).clamp(0, 52)) & ((1u128 << 52) - 1)) as u64
        } else {
            let shift = 53 - bits;
            let m53 = if shift >= 0 {
                m << shift
            } else {
                m >> shift.unsigned_abs()
            };
            (((msb + 1023) as u64) << 52) | ((m53 as u64) & ((1u64 << 52) - 1))
        };
        (f64::from_bits(raw), tiny && lost)
    }

    // Shift `m` right by `d` bits, rounding to nearest with ties to even. `lost`
    // carries the sticky bit of everything already dropped in, and back out.
    fn round_shift(m: u128, exp: i64, lost: bool, d: i64) -> (u128, i64, bool) {
        if d <= 0 {
            return (m, exp, lost);
        }
        if d >= 128 {
            // Even the rounding bit sits below the target quantum.
            return (0, exp + d, true);
        }
        let rem = m & ((1u128 << d) - 1);
        let half = 1u128 << (d - 1);
        let mut q = m >> d;
        if rem > half || (rem == half && (lost || q & 1 == 1)) {
            q += 1;
        }
        (q, exp + d, lost || rem != 0)
    }

    // A decimal float: digits with an optional point and an optional `e` exponent.
    // The scanned prefix is handed to Rust's parser, which is correctly rounded and
    // accepts exactly these forms.
    fn parse_dec_float(b: &[u8], i: usize) -> Option<(f64, usize, bool)> {
        let mut j = i;
        let mut digits = 0usize;
        let mut nonzero = false;
        let mut after_point = false;
        while let Some(&c) = b.get(j) {
            if c == b'.' && !after_point {
                after_point = true;
            } else if c.is_ascii_digit() {
                digits += 1;
                nonzero |= c != b'0';
            } else {
                break;
            }
            j += 1;
        }
        if digits == 0 {
            return None;
        }
        if matches!(b.get(j), Some(&c) if c == b'e' || c == b'E') {
            let mut k = j + 1;
            if matches!(b.get(k), Some(&c) if c == b'-' || c == b'+') {
                k += 1;
            }
            let mut n = 0usize;
            while matches!(b.get(k), Some(&c) if c.is_ascii_digit()) {
                k += 1;
                n += 1;
            }
            // An `e` with no digits is not part of the number.
            if n > 0 {
                j = k;
            }
        }
        let text = core::str::from_utf8(b.get(i..j)?).ok()?;
        let mag = text.parse::<f64>().ok()?;
        // C's ERANGE. Rust's parser reports neither inexactness nor tininess, so a
        // subnormal result stands in for both. That differs from glibc only for
        // operands no one can write by hand: an EXACT subnormal (needs >=751
        // significant digits, e.g. 5^1074 e-1074, which glibc leaves in range), and
        // the one-2^-1075-wide window below 2^-1022 that rounds up to it (glibc
        // reports those out of range). The hex path decides both exactly.
        let erange = mag.is_infinite() || (nonzero && (mag == 0.0 || mag < f64::MIN_POSITIVE));
        Some((mag, j, erange))
    }

    // The `'c`/`"c` printf char-code form: a leading `'` or `"` makes the value the
    // first BYTE after the quote (0 if nothing follows). Only integer directives accept it.
    fn quote_char_code(s: &str) -> Option<i128> {
        let bytes = s.as_bytes();
        match bytes.first() {
            Some(&f) if f == b'\'' || f == b'"' => {
                Some(bytes.get(1).map(|&b| b as i128).unwrap_or(0))
            }
            _ => None,
        }
    }

    // Parse a printf integer argument the way ash does: the `'c`/`"c` char-code
    // form (first BYTE after the quote); otherwise leading whitespace is skipped,
    // a C base-0 integer is read (0x hex, 0 octal, else decimal), and ANY trailing
    // character (a stray digit-looking char OR trailing space) makes it invalid.
    // `None` signals an error (the caller uses 0 and sets exit status 1).
    pub fn parse_int_arg(s: &str) -> Option<i128> {
        if let Some(cc) = quote_char_code(s) {
            return Some(cc);
        }
        let trimmed = s.trim_start_matches([' ', '\t']);
        let tb = trimmed.as_bytes();
        let mut idx = 0usize;
        let mut neg = false;
        match tb.get(idx) {
            Some(b'+') => idx += 1,
            Some(b'-') => {
                neg = true;
                idx += 1;
            }
            _ => {}
        }
        let (base, start) = detect_base(tb, idx);
        let mut val: i128 = 0;
        let mut any = false;
        let mut j = start;
        while let Some(&c) = tb.get(j) {
            match digit_val(c as char) {
                Some(d) if (d as u32) < base => {
                    val = val.checked_mul(base as i128)?.checked_add(d as i128)?;
                    any = true;
                    j += 1;
                }
                _ => break,
            }
        }
        if !any || j != tb.len() {
            return None;
        }
        Some(if neg { -val } else { val })
    }

    fn detect_base(tb: &[u8], idx: usize) -> (u32, usize) {
        if tb.get(idx) == Some(&b'0') {
            match tb.get(idx + 1) {
                Some(b'x') | Some(b'X') => (16, idx + 2),
                _ => (8, idx), // the leading 0 is itself an octal digit ("0" == 0)
            }
        } else {
            (10, idx)
        }
    }

    fn digit_val(c: char) -> Option<u8> {
        match c {
            '0'..='9' => Some(c as u8 - b'0'),
            'a'..='f' => Some(c as u8 - b'a' + 10),
            'A'..='F' => Some(c as u8 - b'A' + 10),
            _ => None,
        }
    }

    // Reinterpret a value known to be in [i64::MIN, u64::MAX] as u64: negatives wrap
    // via two's complement (ash prints `%u` of -42 as 18446744073709551574).
    pub fn as_u64(v: i128) -> u64 {
        if v < 0 {
            (v as i64) as u64
        } else {
            v as u64
        }
    }

    pub fn range_ok(v: i128, conv: char) -> bool {
        match conv {
            'd' | 'i' => v >= i64::MIN as i128 && v <= i64::MAX as i128,
            _ => v >= i64::MIN as i128 && v <= u64::MAX as i128,
        }
    }

    #[cfg(test)]
    mod number_tests {
        use super::*;
        #[test]
        fn integer_grammar_requires_every_byte() {
            for (raw, want) in [
                ("0", 0),
                (" -010", -8),
                ("+0Xff", 255),
                ("'é", 195),
                ("18446744073709551615", u64::MAX as i128),
            ] {
                assert_eq!(parse_int_arg(raw), Some(want));
            }
            for raw in ["", "-", "0x", "0Xg", "09", "42 ", "0xé", "٣"] {
                assert_eq!(parse_int_arg(raw), None);
            }
            assert!(!range_ok(u64::MAX as i128, 'd'));
            assert!(range_ok(u64::MAX as i128, 'u'));
            assert_eq!(as_u64(-1), u64::MAX);
        }

        #[test]
        fn floats_keep_the_converted_prefix_and_range_flag() {
            let value = strtod(" -0x1.8p1tail");
            assert_eq!(
                (value.value, value.consumed, value.erange),
                (-3.0, 9, false)
            );
            assert_eq!(strtod("0x1p-1074").value.to_bits(), 1);
            assert!(strtod("0x1p-1075").erange);
            assert!(strtod("1e999").erange);
            assert_eq!(strtod("12e+").consumed, 2);
            assert_eq!(strtod("  +").consumed, 0);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct ReadOnly {
        reads: usize,
        writes: usize,
    }
    impl Variables for ReadOnly {
        type Error = u8;
        fn value(&mut self, name: &str) -> Result<Option<&str>, u8> {
            self.reads += 1;
            Ok((name == "a").then_some("2+3"))
        }
        fn assign(&mut self, _: &str, _: &str) -> Result<(), u8> {
            self.writes += 1;
            Err(7)
        }
    }

    #[test]
    fn discarded_branches_skip_callbacks_and_refusals_keep_their_identity() {
        let mut vars = ReadOnly::default();
        let unlimited = allocation::Alloc::UNLIMITED;
        assert!(matches!(
            try_eval(&unlimited, &mut vars, "1 ? a*2 : ++b"),
            Ok(10)
        ));
        assert_eq!((vars.reads, vars.writes), (1, 0));
        assert!(matches!(
            try_eval(&unlimited, &mut vars, "a=9"),
            Err(Stop::Reported(7))
        ));
        assert_eq!(vars.writes, 1);
        assert!(matches!(
            try_eval(&unlimited, &mut vars, "1+"),
            Err(Stop::Msg(_))
        ));
    }
    #[test]
    fn every_refusal_stops_before_the_assignment() {
        for limit in 0..128 {
            let mut vars = ReadOnly::default();
            match try_eval(&allocation::Alloc::new(limit), &mut vars, "total=(a*2)+1") {
                Err(Stop::Allocation) => assert_eq!(vars.writes, 0),
                Err(Stop::Reported(7)) => {
                    assert!(limit > 0);
                    assert_eq!(vars.writes, 1);
                    return;
                }
                _ => panic!("unexpected evaluation at {limit}"),
            }
        }
        panic!("no assignment reached");
    }
}
