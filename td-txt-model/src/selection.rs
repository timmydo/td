//! Select grep operands, lines and output spans.
use crate::allocation::{self, Error, Reservations};
use td_std::prelude::*;

/// A final separator terminates its record without starting another.
pub fn records(buf: &[u8], sep: u8) -> impl Iterator<Item = (&[u8], bool)> {
    buf.split_inclusive(move |b| *b == sep)
        .map(move |record| match record.strip_suffix(&[sep]) {
            Some(rec) => (rec, true),
            None => (record, false),
        })
}

/// Update binary detection before zapping NULs. The first binary block
/// must reach the matcher even when later all-zero blocks may be skipped.
pub fn skip_fill(buf: &mut [u8], binary: &mut bool, sep: u8, zap: bool, skip: bool) -> bool {
    let was_binary = *binary;
    *binary |= buf.contains(&0);
    if skip && ((zap && was_binary) || sep == 0) && buf.iter().all(|b| *b == 0) {
        return true;
    }
    if zap && *binary && sep != 0 {
        buf.iter_mut().filter(|b| **b == 0).for_each(|b| *b = sep);
    }
    false
}

/// Which way a `--include`/`--exclude` group answers for the names it matches.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Include,
    Exclude,
}

/// Rules in command-line order. Within each consecutive group all hits
/// have the same effect, so a reverse scan gives the newest group priority.
#[derive(Default)]
pub struct Globs {
    rules: Vec<(Pick, Pat)>,
}
impl Globs {
    pub fn push(&mut self, a: &impl Reservations, pick: Pick, glob: &[u8]) -> Result<(), Error> {
        let pattern = Pat::new(allocation::copy_vec(a, glob)?);
        allocation::push_in(a, &mut self.rules, (pick, pattern))
    }
    /// Whether `name` is searched rather than skipped.
    pub fn selects(&self, name: &[u8], command_line: bool, caret: bool) -> bool {
        for (pick, pat) in self.rules.iter().rev() {
            if glob_hit(pat, name, command_line, caret) {
                return *pick == Pick::Include;
            }
        }
        // No group matched, so the OLDEST decides by its OPPOSITE: a list
        // opening with `--include` selects nothing else, one opening with
        // `--exclude` selects everything else, and an empty list selects all.
        !matches!(self.rules.first(), Some((Pick::Include, _)))
    }
}

/// One glob and WHICH of GNU's two matchers answers for it. gnulib routes a
/// pattern holding none of `? * [` to a hash segment -- an exact compare after
/// `\` unescaping -- and only the rest to `fnmatch`. Reading everything as a
/// glob is wrong twice over: `--include='a\'` selects a file literally named
/// `a\` where fnmatch answers NOMATCH for a trailing backslash, and the two
/// paths disagree about where a suffix may start in a name holding `//`.
enum Pat {
    /// Has a wildcard: `fnmatch`, and a suffix starts only after a `/` that is
    /// NOT followed by another `/`.
    Glob(Vec<u8>),
    /// Has none: an exact compare, and a suffix starts after EVERY `/`.
    Literal(Vec<u8>),
}

impl Pat {
    fn new(mut glob: Vec<u8>) -> Self {
        match has_wildcards(&glob) {
            true => Self::Glob(glob),
            false => {
                // A final backslash quotes nothing and stays literal.
                let len = glob.len();
                let mut escaped = false;
                let mut i = 0;
                glob.retain(|&c| {
                    i += 1;
                    let skip = !escaped && c == b'\\' && i < len;
                    escaped = skip;
                    !skip
                });
                Self::Literal(glob)
            }
        }
    }

    fn matches(&self, name: &[u8], caret: bool) -> bool {
        match self {
            Self::Glob(pat) => crate::glob::glob_match_with(pat, name, caret),
            Self::Literal(pat) => pat.as_slice() == name,
        }
    }
}

/// gnulib's `fnmatch_pattern_has_wildcards`: a `\` HIDES the byte after it, so
/// `a\*c` holds no wildcard at all and is the literal name `a*c`.
fn has_wildcards(pat: &[u8]) -> bool {
    let mut i = 0;
    while let Some(&c) = pat.get(i) {
        match c {
            b'\\' if pat.get(i.saturating_add(1)).is_some() => i = i.saturating_add(2),
            b'?' | b'*' | b'[' => return true,
            _ => i = i.saturating_add(1),
        }
    }
    false
}

