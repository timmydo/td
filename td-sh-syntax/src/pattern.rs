//! POSIX shell pattern matching (`*`, `?`, `[...]`), shared by `case`, the
//! `${x#pat}` / `${x%pat}` trims and pathname expansion.
//!
//! Patterns arrive as expanded characters, not text, so a quoted `*` stays a
//! literal asterisk: quoting is the one thing a flattened string cannot carry.

use crate::allocation::{self, Error, Reservations};
use td_std::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QChar {
    pub c: char,
    pub quoted: bool,
    pub expanded: bool,
}

impl QChar {
    /// Unquoted source characters — what a pattern written literally in the
    /// program text looks like after expansion. A test-only convenience for the
    /// pattern matcher; real patterns arrive already expanded.
    #[cfg(test)]
    pub fn literal_str(s: &str) -> Vec<QChar> {
        s.chars()
            .map(|c| QChar {
                c,
                quoted: false,
                expanded: false,
            })
            .collect()
    }

    pub fn text(a: &impl Reservations, chars: &[QChar]) -> Result<String, Error> {
        let mut out = String::new();
        allocation::reserve_string_in(a, &mut out, chars.len())?;
        for q in chars {
            allocation::push_str_in(a, &mut out, q.c.encode_utf8(&mut [0; 4]))?;
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unit {
    Lit(char),
    /// `?`
    Any,
    /// `*`
    Star,
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
    /// A trailing unquoted `\`, which has nothing to escape. glibc's `fnmatch`
    /// refuses such a pattern outright, so this matches no character and, by
    /// never being consumed, leaves the whole pattern unmatchable.
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClassItem {
    Ch(char),
    Range(char, char),
    /// `[:alpha:]` and friends.
    Named(&'static str),
    Unknown,
}

/// ash hands `fnmatch` a pattern in which QUOTING IS ITSELF a backslash escape
/// (its `preglob`), then lets `fnmatch` read every backslash the same way. So a
/// quoted `*` arrives as `\*` and an unquoted backslash before it escapes THAT
/// backslash, leaving the `*` a wildcard. Flattening the same way is the only
/// shape that gets this right: looking at one `QChar` at a time cannot tell
/// `\` + quoted `*` (literal backslash, then wildcard) from an unquoted `\*`
/// (literal asterisk), and ash distinguishes them.
pub fn preglob(a: &impl Reservations, pat: &[QChar]) -> Result<Vec<char>, Error> {
    let mut out = Vec::new();
    allocation::reserve_vec(a, &mut out, pat.len())?;
    for q in pat {
        if q.quoted {
            allocation::push_in(a, &mut out, '\\')?;
        }
        allocation::push_in(a, &mut out, q.c)?;
    }
    Ok(out)
}

/// Split a flattened pattern into path components. A `/` separates whether or
/// not a backslash precedes it -- ash's `expmeta` scan reaches the slash through
/// the escape and still treats it as the component boundary -- and that
/// backslash is dropped, so `dir\/*` walks `dir/` rather than looking for a
/// directory whose name ends in a backslash.
pub fn path_components(chars: &[char]) -> impl Iterator<Item = &[char]> {
    let mut parts = chars.split(|c| *c == '/').peekable();
    core::iter::from_fn(move || {
        let part = parts.next()?;
        // Only an odd run has an unpaired escape before this slash.
        let escapes = part.iter().rev().take_while(|c| **c == '\\').count();
        if parts.peek().is_some() && escapes % 2 == 1 {
            return part.strip_suffix(&['\\']);
        }
        Some(part)
    })
}

/// True when the pattern can match something other than itself — the cheap test
/// that decides whether a field needs pathname expansion at all. A backslash
/// escapes what follows, so `a\*b` has NO metacharacter and is left alone rather
/// than globbed; ash reaches the same answer the same way.
pub fn has_meta_chars(chars: &[char]) -> bool {
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        if c == '\\' {
            i += 2;
            continue;
        }
        if matches!(c, '*' | '?') {
            return true;
        }
        // An UNCLOSED `[` is not a metacharacter -- ash's `hasmeta` asks
        // `strchr(p + 1, ']')` and keeps scanning when there is none
        // (ash.c:7760), so `my[file*` globs on the `*` alone and `[\/` is not a
        // pattern at all. Answering yes here would glob a word ash leaves whole,
        // which is only visible once globbing also spends the escapes.
        if c == '[' && chars.get(i + 1..).is_some_and(|r| r.contains(&']')) {
            return true;
        }
        i += 1;
    }
    false
}

pub fn compile(a: &impl Reservations, pat: &[QChar]) -> Result<Vec<Unit>, Error> {
    compile_chars(a, &preglob(a, pat)?)
}

/// `compile` on an already-flattened pattern. See `has_meta_chars`.
pub fn compile_chars(a: &impl Reservations, chars: &[char]) -> Result<Vec<Unit>, Error> {
    let mut units = Vec::new();
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        match c {
            // ash's matcher is `fnmatch(pattern, string, 0)`, so a backslash
            // escapes the next character: `\f` is the letter f, `\*` a literal
            // asterisk. Quoted characters carry their own backslash from
            // `preglob`, which is what keeps them literal here.
            '\\' => match chars.get(i + 1) {
                Some(&n) => {
                    allocation::push_in(a, &mut units, Unit::Lit(n))?;
                    i += 2;
                }
                None => {
                    allocation::push_in(a, &mut units, Unit::Never)?;
                    i += 1;
                }
            },
            '*' => {
                // Collapse `**` so backtracking stays linear in the pattern.
                if !matches!(units.last(), Some(Unit::Star)) {
                    allocation::push_in(a, &mut units, Unit::Star)?;
                }
                i += 1;
            }
            '?' => {
                allocation::push_in(a, &mut units, Unit::Any)?;
                i += 1;
            }
            '[' => match compile_class(a, chars, i)? {
                Some((unit, next)) => {
                    allocation::push_in(a, &mut units, unit)?;
                    i = next;
                }
                // An unterminated `[` is a literal `[` (POSIX).
                None => {
                    allocation::push_in(a, &mut units, Unit::Lit('['))?;
                    i += 1;
                }
            },
            _ => {
                allocation::push_in(a, &mut units, Unit::Lit(c))?;
                i += 1;
            }
        }
    }
    Ok(units)
}

/// A flattened pattern read as plain TEXT: every backslash escapes the next
/// character and is dropped. ash's `expmeta` does this to the literal path
/// components around the wildcard before `opendir`ing them (ash.c:7873), which
/// is why `d\ir/*` lists `dir/`. A TRAILING backslash has nothing to escape and
/// stays, as ash's `*p == '\\' && p[1]` guard leaves it.
pub fn unescape(a: &impl Reservations, chars: &[char]) -> Result<String, Error> {
    let mut out = String::new();
    allocation::reserve_string_in(a, &mut out, chars.len())?;
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        match (c, chars.get(i + 1)) {
            ('\\', Some(&n)) => {
                allocation::push_str_in(a, &mut out, n.encode_utf8(&mut [0; 4]))?;
                i += 2;
            }
            _ => {
                allocation::push_str_in(a, &mut out, c.encode_utf8(&mut [0; 4]))?;
                i += 1;
            }
        }
    }
    Ok(out)
}

/// Parse a bracket expression starting at `start` (which holds `[`). Returns the
/// unit and the index just past the closing `]`.
fn compile_class(
    a: &impl Reservations,
    chars: &[char],
    start: usize,
) -> Result<Option<(Unit, usize)>, Error> {
    let mut i = start + 1;
    let mut negated = false;
    if matches!(chars.get(i), Some('!') | Some('^')) {
        negated = true;
        i += 1;
    }
    let mut items: Vec<ClassItem> = Vec::new();
    // A `]` in the first position is a literal member, not the terminator.
    if matches!(chars.get(i), Some(']')) {
        allocation::push_in(a, &mut items, ClassItem::Ch(']'))?;
        i += 1;
    }
    loop {
        let Some(&c) = chars.get(i) else {
            return Ok(None);
        };
        if c == ']' {
            if items.is_empty() {
                return Ok(None);
            }
            return Ok(Some((Unit::Class { negated, items }, i + 1)));
        }
        // `[:alpha:]`
        if c == '[' && matches!(chars.get(i + 1), Some(':')) {
            let start = i + 2;
            let mut j = i + 2;
            loop {
                let Some(&n) = chars.get(j) else {
                    return Ok(None);
                };
                if n == ':' && matches!(chars.get(j + 1), Some(']')) {
                    break;
                }
                j += 1;
            }
            let name = class_name(chars.get(start..j).unwrap_or_default(), |c| *c);
            allocation::push_in(
                a,
                &mut items,
                name.map_or(ClassItem::Unknown, ClassItem::Named),
            )?;
            i = j + 2;
            continue;
        }
        // A member may be escaped, and so may a range's endpoints -- BOTH of
        // them: `[a-\z]` is the range a..z, not `a..\` with a stray `z` beside
        // it. The high endpoint is the one that is easy to miss, because the
        // low one goes through this same step.
        let Some((lo, j)) = escaped_at(chars, i) else {
            return Ok(None);
        };
        if matches!(chars.get(j), Some('-')) && !matches!(chars.get(j + 1), Some(']') | None) {
            let Some((hi, k)) = escaped_at(chars, j + 1) else {
                return Ok(None);
            };
            allocation::push_in(a, &mut items, ClassItem::Range(lo, hi))?;
            i = k;
            continue;
        }
        allocation::push_in(a, &mut items, ClassItem::Ch(lo))?;
        i = j;
    }
}

/// The character at `i`, honouring a backslash escape, and the index just past
/// what it consumed. `None` when a trailing backslash leaves nothing to escape.
fn escaped_at(chars: &[char], i: usize) -> Option<(char, usize)> {
    match chars.get(i)? {
        '\\' => Some((*chars.get(i + 1)?, i + 2)),
        &c => Some((c, i + 1)),
    }
}

/// The POSIX character-class names `named_matches` serves. Exposed because the
/// regex engine must REFUSE an unknown one at compile time where a glob merely
/// never matches it: glibc reports `[[:bogus:]]` as a bad pattern, and a
/// silently-empty class is worse than a diagnostic in the NEGATED case, where
/// it matches everything instead of nothing.
pub fn class_name<T>(input: &[T], value: fn(&T) -> char) -> Option<&'static str> {
    const NAMES: &[&str] = &[
        "alpha", "digit", "alnum", "upper", "lower", "space", "blank", "punct", "print", "graph",
        "cntrl", "xdigit",
    ];
    NAMES
        .iter()
        .copied()
        .find(|name| name.len() == input.len() && input.iter().map(value).eq(name.chars()))
}

fn named_matches(name: &str, c: char) -> bool {
    match name {
        "alpha" => c.is_alphabetic(),
        "digit" => c.is_ascii_digit(),
        "alnum" => c.is_alphanumeric(),
        "upper" => c.is_uppercase(),
        "lower" => c.is_lowercase(),
        "space" => c.is_whitespace(),
        "blank" => c == ' ' || c == '\t',
        "punct" => c.is_ascii_punctuation(),
        "print" => !c.is_control(),
        "graph" => !c.is_control() && !c.is_whitespace(),
        "cntrl" => c.is_control(),
        "xdigit" => c.is_ascii_hexdigit(),
        _ => false,
    }
}

/// Membership in a bracket expression. Shared with the regex engine so
/// `[[:alpha:]]`, ranges and negation mean ONE thing across the shell rather
/// than two implementations that drift.
pub fn class_matches(negated: bool, items: &[ClassItem], c: char) -> bool {
    let hit = items.iter().any(|item| match item {
        ClassItem::Ch(x) => *x == c,
        ClassItem::Range(lo, hi) => *lo <= c && c <= *hi,
        ClassItem::Named(n) => named_matches(n, c),
        ClassItem::Unknown => false,
    });
    hit != negated
}

fn unit_matches(unit: &Unit, c: char) -> bool {
    match unit {
        Unit::Lit(l) => *l == c,
        Unit::Any => true,
        // Handled by the caller; a `*` never consumes exactly one character.
        Unit::Star => false,
        Unit::Never => false,
        Unit::Class { negated, items } => class_matches(*negated, items, c),
    }
}

/// Match `units` against the whole of `text`.
///
/// Iterative with a single backtrack point per `*`, so a pattern like `a*b*c`
/// cannot blow the stack the way naive recursion does on a long subject.
pub fn matches(units: &[Unit], text: &str) -> bool {
    let mut ui = 0;
    let mut chars = text.chars();
    let mut retry = None;
    while let Some(c) = chars.next() {
        while matches!(units.get(ui), Some(Unit::Star)) {
            // First try zero characters. On failure revisit this star
            // with the subject advanced by one whole scalar.
            retry = Some((ui, chars.as_str()));
            ui += 1;
        }
        if units.get(ui).is_some_and(|unit| unit_matches(unit, c)) {
            ui += 1;
        } else if let Some((star, rest)) = retry {
            ui = star;
            chars = rest.chars();
        } else {
            return false;
        }
    }
    while matches!(units.get(ui), Some(Unit::Star)) {
        ui += 1;
    }
    ui == units.len()
}

fn cuts(text: &str) -> impl DoubleEndedIterator<Item = usize> + '_ {
    text.char_indices()
        .map(|(at, _)| at)
        .chain(core::iter::once(text.len()))
}

