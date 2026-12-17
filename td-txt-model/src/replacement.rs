//! Compile and apply sed replacements with caller-provided storage.
use crate::allocation::{self, push_in, Reservations};
use crate::escapes::{escape_byte, Esc};
use td_std::prelude::*;

#[derive(Debug, PartialEq, Eq)]
pub enum CompileError {
    Syntax(&'static str),
    Memory,
}

impl From<allocation::Error> for CompileError {
    fn from(_: allocation::Error) -> Self {
        Self::Memory
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Half {
    Pattern,
    Replacement,
}

/// Scan one delimited half within its script part. A syntax error leaves
/// the cursor at the offending newline or EOF for diagnostics. Storage
/// refusal leaves the cursor available for a retry.
pub fn scan_half(
    a: &impl Reservations,
    part: &[u8],
    pos: &mut usize,
    delim: u8,
    half: Half,
    unterminated: &'static str,
    out: &mut Vec<u8>,
) -> Result<(), CompileError> {
    let start = *pos;
    let before = out.len();
    let byte = |p: &mut usize| {
        let b = part
            .get(*p)
            .copied()
            .filter(|b| *b != b'\n')
            .ok_or(CompileError::Syntax(unterminated))?;
        *p += 1;
        Ok::<_, CompileError>(b)
    };
    let result = (|| loop {
        let b = byte(pos)?;
        if b == delim {
            return Ok(());
        }
        if b == b'\\' {
            let next = *part.get(*pos).ok_or(CompileError::Syntax(unterminated))?;
            *pos += 1;
            // A replacement's escaped ampersand stays literal even when
            // the ampersand itself delimits the command.
            if next != b'\n' && (next != delim || (half == Half::Replacement && delim == b'&')) {
                push_in(a, out, b'\\')?;
            }
            push_in(a, out, next)?;
        } else {
            push_in(a, out, b)?;
            if b == b'[' && half == Half::Pattern {
                let mut ch = byte(pos)?;
                for leading in *b"^]" {
                    if ch == leading {
                        push_in(a, out, ch)?;
                        ch = byte(pos)?;
                    }
                }
                let mut state = crate::escapes::BracketScan::Plain;
                while let Some(next) = state.after(ch) {
                    state = next;
                    push_in(a, out, ch)?;
                    ch = byte(pos)?;
                }
                push_in(a, out, b']')?;
            }
        }
    })();
    if result.is_err() {
        out.truncate(before);
    }
    if result == Err(CompileError::Memory) {
        *pos = start;
    }
    result
}

/// A byte translation compiled once for every record the command selects.
#[derive(Debug)]
pub struct Translation(Vec<u8>);

impl Translation {
    pub fn parse(
        a: &impl Reservations,
        part: &[u8],
        pos: &mut usize,
    ) -> Result<Self, CompileError> {
        const END: &str = "unterminated `y' command";
        let start = *pos;
        let result = (|| {
            let delim = *part.get(*pos).ok_or(CompileError::Syntax(END))?;
            *pos += 1;
            let mut operand = || {
                let mut bytes = Vec::new();
                scan_half(a, part, pos, delim, Half::Replacement, END, &mut bytes)?;
                crate::escapes::normalize_buffer(bytes).map_err(CompileError::Syntax)
            };
            let from = operand()?;
            let to = operand()?;
            if from.len() != to.len() {
                return Err(CompileError::Syntax(
                    "strings for `y' command are different lengths",
                ));
            }
            let mut table = allocation::with_capacity_in(a, 256)?;
            for byte in u8::MIN..=u8::MAX {
                push_in(a, &mut table, byte)?;
            }
            for (source, target) in from.into_iter().zip(to) {
                if let Some(slot) = table.get_mut(usize::from(source)) {
                    *slot = target;
                }
            }
            Ok(Self(table))
        })();
        if matches!(result, Err(CompileError::Memory)) {
            *pos = start;
        }
        result
    }

    pub fn apply(&self, pattern: &mut [u8]) {
        for b in pattern {
            if let Some(mapped) = self.0.get(usize::from(*b)) {
                *b = *mapped;
            }
        }
    }
}

/// One piece of an `s///` replacement.
#[derive(Debug)]
pub enum Repl {
    Literal(Vec<u8>),
    Group(usize),
    Case(CaseOp),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseOp {
    Upper,
    Lower,
    UpperOne,
    LowerOne,
    End,
}

/// Split a replacement into literals, group references and case operators.
/// `posix` drops the five case operators, GNU's third `--posix` rule after the
/// compiler's and `normalize_regex`'s (the fourth is at the caller, where an
/// out-of-range group reference stops being an error): each becomes the LITERAL letter,
/// so `s/a/\Ux/` yields `Ux`. Nothing else in a replacement moves -- `\1`, `&`,
/// `\&`, the `\x`/`\o`/`\d` bytes and `\n` are the same either way -- and the
/// five need no arm of their own here, an unknown escape ALREADY shedding its
/// backslash and keeping its letter, which is exactly the answer.
pub fn compile_replacement(
    a: &impl Reservations,
    raw: &[u8],
    posix: bool,
    out: &mut Vec<Repl>,
) -> Result<(), CompileError> {
    let before = out.len();
    let result = compile(a, raw, posix, out);
    if result.is_err() {
        out.truncate(before);
    }
    result
}
fn compile(
    a: &impl Reservations,
    raw: &[u8],
    posix: bool,
    out: &mut Vec<Repl>,
) -> Result<(), CompileError> {
    let mut lit: Vec<u8> = Vec::new();
    fn flush(
        a: &impl Reservations,
        lit: &mut Vec<u8>,
        out: &mut Vec<Repl>,
    ) -> Result<(), allocation::Error> {
        if !lit.is_empty() {
            push_in(a, out, Repl::Literal(core::mem::take(lit)))?;
        }
        Ok(())
    }
    let mut i = 0usize;
    while let Some(b) = raw.get(i).copied() {
        i += 1;
        match b {
            b'&' => {
                flush(a, &mut lit, out)?;
                push_in(a, out, Repl::Group(0))?;
            }
            b'\\' => {
                let Some(n) = raw.get(i).copied() else {
                    push_in(a, &mut lit, b'\\')?;
                    break;
                };
                match n {
                    b'0'..=b'9' => {
                        i += 1;
                        flush(a, &mut lit, out)?;
                        push_in(a, out, Repl::Group(usize::from(n - b'0')))?;
                    }
                    b'U' | b'L' | b'u' | b'l' | b'E' if !posix => {
                        i += 1;
                        flush(a, &mut lit, out)?;
                        push_in(
                            a,
                            out,
                            Repl::Case(match n {
                                b'U' => CaseOp::Upper,
                                b'L' => CaseOp::Lower,
                                b'u' => CaseOp::UpperOne,
                                b'l' => CaseOp::LowerOne,
                                _ => CaseOp::End,
                            }),
                        )?;
                    }
                    // Unlike a pattern, a decoded byte lands here as a LITERAL:
                    // `\x26` is an ampersand that does not stand for the match,
                    // which is how the corpus's amp-escape case writes one.
                    _ => match escape_byte(raw, &mut i).map_err(CompileError::Syntax)? {
                        Esc::Byte(c) => push_in(a, &mut lit, c)?,
                        Esc::Other => {
                            push_in(a, &mut lit, n)?; // `\&`, `\\` and `\<newline>` shed the backslash
                            i += 1;
                        }
                        Esc::Bare => push_in(a, &mut lit, b'\\')?,
                    },
                }
            }
            _ => push_in(a, &mut lit, b)?,
        }
    }
    flush(a, &mut lit, out)?;
    Ok(())
}

/// The highest `\N` a replacement names, for validation against the pattern.
pub fn max_group(repl: &[Repl]) -> Option<usize> {
    repl.iter()
        .filter_map(|r| match r {
            Repl::Group(n) if *n > 0 => Some(*n),
            _ => None,
        })
        .max()
}

/// `\U`/`\L` set a run; `\u`/`\l` apply to the next byte only; `\E` clears both.
#[derive(Default)]
struct CaseState {
    run: Option<CaseOp>,
    once: Option<CaseOp>,
}

fn push_cased(
    a: &impl Reservations,
    bytes: &[u8],
    state: &mut CaseState,
    out: &mut Vec<u8>,
) -> Result<(), allocation::Error> {
    allocation::reserve_vec(a, out, bytes.len())?;
    for b in bytes {
        let mut c = *b;
        if let Some(one) = state.once.take() {
            c = if one == CaseOp::UpperOne {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
        } else if let Some(run) = state.run {
            c = if run == CaseOp::Upper {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
        }
        push_in(a, out, c)?;
    }
    Ok(())
}

/// Expand one `s///` replacement against a match.
pub fn expand(
    a: &impl Reservations,
    repl: &[Repl],
    hay: &[u8],
    group: impl Fn(usize) -> Option<(usize, usize)>,
    out: &mut Vec<u8>,
) -> Result<(), allocation::Error> {
    let before = out.len();
    let result = (|| {
        let mut state = CaseState::default();
        for piece in repl {
            match piece {
                Repl::Literal(text) => push_cased(a, text, &mut state, out)?,
                Repl::Group(n) => {
                    if let Some((s, e)) = group(*n) {
                        let text = hay.get(s..e).unwrap_or_default();
                        push_cased(a, text, &mut state, out)?;
                    }
                }
                Repl::Case(CaseOp::End) => state = CaseState::default(),
                Repl::Case(op @ (CaseOp::Upper | CaseOp::Lower)) => {
                    state.run = Some(*op);
                    state.once = None;
                }
                Repl::Case(op) => state.once = Some(*op),
            }
        }

        Ok(())
    })();
    if result.is_err() {
        out.truncate(before);
    }
    result
}

#[derive(Debug)]
pub enum ApplyError {
    Regex(crate::regex::Error),
    Storage,
}

/// Append a complete substitution result, restoring the original prefix
/// on regex failure or refused growth.
pub fn substitute(
    a: &impl Reservations,
    re: &crate::regex::Regex,
    repl: &[Repl],
    hay: &[u8],
    global: bool,
    occurrence: u64,
    out: &mut Vec<u8>,
) -> Result<bool, ApplyError> {
    let before = out.len();
    let result = (|| {
        allocation::reserve_vec_exact(a, out, hay.len()).map_err(|_| ApplyError::Storage)?;
        let mut pos = 0usize;
        let mut count: u64 = 0;
        let mut changed = false;
        let mut last_end: Option<usize> = None;
        loop {
            // A SUBSTITUTION is confined to one segment under `M` with a
            // non-newline separator; an address is not. See `search_subst`.
            //
            // And an ADDRESS regex reused by `s//…/` is one GNU RECOMPILES
            // before this call, so it reads the delimiter as the RUN has it.
            let found = match re.no_sub {
                true => re.search_subst_recompiled(hay, pos),
                false => re.search_subst(hay, pos),
            };
            let caps = match found {
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(e) => {
                    return Err(ApplyError::Regex(e));
                }
            };
            let (s, e) = (caps.start(), caps.end());
            // An empty match abutting the previous one is not a new occurrence:
            // `s/a*/X/g` on `baac` gives `XbXcX`, and `s/a*/x/3` on `bac` counts
            // the empty match at end-of-line as the third — which is why this
            // must not depend on whether the previous match was REPLACED.
            if e == s && last_end == Some(s) {
                allocation::extend_from_slice_in(a, out, hay.get(pos..s).unwrap_or_default())
                    .map_err(|_| ApplyError::Storage)?;
                if let Some(b) = hay.get(s) {
                    allocation::push_in(a, out, *b).map_err(|_| ApplyError::Storage)?;
                }
                pos = s + 1;
                if pos > hay.len() {
                    break;
                }
                continue;
            }
            count += 1;
            let replace_this = count >= occurrence && (global || count == occurrence);
            allocation::extend_from_slice_in(a, out, hay.get(pos..s).unwrap_or_default())
                .map_err(|_| ApplyError::Storage)?;
            if replace_this {
                expand(a, repl, hay, |n| caps.group(n), out).map_err(|_| ApplyError::Storage)?;
                changed = true;
            } else {
                allocation::extend_from_slice_in(a, out, hay.get(s..e).unwrap_or_default())
                    .map_err(|_| ApplyError::Storage)?;
            }
            last_end = Some(e);
            if e == s {
                if let Some(b) = hay.get(e) {
                    allocation::push_in(a, out, *b).map_err(|_| ApplyError::Storage)?;
                }
                pos = e + 1;
            } else {
                pos = e;
            }
            if pos > hay.len() {
                break;
            }
            if !global && count >= occurrence {
                break;
            }
        }
        allocation::extend_from_slice_in(a, out, hay.get(pos.min(hay.len())..).unwrap_or_default())
            .map_err(|_| ApplyError::Storage)?;
        Ok(changed)
    })();
    if result.is_err() {
        out.truncate(before);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocation::Alloc;
    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn substitutions_count_empty_matches_and_rollback_late_refusals() {
        let re = crate::regex::Regex::compile(b"a*", Default::default()).unwrap();
        let repl = [Repl::Literal(b"replace".to_vec())];
        let mut passed = false;
        for attempts in 0..32 {
            let mut out = vec![b'!'];
            match substitute(
                &allocation::Alloc::new(attempts),
                &re,
                &repl,
                b"abb",
                true,
                2,
                &mut out,
            ) {
                Err(ApplyError::Storage) => assert_eq!(out, b"!"),
                Ok(true) => {
                    assert!(attempts > 1);
                    assert_eq!(out, b"!abreplacebreplace");
                    passed = true;
                    break;
                }
                _ => panic!("unexpected substitution result"),
            }
        }
        assert!(passed);
        let admission = Alloc::UNLIMITED;
        let mut out = vec![b'!'];
        assert!(substitute(&admission, &re, &repl, b"abb", true, 2, &mut out).unwrap());
        assert_eq!(out, b"!abreplacebreplace");
    }
    #[test]
    fn refusal_after_a_partial_expansion_restores_the_prefix() {
        let mut out = Vec::with_capacity(3);
        out.resize(out.capacity() - 2, b'!');
        let before = out.clone();
        let repl = [Repl::Literal(b"ab".to_vec()), Repl::Group(0)];
        assert_eq!(
            expand(&Alloc::new(0), &repl, b"c", |_| Some((0, 1)), &mut out),
            Err(allocation::Error)
        );
        assert_eq!(out, before);
    }
    #[test]
    fn compilation_and_expansion_roll_back_every_refusal() {
        let mut succeeded = false;
        for n in 0..64 {
            let a = Alloc::new(n);
            let mut repl = vec![Repl::Group(9)];
            let compiled = compile_replacement(&a, br"ab\u\1cd\L&", false, &mut repl);
            match compiled {
                Err(CompileError::Memory) => assert!(matches!(repl.as_slice(), [Repl::Group(9)])),
                Ok(()) => {
                    let mut out = vec![b'!'];
                    match expand(&a, &repl, b"ZX", |n| (n == 0).then_some((0, 2)), &mut out) {
                        Err(_) => assert_eq!(out, b"!"),
                        Ok(()) => {
                            assert_eq!(out, b"!abCdzx");
                            succeeded = true;
                            break;
                        }
                    }
                }
                Err(CompileError::Syntax(_)) => break,
            }
        }
        assert!(succeeded);
    }
    #[test]
    fn translation_retries_from_the_delimiter_and_reuses_the_map() {
        let run = |a: &Alloc| {
            let src = br"y/aa\xff/xy\x00/;";
            let mut pos = 1;
            match Translation::parse(a, src, &mut pos) {
                Err(CompileError::Memory) => {
                    assert_eq!(pos, 1);
                    false
                }
                Err(e) => panic!("{e:?}"),
                Ok(t) => {
                    assert_eq!(pos, src.len() - 1);
                    for _ in 0..2 {
                        let mut data = *b"a\xffb\0";
                        t.apply(&mut data);
                        assert_eq!(&data, b"y\0b\0");
                    }
                    true
                }
            }
        };
        assert!(matches!(
            (0..24).position(|n| run(&Alloc::new(n))),
            Some(1..)
        ));
        let a = Alloc::UNLIMITED;
        assert!(run(&a));
        let mut pos = 0;
        assert!(matches!(
            Translation::parse(&a, b"/a/xy/", &mut pos),
            Err(CompileError::Syntax(_))
        ));
        assert_eq!(pos, 6);
    }

    #[test]
    fn bracket_subexpressions_escapes_and_refusals_share_a_cursor() {
        for (half, src, delim, want) in [
            (
                Half::Pattern,
                &b"[^]/[:digit:]]\\/a/"[..],
                b'/',
                &b"[^]/[:digit:]]/a"[..],
            ),
            (Half::Replacement, b"\\&\\\n[&", b'&', b"\\&\n["),
        ] {
            let run = |a: &Alloc| {
                let mut buf = vec![0];
                let mut pos = 0;
                match scan_half(a, src, &mut pos, delim, half, "end", &mut buf) {
                    Err(CompileError::Memory) => {
                        assert_eq!(buf, [0]);
                        assert_eq!(pos, 0);
                        false
                    }
                    Ok(()) => {
                        assert_eq!(pos, src.len());
                        assert_eq!(&buf[1..], want);
                        true
                    }
                    _ => panic!("unexpected syntax error"),
                }
            };
            assert!(matches!(
                (0..32).position(|n| run(&Alloc::new(n))),
                Some(1..)
            ));
            let a = Alloc::UNLIMITED;
            assert!(run(&a));
        }
    }
    #[test]
    fn a_part_boundary_and_a_bare_newline_keep_the_diagnostic_position() {
        let a = Alloc::UNLIMITED;
        for src in [&b"abc\\"[..], b"abc[\n]/"] {
            let mut pos = 0;
            let mut out = vec![1];
            assert_eq!(
                scan_half(&a, src, &mut pos, b'/', Half::Pattern, "missing", &mut out),
                Err(CompileError::Syntax("missing"))
            );
            assert_eq!(pos, 4);
            assert_eq!(out, [1]);
        }
    }
}