/// Whether one pattern answers for `name`. A name the WALK produced is ANCHORED
/// -- its bare last component, matched whole. A `command_line` name is matched
/// whole and then again at each `/`, so the operand `deep/mid/low/c.c` is
/// selected by `low/c.c` and not by `ow/c.c`: a suffix starts at a component.
/// Where a RUN of slashes falls, the two matchers part company -- gnulib's
/// fnmatch path skips a `/` whose next byte is another `/` and its hash path
/// does not, so `d//a.c` is selected by the literal `/a.c` and not by `/a.?`.
fn glob_hit(pat: &Pat, name: &[u8], command_line: bool, caret: bool) -> bool {
    if !command_line {
        return pat.matches(last_component(name), caret);
    }
    if pat.matches(name, caret) {
        return true;
    }
    let mut i = 0;
    while let Some(&c) = name.get(i) {
        i = i.saturating_add(1);
        if c != b'/' {
            continue;
        }
        if matches!(pat, Pat::Glob(_)) && name.get(i) == Some(&b'/') {
            continue;
        }
        if name.get(i..).is_some_and(|tail| pat.matches(tail, caret)) {
            return true;
        }
    }
    false
}

fn last_component(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|b| *b == b'/') {
        Some(at) => name.get(at.saturating_add(1)..).unwrap_or(name),
        None => name,
    }
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The `-w` test splits in two, and this half depends only on the START. That is what
/// lets the scan rule out a start position without matching there (see `regex::Filter`),
/// so both callers must agree on it — hence one function rather than two copies.
pub fn word_start_ok(line: &[u8], s: usize) -> bool {
    s.checked_sub(1)
        .is_none_or(|i| line.get(i).is_none_or(|b| !is_word(*b)))
}

/// The other half: the byte AFTER the span must not be a word byte either. Past the
/// end of the line counts as a boundary.
pub fn word_end_ok(line: &[u8], e: usize) -> bool {
    line.get(e).is_none_or(|b| !is_word(*b))
}

fn eq_fold(a: u8, b: u8, icase: bool) -> bool {
    if icase {
        return a.eq_ignore_ascii_case(&b);
    }
    a == b
}

/// Leftmost occurrence of `needle` in `hay` at or after `from`.
pub fn locate(hay: &[u8], needle: &[u8], from: usize, icase: bool) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return if from <= hay.len() {
            Some((from, from))
        } else {
            None
        };
    }
    let last = hay.len().checked_sub(needle.len())?;
    let mut start = from;
    while start <= last {
        let mut ok = true;
        for (i, want) in needle.iter().enumerate() {
            let Some(got) = hay.get(start + i) else {
                ok = false;
                break;
            };
            if !eq_fold(*got, *want, icase) {
                ok = false;
                break;
            }
        }
        if ok {
            return Some((start, start + needle.len()));
        }
        start += 1;
    }
    None
}

/// Prefer the leftmost span, then the longest — the order `grep -o` prints in.
pub fn better(cur: Option<(usize, usize)>, cand: (usize, usize)) -> (usize, usize) {
    match cur {
        None => cand,
        Some((s, e)) => {
            if cand.0 < s || (cand.0 == s && cand.1 > e) {
                cand
            } else {
                (s, e)
            }
        }
    }
}

use crate::regex::{Error as RegexError, Filter, OnBudget, Regex};

/// A compiled pattern set: literals for `-F`, regexes otherwise. One pattern per
/// line of every `-e`/`-f` argument, matching any of them selects a line.
pub enum Patterns {
    Fixed(Vec<Vec<u8>>),
    Regex(Vec<Regex>),
}

impl Patterns {
    pub fn is_empty(&self) -> bool {
        match self {
            Patterns::Fixed(v) => v.is_empty(),
            Patterns::Regex(v) => v.is_empty(),
        }
    }
}

