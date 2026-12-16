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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocation::Alloc;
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
}
