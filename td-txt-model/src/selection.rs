//! Select grep operands and directory entries.
use crate::allocation::{self, Error, Reservations};
use td_std::prelude::*;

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

#[cfg(test)]
mod tests {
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