pub struct Matcher<'a> {
    pub pats: &'a Patterns,
    pub icase: bool,
    pub word: bool,
    pub whole_line: bool,
    pub invert: bool,
    pub regex_matcher: bool,
}
/// Whether every pattern is a plain string, so the set can go to the
/// fixed-string matcher, as GNU grep hands it. The patterns are read joined
/// by newlines, so a pattern ending in `\` meets the next one as `\<newline>`
/// and refuses. A refusal is any metacharacter of the dialect, or an escape
/// that is an operator or assertion in it; any other escape just makes its
/// byte literal.
pub fn all_literal(ere: bool, pats: &[&Vec<u8>]) -> bool {
    // Special unescaped in both dialects, and only in an ERE.
    const META: &[u8] = b"$*.[^";
    const ERE_META: &[u8] = b"(+?{|";
    // Escapes that are operators in both: back-references, the word and
    // space classes, the anchors, and the `\<newline>` of two patterns.
    const ESCAPED_OPS: &[u8] = b"123456789BSWbsw<>`'\n";
    // Escapes a BRE reads as operators -- `\)` among them, so the regex
    // compiler rather than this decides what an unmatched one means.
    const BRE_ESCAPED_OPS: &[u8] = b"()+?{|";
    let mut bytes = pats
        .iter()
        .enumerate()
        .flat_map(|(i, pat)| (i > 0).then_some(&b'\n').into_iter().chain(pat.iter()));
    while let Some(&c) = bytes.next() {
        let refuses = if c == b'\\' {
            bytes
                .next()
                .is_some_and(|e| ESCAPED_OPS.contains(e) || (!ere && BRE_ESCAPED_OPS.contains(e)))
        } else {
            META.contains(&c) || (ere && ERE_META.contains(&c))
        };
        if refuses {
            return false;
        }
    }
    true
}

/// A shorter end for the span `start..end` under `-w`: the longest
/// non-empty match anchored at `start` within a window, if it ends before
/// `end`. The window reaches `end - 1 - from` bytes into the LINE although
/// `from` is where the SEARCH began -- GNU grep measures it so -- so once
/// `-o` has consumed part of the line the window can close over the span
/// and nothing shorter is found: why `word_match` passes over `b` in
/// `a b c`.
fn shorter_at(
    re: &Regex,
    line: &[u8],
    start: usize,
    end: usize,
    from: usize,
    steps: &mut u64,
) -> Result<Option<usize>, RegexError> {
    if end <= start {
        return Ok(None);
    }
    let window = end.saturating_sub(1).saturating_sub(from);
    let len = re.match_anchored(line, window, start, steps)?;
    // Strictly shorter, so the walk at one start always ends.
    Ok(len
        .filter(|&len| len > 0 && start + len < end)
        .map(|len| start + len))
}

/// GNU's `start_ptr`: whether the caller needs the exact SPAN or only whether the
/// line matches at all. Under `-w` these are not one question at two costs but two
/// questions with two ANSWERS, reached through different code in GNU — a line it
/// selects can have no span it will print, which `grep -o -w '\.*'` over `.a` shows:
/// status 0, nothing on stdout.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// Does the line match? GNU asks its dfa, built from the pattern WRAPPED in word
    /// boundaries — `\(^\|[^[:alnum:]_]\)\(PAT\)\([^[:alnum:]_]\|$\)`
    /// (grep/src/dfasearch.c:301-325) — and a hit with no backreference IS the answer
    /// (dfasearch.c:479). So this asks "is there ANY word-bounded span", which is
    /// what the filtered scan asks.
    Selection,
    /// Which span? GNU's retry loop — see `Matcher::word_match`.
    Span,
}