fn prefix_end(units: &[Unit], text: &str, longest: bool) -> Option<usize> {
    let hit = |&end: &usize| text.get(..end).is_some_and(|head| matches(units, head));
    if longest {
        cuts(text).rfind(hit)
    } else {
        cuts(text).find(hit)
    }
}

/// `${x/pat/repl}` (`all` false) and `${x//pat/repl}`: scan left to right,
/// replacing the longest match at each position. The single form copies the
/// rest of the subject verbatim after the one replacement.
///
/// Only a match that CONSUMED something advances the scan, and only positions
/// that still have a character are tried. ash instead retries the empty match
/// at the end of the subject forever, which is why `${v//*/X}` hangs it.
pub fn replace(
    a: &impl Reservations,
    units: &[Unit],
    text: &str,
    repl: &str,
    all: bool,
) -> Result<String, Error> {
    let mut out = String::new();
    // An empty subject still gets one attempt, since `*` matches it: bash gives
    // `X` for `${v//*/X}` with `v` empty, and so does ash for the single form.
    if text.is_empty() {
        if matches(units, text) {
            allocation::push_str_in(a, &mut out, repl)?;
        }
        return Ok(out);
    }
    // A pattern that opens with `*` can be abandoned the moment it fails: any
    // prefix of the remainder that would match from i+1 is also a prefix of the
    // remainder at i, so failing here means failing everywhere after. ash relies
    // on this (`if (str[0] == '*') goto skip_matching`) and it is not merely a
    // saving -- without it `${x//*z/Q}` is cubic in the value's length.
    let leading_star = matches!(units.first(), Some(Unit::Star));
    let mut rest = text;
    while !rest.is_empty() {
        match prefix_end(units, rest, true) {
            Some(end) if end > 0 => {
                allocation::push_str_in(a, &mut out, repl)?;
                rest = rest.get(end..).ok_or(Error)?;
                if !all {
                    break;
                }
            }
            _ => {
                if leading_star {
                    break;
                }
                // An empty match still consumes one input character.
                let mut chars = rest.chars();
                let c = chars.next().ok_or(Error)?;
                allocation::push_str_in(a, &mut out, c.encode_utf8(&mut [0; 4]))?;
                rest = chars.as_str();
            }
        }
    }
    allocation::push_str_in(a, &mut out, rest)?;
    Ok(out)
}