impl Matcher<'_> {
    /// The leftmost-then-longest match in `line` at or after `from`, honoring `-w`/`-x`
    /// — EXCEPT under `OnBudget::Existence`, where the span is only valid as a boolean:
    /// that mode stops at the first acceptable end, so `x\|xy` on `xy` reports `(0,1)`.
    /// Callers that print or edit the span pass `OnBudget::Fail`.
    ///
    /// `-w` cannot be a filter over `search`'s answer: GNU retries SHORTER matches at
    /// the same start before advancing, so a pattern whose greedy span is not
    /// word-bounded can still select the line on a shorter span. `grep -w '\.*'`
    /// selects `..a` (on `.`) and `.a` (on the empty span); testing only the greedy
    /// `..`/`.` would report no match. `search_filtered` carries the test.
    ///
    /// For a reported span with both word and whole-line matching, GNU's
    /// regex matcher includes the record separator. The end can then be
    /// one past the line length. Clamp it before slicing the line.
    pub fn match_at(
        &self,
        line: &[u8],
        from: usize,
        on_budget: OnBudget,
        want: Want,
    ) -> Result<Option<(usize, usize)>, String> {
        // An empty pattern takes no short cut here. It is compiled like any other, and
        // it still has to clear -x/-w: `grep -x ''` selects only EMPTY lines, and
        // `grep -w ''` only a word-bounded gap, which may lie well along the line
        // (`a.` matches on the span after the dot). Short-circuiting on "some pattern
        // is empty" also DISCARDED the other patterns, so `grep -w -e '' -e ab` missed
        // the `ab` GNU selects.
        let mut best: Option<(usize, usize)> = None;
        match self.pats {
            Patterns::Fixed(lits) => {
                for lit in lits {
                    if settles(on_budget, best) {
                        return Ok(best);
                    }
                    let mut at = from;
                    while let Some((s, e)) = locate(line, lit, at, self.icase) {
                        if self.acceptable(line, s, e) {
                            // `-F` reaches the same `match_lines` arm, so a `-w -x`
                            // span runs past the record separator here too.
                            let e = match self.whole_line {
                                true => e + self.separator_in_span(want),
                                false => e,
                            };
                            best = Some(better(best, (s, e)));
                            break;
                        }
                        at = s + 1;
                        if at > line.len() {
                            break;
                        }
                    }
                }
            }
            Patterns::Regex(res) => {
                // A pattern the budget could not settle does not decide the LIST: the
                // list is an OR, so a later pattern may still match, and only if none
                // does is the refusal the answer. Held aside rather than propagated.
                let mut refused: Option<String> = None;
                for re in res {
                    // A match already settles an existence question, and running a
                    // later pathological pattern could only turn that settled YES
                    // into `too complex`.
                    if settles(on_budget, best) {
                        return Ok(best);
                    }
                    let found = if self.whole_line {
                        match from == 0 {
                            // `-x` consumes the span implicitly (it compares the end to
                            // the line length), so it never takes the relaxed budget.
                            true => re.matches_whole(line).map(|hit| match hit {
                                // `-w` AND `-x` together is where the span reaches
                                // PAST the line. GNU's `start_ptr` shortcut is guarded
                                // by `!match_words` (dfasearch.c:512), so with both
                                // flags it falls through to the `match_lines` arm,
                                // whose length is `end - ptr` — measured past the
                                // record separator, which `-o` then prints
                                // (dfasearch.c:514-519).
                                true => Some((0, line.len() + self.separator_in_span(want))),
                                false => None,
                            }),
                            false => Ok(None),
                        }
                    } else if self.word && want == Want::Span {
                        self.word_match(re, line, from)
                    } else if self.word {
                        // The word test belongs INSIDE the scan: GNU retries a shorter
                        // match at the same start before advancing, and the acceptable
                        // span can be shorter than the greedy one (or empty).
                        let span = |s: usize, e: usize| self.acceptable(line, s, e);
                        // Whether a start can bear a word-bounded span depends only on
                        // the byte BEFORE it, so the scan can rule one out without
                        // matching — see `Filter`.
                        let start = |s: usize| word_start_ok(line, s);
                        let filter = Filter {
                            span: &span,
                            start: &start,
                        };
                        // Searching every end costs more than testing one, so a
                        // pathological `-w` pattern can exhaust the budget where the
                        // one-span-per-start algorithm this replaced would have
                        // answered. That refusal is deliberate: the cheap answer is
                        // reachable, but it is the WRONG one — testing only the greedy
                        // span is the bug at the top of this file, and its "no match"
                        // is a false negative, which is worse than a diagnosed refusal.
                        re.search_filtered(line, from, &filter, on_budget)
                            .map(|c| c.map(|c| (c.start(), c.end())))
                    } else {
                        match on_budget {
                            OnBudget::Fail => re.search(line, from),
                            OnBudget::Existence => re.search_existence(line, from),
                        }
                        .map(|c| c.map(|c| (c.start(), c.end())))
                    };
                    match found {
                        Ok(Some(span)) => best = Some(better(best, span)),
                        Ok(None) => {}
                        // Spans are compared ACROSS patterns, so a caller that consumes
                        // one cannot proceed without every pattern's answer.
                        Err(e) if on_budget == OnBudget::Fail => return Err(e.msg),
                        Err(e) => refused = refused.or(Some(e.msg)),
                    }
                }
                if best.is_none() {
                    if let Some(msg) = refused {
                        return Err(msg);
                    }
                }
            }
        }
        Ok(best)
    }

    /// The span `-w` reports once a line is selected, as GNU grep picks it.
    /// It is not a search for any word-bounded span -- that is
    /// `Want::Selection`'s question, and the two disagree: `grep -o -w '..\?'`
    /// prints `a` and `c` of `a b c`, passing the word-bounded `b` that
    /// selection would find.
    ///
    /// Each start is taken in turn, beginning with the leftmost-longest match
    /// from `from`. At a start, a span that is not word-bounded gives way to a
    /// shorter, non-empty match anchored there (see `shorter_at`), until one is
    /// word-bounded or none is shorter; then the next start is the
    /// leftmost-longest match from one byte on. An empty match the search
    /// itself returns is a candidate; an empty shorter one is not.
    ///
    /// A pattern LIST is where this is still not GNU: GNU runs this over the
    /// patterns without a backreference joined as one regex (each with one
    /// apart), td-txt per pattern, taking the leftmost-longest of the
    /// answers. A start whose union span cannot be shrunk into a word can
    /// still be word-bounded for one pattern alone -- see the xfail block in
    /// spec/grep-cli.test.txt. Selection is unaffected.
    fn word_match(
        &self,
        re: &Regex,
        line: &[u8],
        from: usize,
    ) -> Result<Option<(usize, usize)>, RegexError> {
        // ONE budget for the whole walk, not one per search -- see
        // `Regex::search_budgeted`.
        let steps = &mut 0u64;
        let mut search_from = from;
        loop {
            // Always leftmost-then-LONGEST, even where the caller would settle
            // for a boolean: shrinking starts from the longest span.
            let Some(caps) = re.search_budgeted(line, search_from, steps)? else {
                return Ok(None);
            };
            let start = caps.start();
            let mut end = caps.end();
            loop {
                if word_start_ok(line, start) && word_end_ok(line, end) {
                    return Ok(Some((start, end)));
                }
                match shorter_at(re, line, start, end, from, steps)? {
                    Some(shorter) => end = shorter,
                    None => break,
                }
            }
            if start == line.len() {
                return Ok(None);
            }
            search_from = start + 1;
        }
    }

    /// Whether an `-x` span runs one byte past the line, which is `1` only for the
    /// `-w`-and-`-x` span above.
    fn separator_in_span(&self, want: Want) -> usize {
        usize::from(self.word && want == Want::Span && self.regex_matcher)
    }

    /// `-w`/`-x` filters on a candidate span.
    fn acceptable(&self, line: &[u8], s: usize, e: usize) -> bool {
        if self.whole_line && (s != 0 || e != line.len()) {
            return false;
        }
        if self.word && !(word_start_ok(line, s) && word_end_ok(line, e)) {
            return false;
        }
        true
    }

    pub fn selects(&self, line: &[u8]) -> Result<bool, String> {
        // Selection asks only WHETHER the line matches, so a budget exhausted with
        // a match in hand still answers it. `-o` below consumes the span and cannot.
        let hit = self
            .match_at(line, 0, OnBudget::Existence, Want::Selection)?
            .is_some();
        Ok(hit != self.invert)
    }
}

/// Whether a match in hand ends the search over the pattern LIST. Only when the
/// caller asked existence: `-o` and sed compare spans ACROSS patterns and need them all.
fn settles(on_budget: OnBudget, best: Option<(usize, usize)>) -> bool {
    on_budget == OnBudget::Existence && best.is_some()
}

#[cfg(test)]
mod tests {
    #[test]
    fn zero_blocks_preserve_the_binary_transition() {
        let mut binary = false;
        let mut buf = [0; 3];
        assert!(!skip_fill(&mut buf, &mut binary, b'\n', true, true));
        assert!(binary);
        assert_eq!(buf, [b'\n'; 3]);
        assert!(skip_fill(&mut [0; 2], &mut binary, b'\n', true, true));
        assert!(records(b"\0a\0b", 0).eq([(b"".as_slice(), true), (b"a", true), (b"b", false)]));
        assert_eq!(records(b"", 0).next(), None);
    }

    #[test]
    fn pattern_boundaries_and_dialects_determine_literal_dispatch() {
        let slash = b"a\\".to_vec();
        let empty = Vec::new();
        assert!(!all_literal(false, &[&slash, &empty]));
        assert!(all_literal(false, &[&empty, &slash]));
        assert!(all_literal(false, &[&b"a+".to_vec()]));
        assert!(!all_literal(true, &[&b"a+".to_vec()]));
        assert!(all_literal(true, &[&br"\+".to_vec()]));
    }
    #[test]
    fn span_search_and_line_selection_ask_different_word_questions() {
        let re = Regex::compile(br"\.*", crate::regex::Options::default()).unwrap();
        let pats = Patterns::Regex(vec![re]);
        let m = Matcher {
            pats: &pats,
            word: true,
            icase: false,
            whole_line: false,
            invert: false,
            regex_matcher: true,
        };
        assert_eq!(m.selects(b".a"), Ok(true));
        assert_eq!(m.match_at(b".a", 0, OnBudget::Fail, Want::Span), Ok(None));
        let pats = Patterns::Fixed(vec![b"ab".to_vec(), b"abc".to_vec()]);
        let m = Matcher {
            pats: &pats,
            word: false,
            icase: true,
            invert: true,
            ..m
        };
        assert_eq!(
            m.match_at(b"ABC", 0, OnBudget::Fail, Want::Span),
            Ok(Some((0, 3)))
        );
        assert_eq!(m.selects(b"ABC"), Ok(false));
    }
    #[test]
    fn byte_offsets_and_span_precedence_are_bounded() {
        assert_eq!(super::locate(b"aB", b"b", usize::MAX, true), None);
        assert_eq!(super::locate(b"aB", b"b", 0, true), Some((1, 2)));
        assert_eq!(super::locate(b"xyz", b"", 3, false), Some((3, 3)));
        assert_eq!(super::better(Some((1, 3)), (0, 1)), (0, 1));
        assert_eq!(super::better(Some((1, 3)), (1, 4)), (1, 4));
    }
    use super::*;
    #[test]
    fn refusal_preserves_the_list_and_literal_escapes() {
        for limit in 0..2 {
            let mut g = Globs::default();
            assert_eq!(
                g.push(&allocation::Alloc::new(limit), Pick::Include, b"x"),
                Err(allocation::Error)
            );
            assert!(g.selects(b"y", true, true));
        }
        let mut g = Globs::default();
        g.push(&allocation::Alloc::new(2), Pick::Include, b"x")
            .unwrap();
        assert!(!g.selects(b"y", true, true));
        let a = allocation::Alloc::UNLIMITED;
        g.push(&a, Pick::Include, br"a\*\\b\").unwrap();
        assert!(g.selects(br"a*\b\", true, true));
        assert!(!g.selects(br"ax\b\", true, true));
    }
    fn globs(spec: &[(Pick, &str)]) -> Globs {
        let mut g = Globs::default();
        for (pick, pat) in spec {
            let a = allocation::Alloc::UNLIMITED;
            g.push(&a, *pick, pat.as_bytes()).unwrap();
        }
        g
    }

    /// The group rule, which is the whole of why this is a list of ordered
    /// groups rather than an include set and an exclude set. Each row is
    /// measured against GNU grep 3.11; the corpus pins the same pairs end to
    /// end, and these pin the decision alone.
    #[test]
    fn the_newest_matching_group_decides_and_the_oldest_sets_the_default() {
        let inc = globs(&[(Pick::Include, "*.c")]);
        assert!(inc.selects(b"a.c", false, true), "the glob matches");
        assert!(
            !inc.selects(b"a.h", false, true),
            "no group matches, and the oldest is an include"
        );

        let exc = globs(&[(Pick::Exclude, "*.c")]);
        assert!(!exc.selects(b"a.c", false, true));
        assert!(
            exc.selects(b"a.h", false, true),
            "the oldest is an exclude, so the default is to search"
        );

        // The same two options in each order. `a.c` matches BOTH, so only the
        // group order can decide it -- and it decides opposite ways.
        let ei = globs(&[(Pick::Exclude, "a.c"), (Pick::Include, "a.c")]);
        let ie = globs(&[(Pick::Include, "a.c"), (Pick::Exclude, "a.c")]);
        assert!(ei.selects(b"a.c", false, true), "the include is newest");
        assert!(!ie.selects(b"a.c", false, true), "the exclude is newest");
        // And `b.h` matches neither, so each falls to its OLDEST group's
        // opposite -- which is the other way round again.
        assert!(ei.selects(b"b.h", false, true));
        assert!(!ie.selects(b"b.h", false, true));
    }

    /// A run of one kind is ONE group: a glob anywhere in it answers for the
    /// whole run, and a name it does not name falls through to the group
    /// BEFORE it rather than to the default. Measured -- GNU answers this
    /// triple 0, 1, 1.
    #[test]
    fn consecutive_options_of_one_kind_are_a_single_group() {
        let g = globs(&[
            (Pick::Include, "keep.c"),
            (Pick::Exclude, "zzz"),
            (Pick::Exclude, "*.h"),
        ]);
        assert_eq!(g.rules.chunk_by(|a, b| a.0 == b.0).count(), 2);
        assert!(
            g.selects(b"keep.c", false, true),
            "past the exclude group to the include"
        );
        assert!(!g.selects(b"x.h", false, true), "named by the newest group");
        assert!(
            !g.selects(b"other.txt", false, true),
            "no group names it, and the oldest is an include"
        );
    }

    /// A COMMAND-LINE name is matched whole and then at every `/`; a name the
    /// WALK produced is its bare last component. The same glob therefore
    /// answers differently depending only on where the name came from.
    #[test]
    fn a_command_line_name_is_matched_at_every_slash_and_a_walked_one_is_not() {
        let g = globs(&[(Pick::Include, "low/c.c")]);
        assert!(
            g.selects(b"deep/mid/low/c.c", true, true),
            "a suffix at a component"
        );
        assert!(
            !g.selects(b"deep/mid/low/c.c", false, true),
            "the walk offers `c.c` alone"
        );

        // The other direction, and the one that tells the walk's rule from a
        // whole-path compare: a bare last component answers for a walked name.
        // Without this row, replacing the walk's rule with a whole-path match
        // left the test GREEN -- the case above passes either way.
        let base = globs(&[(Pick::Include, "c.c")]);
        assert!(
            base.selects(b"deep/mid/low/c.c", false, true),
            "matched on `c.c`"
        );
        assert!(
            base.selects(b"deep/mid/low/c.c", true, true),
            "the last suffix is that same `c.c`"
        );

        let partial = globs(&[(Pick::Include, "ow/c.c")]);
        assert!(
            !partial.selects(b"deep/mid/low/c.c", true, true),
            "a suffix begins at a component, never inside one"
        );

        // Repeated slashes are not collapsed: each one starts a suffix, so the
        // tail after the FIRST of a pair still begins with a slash.
        let slashed = globs(&[(Pick::Include, "/a.c")]);
        assert!(slashed.selects(b"d//a.c", true, true));
        assert!(!slashed.selects(b"d/a.c", true, true));
    }

    /// An empty list is not a filter: every name is searched, whichever side
    /// asks. The `--exclude-from` of blank lines depends on this.
    #[test]
    fn an_empty_list_selects_everything() {
        let g = Globs::default();
        assert!(g.selects(b"anything", true, true));
        assert!(g.selects(b"anything", false, true));
    }
}