/// Remove the shortest or longest matching prefix in place.
pub fn trim_prefix(units: &[Unit], text: &mut String, longest: bool) {
    if let Some(end) = prefix_end(units, text, longest) {
        text.drain(..end);
    }
}

/// Remove the shortest or longest matching suffix in place.
pub fn trim_suffix(units: &[Unit], text: &mut String, longest: bool) {
    let hit = |&at: &usize| text.get(at..).is_some_and(|tail| matches(units, tail));
    let start = if longest {
        cuts(text).find(hit)
    } else {
        cuts(text).rfind(hit)
    };
    if let Some(start) = start {
        text.truncate(start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(q: &[QChar]) -> Vec<Unit> {
        let unlimited = allocation::Alloc::UNLIMITED;
        super::compile(&unlimited, q).unwrap()
    }

    #[test]
    fn allocation_failure_cannot_turn_a_class_into_a_literal() {
        assert!(compile_class(&allocation::Alloc::new(0), &['[', 'x', ']'], 0).is_err());
        let input = QChar::literal_str("[a-c[:digit:]xy]?");
        assert!(QChar::text(&allocation::Alloc::new(0), &input).is_err());
        for limit in 0..64 {
            if let Ok(units) = super::compile(&allocation::Alloc::new(limit), &input) {
                assert!(limit > 0);
                assert!(matches(&units, "5日"));
                assert!(matches(&units, "bé"));
                assert!(!matches(&units, "Dé"));
                return;
            }
        }
        panic!("no successful compilation");
    }

    fn replace(units: &[Unit], text: &str, repl: &str, all: bool) -> String {
        let unlimited = allocation::Alloc::UNLIMITED;
        super::replace(&unlimited, units, text, repl, all).unwrap()
    }

    #[test]
    fn matching_and_replacement_use_whole_scalars_and_refuse_partial_output() {
        let wild = pat("*日?é");
        assert!(matches(&wild, "é日水日☀é"));
        assert!(!matches(&wild, "é日水日☀x"));
        assert_eq!(replace(&pat("日?"), "é日水日☀é", "x", true), "éxxé");
        let units = pat("日");
        let replacement = "a".repeat(30);
        for attempts in 0..64 {
            if let Ok(value) = super::replace(
                &allocation::Alloc::new(attempts),
                &units,
                "é日é日",
                &replacement,
                true,
            ) {
                assert_eq!(value, format!("é{replacement}é{replacement}"));
                assert!(attempts > 1);
                return;
            }
        }
        panic!("replacement never succeeded")
    }

    #[test]
    fn stars_and_questions_agree_with_exhaustive_short_matches() {
        fn strings(alphabet: &[char]) -> Vec<String> {
            let mut out = vec![String::new()];
            for _ in 0..4 {
                out = out
                    .iter()
                    .flat_map(|s| alphabet.iter().map(move |c| format!("{s}{c}")))
                    .collect();
            }
            out
        }
        fn reference(units: &[Unit], text: &str) -> bool {
            let Some((unit, tail)) = units.split_first() else {
                return text.is_empty();
            };
            if matches!(unit, Unit::Star) {
                return cuts(text).any(|at| reference(tail, text.get(at..).unwrap()));
            }
            let mut chars = text.chars();
            chars.next().is_some_and(|c| unit_matches(unit, c)) && reference(tail, chars.as_str())
        }
        let examples = strings(&['a', '日']);
        for p in strings(&['a', '日', '?', '*']) {
            let units = pat(&p);
            for subject in &examples {
                for text in subject
                    .char_indices()
                    .map(|(i, _)| subject.get(i..).unwrap())
                    .chain([""])
                {
                    assert_eq!(
                        matches(&units, text),
                        reference(&units, text),
                        "{p:?} {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn unknown_glob_classes_keep_their_place_in_the_bracket() {
        assert!(!matches(&pat("[[:bogus:]]"), "a"));
        assert!(matches(&pat("[![:bogus:]]"), "a"));
        assert!(matches(&pat("[[:bogus:]a]"), "a"));
        assert!(matches(&pat("[[:xdigit:]]"), "F"));
        assert!(!matches(&pat("[[:αlpha:]]"), "a"));
    }

    fn pat(s: &str) -> Vec<Unit> {
        compile(&QChar::literal_str(s))
    }

    /// An UNCLOSED `[` is not a metacharacter. ash keeps scanning past it for a
    /// real one, so `my[file*` globs on the `*` while `[\` is not a pattern at
    /// all -- and a word that is not a pattern keeps its backslashes, which is
    /// what makes the difference observable.
    #[test]
    fn an_unclosed_bracket_is_not_a_metacharacter() {
        let m = |s: &str| has_meta_chars(&s.chars().collect::<Vec<_>>());
        assert!(!m("[abc"));
        assert!(!m("["));
        assert!(!m("a[b"));
        assert!(!m("[\\"));
        // A `]` later in the SAME slice closes it, wherever it sits.
        assert!(m("[abc]"));
        assert!(m("a[b]c"));
        assert!(m("[]"));
        // ...and another metacharacter still counts even when the bracket does
        // not, which is the half a plain "no `]`, no glob" rule gets wrong.
        assert!(m("my[file*"));
        assert!(m("[abc?"));
        // An escaped `]` does not close it for this test -- ash asks a plain
        // `strchr`, which cannot see the escape.
        assert!(m("[a\\]"));
    }

    /// The literal path components around a wildcard are spent as TEXT, not
    /// matched, so their escapes come off here.
    #[test]
    fn unescape_spends_the_escape_and_keeps_a_trailing_backslash() {
        let unlimited = allocation::Alloc::UNLIMITED;
        let u = |s: &str| unescape(&unlimited, &s.chars().collect::<Vec<_>>()).unwrap();
        assert_eq!(u("d\\ir"), "dir");
        assert_eq!(u("\\dir"), "dir");
        // A doubled backslash is one literal backslash, which is how a directory
        // actually NAMED `od\dd` is reached.
        assert_eq!(u("od\\\\dd"), "od\\dd");
        // Nothing to escape, so ash's `p[1]` guard leaves it in place.
        assert_eq!(u("dir\\"), "dir\\");
        assert_eq!(u("\\"), "\\");
        assert_eq!(u(""), "");
        // A metacharacter that reached here was escaped, so it is just text.
        assert_eq!(u("f\\*"), "f*");
    }

    #[test]
    fn an_unquoted_backslash_is_the_fnmatch_escape() {
        // ash matches with `fnmatch(p, s, 0)`, so `\f` is the letter f -- it does
        // NOT match a literal backslash-f, which is the whole point.
        assert!(matches(&pat("\\f"), "f"));
        assert!(!matches(&pat("\\f"), "\\f"));
        assert!(matches(&pat("\\*"), "*"));
        assert!(!matches(&pat("\\*"), "a"));
        assert!(matches(&pat("a\\b"), "ab"));
        // A TRAILING escape has nothing to escape, and glibc refuses the pattern
        // rather than matching a backslash: neither `a\` nor `a` matches `a\`.
        assert!(!matches(&pat("a\\"), "a\\"));
        assert!(!matches(&pat("a\\"), "a"));
        assert!(!matches(&pat("\\"), "\\"));
        // The escape reaches inside a bracket, so the class holds the asterisk
        // alone -- the backslash beside it is not a member.
        assert!(matches(&pat("[\\*]"), "*"));
        assert!(!matches(&pat("[\\*]"), "\\"));
        // Quoting suppresses it: a quoted backslash is data, which is why the
        // quoted forms of all of the above already agreed with ash.
        let quoted: Vec<QChar> = "\\f"
            .chars()
            .map(|c| QChar {
                c,
                quoted: true,
                expanded: true,
            })
            .collect();
        assert!(matches(&compile(&quoted), "\\f"));
        assert!(!matches(&compile(&quoted), "f"));
    }

    /// Build a pattern from `(char, quoted)` pairs, which is the only way to
    /// reach the mixed-quoting boundary below.
    fn mixed(spec: &[(char, bool)]) -> Vec<Unit> {
        let qs: Vec<QChar> = spec
            .iter()
            .map(|&(c, quoted)| QChar {
                c,
                quoted,
                expanded: true,
            })
            .collect();
        compile(&qs)
    }

    #[test]
    fn an_unquoted_backslash_escapes_the_quoting_of_the_next_character() {
        // Quoting is ITSELF a backslash in the pattern ash builds, so an
        // unquoted `\` before a QUOTED `*` escapes that backslash and leaves the
        // asterisk a WILDCARD -- literal backslash, then match anything.
        let p = mixed(&[('\\', false), ('*', true)]);
        assert!(matches(&p, "\\ab"));
        assert!(matches(&p, "\\*"));
        assert!(!matches(&p, "*"));
        // Both unquoted is the other reading of the same two characters, and it
        // means the opposite: a literal asterisk and nothing else.
        assert!(!matches(&pat("\\*"), "\\ab"));
        assert!(matches(&pat("\\*"), "*"));
        // A quoted backslash inside a class is a member, not an escape.
        let cls = mixed(&[('[', false), ('\\', true), (']', false)]);
        assert!(matches(&cls, "\\"));
    }

    #[test]
    fn a_bracket_range_escapes_both_of_its_endpoints() {
        // The HIGH endpoint is the one easily missed: read raw, `[a-\z]` becomes
        // the empty range a..\ plus a stray `z`, so `m` stops matching and -- the
        // sharper failure -- `[!a-\z]` starts matching it.
        assert!(matches(&pat("[a-\\z]"), "m"));
        assert!(!matches(&pat("[!a-\\z]"), "m"));
        assert!(matches(&pat("[\\a-\\c]"), "b"));
        // `-` before the closing bracket is a member, not a range.
        assert!(matches(&pat("[a\\-z]"), "-"));
        assert!(!matches(&pat("[a\\-z]"), "b"));
    }

    /// An escaped slash still SEPARATES -- ash's `expmeta` scan reaches it
    /// through the escape -- and the backslash it carried is dropped.
    #[test]
    fn an_escaped_slash_is_still_a_component_separator() {
        let split = |s: &str| {
            super::path_components(&s.chars().collect::<Vec<_>>())
                .map(|c| c.iter().collect::<String>())
                .collect::<Vec<_>>()
        };
        assert_eq!(split("dir/*"), vec!["dir", "*"]);
        assert_eq!(split("dir\\/*"), vec!["dir", "*"]);
        // The escape is kept on anything that is NOT a slash, because the
        // matcher still has to read it as an escape.
        assert_eq!(split("d\\ir/*"), vec!["d\\ir", "*"]);
        // A doubled backslash is a literal backslash, so the slash after it is
        // an ordinary separator and the pair survives into the component.
        assert_eq!(split("dir\\\\/*"), vec!["dir\\\\", "*"]);
        assert_eq!(split("/a/b"), vec!["", "a", "b"]);
        assert_eq!(split("a/"), vec!["a", ""]);
        assert_eq!(split("//a///"), vec!["", "", "a", "", "", ""]);
        assert_eq!(split(r"日\\\//x"), vec![r"日\\", "", "x"]);
        assert_eq!(split(""), vec![""]);
        // A trailing backslash has nothing to pair with and is kept whole.
        assert_eq!(split("a\\"), vec!["a\\"]);
    }

    #[test]
    fn has_meta_honours_the_escape() {
        let unlimited = allocation::Alloc::UNLIMITED;
        let has_meta = |q: &[QChar]| has_meta_chars(&preglob(&unlimited, q).unwrap());
        // `a\*b` has no metacharacter, so the field is left alone instead of
        // being globbed -- without this the pattern would match a file named
        // `a*b` and the word would change under pathname expansion.
        assert!(!has_meta(&QChar::literal_str("a\\*b")));
        assert!(!has_meta(&QChar::literal_str("\\?")));
        assert!(has_meta(&QChar::literal_str("a*b")));
        assert!(has_meta(&QChar::literal_str("\\[a]*")));
        assert!(!has_meta(&QChar::literal_str("plain")));
    }

    #[test]
    fn replace_takes_the_longest_match_at_each_position() {
        // Longest, not first: a shortest match would stop at the opening tag.
        assert_eq!(
            replace(&pat("<*>"), "begin <html></html> end", "[]", false),
            "begin [] end"
        );
        // `*b` at position 0 reaches the LAST b, so one replacement eats `abcab`.
        assert_eq!(replace(&pat("*b"), "abcabc", "X", true), "Xc");
        assert_eq!(replace(&pat("*b"), "abcabc", "X", false), "Xc");
        // The single form copies the tail verbatim; the global form keeps scanning.
        assert_eq!(replace(&pat("b"), "abcabc", "X", false), "aXcabc");
        assert_eq!(replace(&pat("b"), "abcabc", "X", true), "aXcaXc");
        // Scanning resumes AFTER the match, so `xx?` cannot re-consume its own `_`.
        assert_eq!(replace(&pat("xx?"), "xx_xx_xx", "yy_", true), "yy_yy_xx");
        assert_eq!(replace(&pat("a"), "aaa", "X", true), "XXX");
        assert_eq!(replace(&pat("z"), "abc", "X", true), "abc");
    }

    #[test]
    fn replace_terminates_where_ash_spins_on_an_empty_match() {
        // `*` matches the empty string at the end of the subject, and ash retries
        // it there forever. Trying only positions that still have a character
        // terminates AND gives bash's answer. Without that these three hang.
        assert_eq!(replace(&pat("*"), "abc", "X", true), "X");
        assert_eq!(replace(&pat("b*"), "abc", "X", true), "aX");
        assert_eq!(replace(&pat("*b"), "abcabc", "X", true), "Xc");
        // The empty subject is the one place an empty match must still replace:
        // skipping it outright would print nothing where both shells print X.
        assert_eq!(replace(&pat("*"), "", "X", true), "X");
        assert_eq!(replace(&pat("*"), "", "X", false), "X");
        assert_eq!(replace(&pat("a"), "", "X", true), "");
    }

    #[test]
    fn literals_and_wildcards() {
        assert!(matches(&pat("abc"), "abc"));
        assert!(!matches(&pat("abc"), "abcd"));
        assert!(matches(&pat("a*c"), "abbbc"));
        assert!(matches(&pat("a*c"), "ac"));
        assert!(!matches(&pat("a*c"), "ab"));
        assert!(matches(&pat("*"), ""));
        assert!(matches(&pat("a?c"), "abc"));
        assert!(!matches(&pat("a?c"), "ac"));
    }

    #[test]
    fn backtracking_over_several_stars() {
        assert!(matches(&pat("*a*b*c*"), "xxaxxbxxcxx"));
        assert!(!matches(&pat("*a*b*c*"), "xxaxxcxxbxx"));
        // A long subject that never matches must still terminate.
        let subject = "a".repeat(200);
        assert!(!matches(&pat("*a*b"), &subject));
    }

    #[test]
    fn bracket_expressions() {
        assert!(matches(&pat("[abc]"), "b"));
        assert!(!matches(&pat("[abc]"), "d"));
        assert!(matches(&pat("[a-z]*"), "hello"));
        assert!(matches(&pat("[!a-z]"), "A"));
        assert!(!matches(&pat("[!a-z]"), "a"));
        assert!(matches(&pat("[[:digit:]]"), "7"));
        assert!(!matches(&pat("[[:digit:]]"), "x"));
        // An unterminated bracket is a literal `[`.
        assert!(matches(&pat("[abc"), "[abc"));
    }

    #[test]
    fn quoted_metacharacters_are_literal() {
        let mut p = QChar::literal_str("a");
        p.push(QChar {
            c: '*',
            quoted: true,
            expanded: false,
        });
        let units = compile(&p);
        assert!(matches(&units, "a*"));
        assert!(!matches(&units, "abc"));
    }

    #[test]
    fn trims_pick_shortest_or_longest() {
        for (spec, subject, longest, expected) in [
            ("/usr/", "/usr/local/bin", false, "local/bin"),
            ("*/", "/usr/local/bin", true, "bin"),
            ("zz", "abc", false, "abc"),
            ("*日", "水日☀日月", false, "☀日月"),
            ("*日", "水日☀日月", true, "月"),
            ("*", "abc", false, "abc"),
            ("*", "abc", true, ""),
        ] {
            let mut value = subject.to_string();
            trim_prefix(&pat(spec), &mut value, longest);
            assert_eq!(value, expected);
        }
        for (spec, subject, longest, expected) in [
            (".*", "archive.tar.gz", false, "archive.tar"),
            (".*", "archive.tar.gz", true, "archive"),
            ("日*", "水日☀日月", false, "水日☀"),
            ("日*", "水日☀日月", true, "水"),
            ("zz", "abc", true, "abc"),
        ] {
            let mut value = subject.to_string();
            trim_suffix(&pat(spec), &mut value, longest);
            assert_eq!(value, expected);
        }
    }
}
