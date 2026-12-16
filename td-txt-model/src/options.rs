//! GNU grep option names and numeric arguments.
/// Why gnulib's `argmatch` declined, which is not the same message.
pub enum NoMatch {
    Invalid,
    /// The value prefixed more than one name and matched none exactly.
    Ambiguous,
}

/// Prefer an exact name over any earlier prefixes, then a unique prefix.
/// An empty prefix matches every name. For grep's three directory modes,
/// this makes `-d ''` ambiguous.
pub fn argmatch<T: Copy>(value: &[u8], names: &[(&[u8], T)]) -> Result<T, NoMatch> {
    let mut hit = None;
    let mut ambiguous = false;
    for (name, payload) in names {
        if *name == value {
            return Ok(*payload);
        }
        if name.starts_with(value) {
            ambiguous |= hit.is_some();
            hit = Some(*payload);
        }
    }
    match hit {
        Some(payload) if !ambiguous => Ok(payload),
        Some(_) => Err(NoMatch::Ambiguous),
        None => Err(NoMatch::Invalid),
    }
}

/// A numeric option argument as GNU's reader takes one: leading whitespace, an
/// optional SIGN, decimal digits (leading zeros and all), and nothing after
/// them. What a negative MEANS is the caller's question -- `-m` reads one as no
/// limit where a context count refuses it -- so the sign is returned rather
/// than judged here.
struct Num {
    negative: bool,
    value: u64,
}

/// A value past what fits SATURATES rather than failing. GNU's reader does, and
/// any count past the input's length already means what the largest one means.
fn parse_num(v: &[u8]) -> Option<Num> {
    let mut i = 0usize;
    while matches!(v.get(i), Some(b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')) {
        i += 1;
    }
    let negative = match v.get(i) {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    let digits = v.get(i..)?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value: u64 = 0;
    for b in digits {
        // The guard above makes every byte a digit, so the subtraction cannot
        // wrap; it saturates rather than `-` only because a bare `-` would
        // panic in debug if that guard were ever widened.
        value = value
            .saturating_mul(10)
            .saturating_add(u64::from(b.saturating_sub(b'0')));
    }
    Some(Num { negative, value })
}

/// `-m`'s argument. A NEGATIVE count is no limit at all -- but `-0` is a zero
/// like any other, since only the VALUE being negative makes it unbounded.
pub fn parse_max_count(v: &[u8]) -> Option<Option<u64>> {
    let n = parse_num(v)?;
    if n.negative && n.value != 0 {
        return Some(None);
    }
    Some(Some(n.value))
}

/// A context count. Negative is refused, `-0` again excepted.
pub fn parse_count(v: &[u8]) -> Option<usize> {
    let n = parse_num(v)?;
    if n.negative && n.value != 0 {
        return None;
    }
    // Saturating, not `try_from(..).ok()?`: a count past `usize` is still a
    // count, and td-txt counts rather than allocating for it.
    Some(usize::try_from(n.value).unwrap_or(usize::MAX))
}

/// A long option's argument policy, so `--max-count 1` works and `--count=1`
/// is refused the way GNU's `getopt_long` refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    None,
    Required,
    /// GNU's `optional_argument`, which `--color` is grep's only user of. It
    /// takes `=VALUE` and NEVER the next argv element, so `grep --color always
    /// f` searches for `always` -- measured against GNU 3.11, where a
    /// `Required` reading would have eaten the pattern.
    Optional,
}

/// Names GNU declares TWICE for one option. `getopt_long` drops a later prefix
/// match that matches the FIRST one in both option and arity (getopt.c:230),
/// which is a comparison against the first rather than a global dedup -- so
/// this is only the "same option" half, and the caller tests the arity.
///
/// Two of the four can never fire, and are here because what makes two names
/// one option is the option rather than the letters: collapsing needs a prefix
/// matching BOTH with one of them matched first, and the only string prefixing
/// `quiet` and `silent` -- or `group-separator` and `no-group-separator` -- is
/// the empty one, whose first match is `--basic-regexp`. Measured: removing
/// either pair changes no spelling, `--=` included. The separator pair has a
/// SECOND, independent reason, which is the arity half below: GNU gives them
/// the same `val` but different arities, so the caller would refuse the
/// collapse even if a shared prefix existed. It is the only pair for which
/// that test could ever be the deciding one.
const SYNONYMS: &[&[&[u8]]] = &[
    &[b"fixed-regexp", b"fixed-strings"],
    &[b"color", b"colour"],
    &[b"group-separator", b"no-group-separator"],
    &[b"quiet", b"silent"],
];

/// Whether two long names are the same option under two spellings.
fn synonymous(a: &[u8], b: &[u8]) -> bool {
    SYNONYMS.iter().any(|g| g.contains(&a) && g.contains(&b))
}

/// Every long option this applet knows, so an unambiguous PREFIX resolves the
/// way GNU's `getopt_long` accepts one (`grep --ignore-c`), an exact name
/// always winning over being a prefix of a longer one.
///
/// GNU grep's long option names, in the order its getopt reports them. A
/// name is here to be RESOLVED, which is not the same as being served: most
/// of these are refused by the dispatch. Every GNU long name is here but
/// `--unix-byte-offsets`, whose divergence is a status rather than a
/// diagnostic, so tabling it would change the wording and leave the
/// difference.
/// This is the order an ambiguity lists its possibilities in, so the table is
/// OUTPUT rather than housekeeping: sorted by name it answers `--d` with
/// `--dereference-recursive` first, which GNU never prints.
const LONG_OPTIONS: &[(&[u8], Arg)] = &[
    (b"basic-regexp", Arg::None),
    (b"extended-regexp", Arg::None),
    (b"fixed-regexp", Arg::None),
    (b"fixed-strings", Arg::None),
    (b"perl-regexp", Arg::None),
    (b"after-context", Arg::Required),
    (b"before-context", Arg::Required),
    (b"binary-files", Arg::Required),
    (b"byte-offset", Arg::None),
    (b"context", Arg::Required),
    (b"color", Arg::Optional),
    (b"colour", Arg::Optional),
    (b"count", Arg::None),
    (b"devices", Arg::Required),
    (b"directories", Arg::Required),
    (b"exclude", Arg::Required),
    (b"exclude-from", Arg::Required),
    (b"exclude-dir", Arg::Required),
    (b"file", Arg::Required),
    (b"files-with-matches", Arg::None),
    (b"files-without-match", Arg::None),
    (b"group-separator", Arg::Required),
    (b"help", Arg::None),
    (b"include", Arg::Required),
    (b"ignore-case", Arg::None),
    (b"no-ignore-case", Arg::None),
    (b"initial-tab", Arg::None),
    (b"label", Arg::Required),
    (b"line-buffered", Arg::None),
    (b"line-number", Arg::None),
    (b"line-regexp", Arg::None),
    (b"max-count", Arg::Required),
    (b"no-filename", Arg::None),
    (b"no-group-separator", Arg::None),
    (b"no-messages", Arg::None),
    (b"null", Arg::None),
    (b"null-data", Arg::None),
    (b"only-matching", Arg::None),
    (b"quiet", Arg::None),
    (b"recursive", Arg::None),
    (b"dereference-recursive", Arg::None),
    (b"regexp", Arg::Required),
    (b"invert-match", Arg::None),
    (b"silent", Arg::None),
    (b"text", Arg::None),
    // Resolved, not served: leaving it out makes it a silent prefix of
    // `--binary-files`. Its arm refuses.
    (b"binary", Arg::None),
    (b"version", Arg::None),
    (b"with-filename", Arg::None),
    (b"word-regexp", Arg::None),
];

pub fn split_long(arg: &[u8]) -> (&[u8], Option<&[u8]>) {
    let mut parts = arg.get(2..).unwrap_or_default().splitn(2, |b| *b == b'=');
    (parts.next().unwrap_or_default(), parts.next())
}

/// In diagnostic order. Only synonyms of the first match collapse.
pub fn candidates(name: &[u8]) -> impl Iterator<Item = (&'static [u8], Arg)> + '_ {
    let mut first = None;
    LONG_OPTIONS
        .iter()
        .copied()
        .filter(move |&(candidate, arity)| {
            if !candidate.starts_with(name) {
                return false;
            }
            match first {
                None => {
                    first = Some((candidate, arity));
                    true
                }
                Some((prior, policy)) => policy != arity || !synonymous(prior, candidate),
            }
        })
}

pub fn resolve_long(name: &[u8]) -> Result<(&'static [u8], Arg), NoMatch> {
    if let Some(&exact) = LONG_OPTIONS.iter().find(|(n, _)| *n == name) {
        return Ok(exact);
    }
    let mut hits = candidates(name);
    let first = hits.next().ok_or(NoMatch::Invalid)?;
    if hits.next().is_some() {
        Err(NoMatch::Ambiguous)
    } else {
        Ok(first)
    }
}

/// What `--color` paints with, under the names `GREP_COLORS` gives them. An
/// empty capability means the element prints with NO escape around it at all,
/// which is not the same as an escape carrying no attributes -- `fn=` drops the
/// wrapper rather than emitting a bare `ESC[m`.
pub struct Colors<'a> {
    /// A match on a SELECTED line, and one on a CONTEXT line. Distinct because
    /// `-v` puts the matching lines in the context, which is the only place a
    /// context match exists to paint.
    pub ms: &'a [u8],
    pub mc: &'a [u8],
    /// The whole selected/context line under the match. Empty by default, so
    /// the common case emits nothing for them.
    pub sl: &'a [u8],
    pub cx: &'a [u8],
    pub fname: &'a [u8],
    pub ln: &'a [u8],
    pub bn: &'a [u8],
    pub se: &'a [u8],
    /// Suppress the `ESC[K` that otherwise follows every escape. Presence
    /// alone sets it: GNU never reads the value, so `ne=0` suppresses too.
    pub ne: bool,
    /// Swap `sl` and `cx`, and only when `-v` is in effect.
    pub rv: bool,
}

impl Default for Colors<'_> {
    fn default() -> Self {
        Self {
            ms: b"01;31",
            mc: b"01;31",
            sl: b"",
            cx: b"",
            fname: b"35",
            ln: b"32",
            bn: b"32",
            se: b"36",
            ne: false,
            rv: false,
        }
    }
}

/// A capability VALUE is `[0-9;]` and nothing else -- not even a surrounding
/// space, which is why `ms= 31` is malformed rather than trimmed.
fn sgr_value(v: &[u8]) -> bool {
    v.iter().all(|b| b.is_ascii_digit() || *b == b';')
}

/// `GREP_COLORS`, whose two failure modes differ and both matter: an unknown
/// NAME is skipped and parsing continues, but a malformed VALUE abandons the
/// rest of the string while keeping every item already read. So `fn=33:ms=zz`
/// still recolours the file name and `ms=zz:fn=33` does not.
/// Which match capabilities `GREP_COLORS` ASSIGNED, which decides whether the
/// legacy variable is still in effect. Assignment, not value: `mt=32:ms=01;36`
/// leaves `ms` holding the legacy string and still counts as overridden.
#[derive(Default)]
struct Assigned {
    ms: bool,
    mc: bool,
}

fn parse_grep_colors<'a>(spec: &'a [u8], c: &mut Colors<'a>, set: &mut Assigned) {
    for item in spec.split(|b| *b == b':') {
        let (name, value) = match item.iter().position(|b| *b == b'=') {
            Some(eq) => (item.get(..eq).unwrap_or_default(), item.get(eq + 1..)),
            None => (item, None),
        };
        // An `=` with nothing before it abandons the rest: GNU refuses to start a
        // value it has no name for. An EMPTY ITEM is different and harmless --
        // `:::` carries no `=` and simply names nothing.
        if value.is_some() && name.is_empty() {
            return;
        }
        // A value present is judged BEFORE the name is looked at, so a malformed
        // one abandons the rest whatever it was written against -- `ne=zz` and
        // `bogus=zz` abort exactly as `ms=zz` does, and `ne` is not set on the
        // way past.
        if let Some(v) = value {
            if !sgr_value(v) {
                return;
            }
        }
        // The booleans are then read by PRESENCE rather than by value, which is
        // why `ne=0` suppresses and why a bare `ne` needs no `=` at all.
        match name {
            b"ne" => {
                c.ne = true;
                continue;
            }
            b"rv" => {
                c.rv = true;
                continue;
            }
            // `mt` is the one COLOUR capability that does something without a
            // value: GNU gives it a function re-pointing `mc` at whatever `ms`
            // holds at that moment, and that counts as ASSIGNING `mc` for the
            // legacy warning. So `ms=32:mt` recolours context matches too, and
            // `mc=33:mt` throws the explicit `mc` away again.
            b"mt" if value.is_none() => {
                c.mc = c.ms;
                set.mc = set.ms;
                continue;
            }
            _ => {}
        }
        // Every other capability is inert without a value -- measured, not
        // assumed: bare `sl`, `cx`, `se`, `bn`, `ln`, `ms`, `mc` and `fn` all do
        // nothing at all.
        let Some(value) = value else { continue };
        let v = value;
        match name {
            b"mt" => {
                c.ms = v;
                c.mc = v;
                set.ms = true;
                set.mc = true;
            }
            b"ms" => {
                c.ms = v;
                set.ms = true;
            }
            b"mc" => {
                c.mc = v;
                set.mc = true;
            }
            b"sl" => c.sl = v,
            b"cx" => c.cx = v,
            b"fn" => c.fname = v,
            b"ln" => c.ln = v,
            b"bn" => c.bn = v,
            b"se" => c.se = v,
            _ => {}
        }
    }
}

/// The legacy warning is due only when at least one match style still
/// derives from GREP_COLOR after the new assignments.
pub fn colors<'a>(
    legacy: Option<&'a [u8]>,
    spec: Option<&'a [u8]>,
) -> (Colors<'a>, Option<&'a [u8]>) {
    let legacy = legacy.filter(|b| !b.is_empty() && sgr_value(b));
    let mut c = Colors::default();
    if let Some(v) = legacy {
        c.ms = v;
        c.mc = v;
    }
    let mut set = Assigned::default();
    if let Some(spec) = spec {
        parse_grep_colors(spec, &mut c, &mut set);
    }
    (c, legacy.filter(|_| !(set.ms && set.mc)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorWhen {
    Never,
    Always,
    Auto,
}

pub fn color_when(value: &[u8]) -> Option<ColorWhen> {
    use ColorWhen::*;
    const NAMES: &[(&[u8], ColorWhen)] = &[
        (b"always", Always),
        (b"yes", Always),
        (b"force", Always),
        (b"never", Never),
        (b"no", Never),
        (b"none", Never),
        (b"auto", Auto),
        (b"tty", Auto),
        (b"if-tty", Auto),
    ];
    NAMES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(value))
        .map(|(_, mode)| *mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_colors_follow_assignment_history() {
        let legacy = Some(b"31".as_slice());
        let (c, warn) = colors(legacy, Some(b"fn=33:ne=0:ms=32:mt:mc=34:bad=x:fn=35"));
        assert_eq!(c.fname, b"33");
        assert!(c.ne);
        assert_eq!(c.ms, b"32");
        assert_eq!(c.mc, b"34");
        assert_eq!(warn, None);
        let (c, warn) = colors(legacy, Some(b"mc=34:mt:ms=:rv"));
        assert_eq!(warn, legacy);
        assert_eq!(c.ms, b"");
        assert_eq!(c.mc, b"31");
        assert!(c.rv);
        assert_eq!(color_when(b"iF-Tty"), Some(ColorWhen::Auto));
        assert_eq!(color_when(b"alw"), None);
    }
    /// glibc dedupes by comparing the option STRUCT -- same `has_arg`, `flag`
    /// and `val` -- so an accidentally duplicated entry collapses there for
    /// free. td-txt names its pairs instead, which is narrower on purpose but
    /// leaves two things the compiler will not check: a repeated name would be
    /// reported as ambiguous with ITSELF, and a typo in the roster silently
    /// stops a real pair collapsing.
    #[test]
    fn the_option_table_and_its_synonym_roster_agree() {
        let names: Vec<&[u8]> = LONG_OPTIONS.iter().map(|(n, _)| *n).collect();
        for (i, n) in names.iter().enumerate() {
            assert!(
                !names.get(i + 1..).unwrap_or_default().contains(n),
                "{} is declared twice, and would be ambiguous with itself",
                String::from_utf8_lossy(n)
            );
        }
        for group in SYNONYMS {
            assert!(group.len() >= 2, "a synonym group needs two names");
            for n in *group {
                assert!(
                    names.contains(n),
                    "{} is in the synonym roster but not the table",
                    String::from_utf8_lossy(n)
                );
            }
            // Deliberately NOT asserted: that a group agrees about its
            // argument policy. glibc collapses on `val` AND `has_arg`, so the
            // roster is the first half and the arity test at the call site is
            // the second. Enumerating GNU's four same-option groups, nothing
            // reaches that second half: `fixed-*` and `color`/`colour` agree
            // about arity, and the one pair that does NOT --
            // `--group-separator` against `--no-group-separator`, both
            // GROUP_SEPARATOR_OPTION -- shares no prefix but the empty one,
            // where neither can be the first match. It is kept because the
            // rule belongs to getopt_long rather than to this table.
        }
    }

    #[test]
    fn long_option_prefixes_keep_arity_and_order() {
        assert_eq!(
            split_long(b"--col=a=b"),
            (b"col".as_slice(), Some(b"a=b".as_slice()))
        );
        assert_eq!(
            split_long(b"--col="),
            (b"col".as_slice(), Some(b"".as_slice()))
        );
        assert_eq!(
            resolve_long(b"col").ok(),
            Some((b"color".as_slice(), Arg::Optional))
        );
        assert_eq!(
            resolve_long(b"colour").ok(),
            Some((b"colour".as_slice(), Arg::Optional))
        );
        assert!(matches!(resolve_long(b"d"), Err(NoMatch::Ambiguous)));
        assert!(candidates(b"d").map(|(n, _)| n).eq([
            b"devices".as_slice(),
            b"directories",
            b"dereference-recursive"
        ]));
        assert!(matches!(resolve_long(b"\xff"), Err(NoMatch::Invalid)));
    }
    #[test]
    fn parse_count_rejects_a_non_number() {
        assert_eq!(parse_count(b"12"), Some(12));
        assert_eq!(parse_count(b"1x"), None);
        assert_eq!(parse_count(b""), None);
    }

    /// The whole numeric grammar, byte by byte. Only LF is impossible in a
    /// corpus `## argv:` line -- it is ONE line -- but a raw VT/FF/CR there is
    /// an invisible byte in a file people read and edit, so all six live here.
    #[test]
    fn parse_num_takes_every_c_whitespace_byte_before_the_digits() {
        for ws in [b' ', b'\t', b'\n', 0x0b, 0x0c, b'\r'] {
            let arg = [ws, b'1'];
            assert_eq!(parse_count(&arg), Some(1), "leading {ws:#04x}");
            let signed = [ws, b'+', b'1'];
            assert_eq!(parse_count(&signed), Some(1), "leading {ws:#04x} then +");
            // Trailing is not leading: the same byte after the digits is fatal.
            let trailing = [b'1', ws];
            assert_eq!(parse_count(&trailing), None, "trailing {ws:#04x}");
        }
    }

    #[test]
    fn parse_num_saturates_rather_than_failing() {
        assert_eq!(parse_count(b"18446744073709551616"), Some(usize::MAX));
        assert_eq!(parse_count(b"99999999999999999999999999"), Some(usize::MAX));
        assert_eq!(
            parse_max_count(b"18446744073709551616"),
            Some(Some(u64::MAX))
        );
    }

    #[test]
    fn a_negative_means_what_the_option_says_it_means() {
        // A context count refuses one; `-m` reads it as no limit at all.
        assert_eq!(parse_count(b"-1"), None);
        assert_eq!(parse_max_count(b"-1"), Some(None));
        // `-0` is the negative whose VALUE is not, so both take it as a zero.
        assert_eq!(parse_count(b"-0"), Some(0));
        assert_eq!(parse_count(b"-00"), Some(0));
        assert_eq!(parse_max_count(b"-0"), Some(Some(0)));
    }

    #[test]
    fn parse_num_refuses_what_is_not_a_plain_decimal() {
        for bad in [
            &b"++1"[..],
            b"+-1",
            b"- 1",
            b"0x10",
            b"1e2",
            b"1_0",
            b"+",
            b"-",
            b".",
            b" ",
        ] {
            assert_eq!(parse_count(bad), None, "{bad:?}");
        }
        // Leading zeros are decimal, not octal.
        assert_eq!(parse_count(b"010"), Some(10));
    }

    /// The one property of `argmatch` that today's three names cannot exercise,
    /// since none of them prefixes another: an exact match found AFTER an
    /// ambiguity still wins. A scan that returned at the ambiguity would refuse
    /// `skip` here, which is what gnulib does not do.
    #[test]
    fn an_exact_argmatch_outranks_an_earlier_ambiguity() {
        let names: [(&[u8], u8); 3] = [(b"skip-all", 1), (b"skip-any", 2), (b"skip", 3)];
        assert_eq!(argmatch(b"skip", &names).ok(), Some(3));
        // Still ambiguous when nothing matches exactly, and order-independent.
        assert!(matches!(
            argmatch(b"skip-a", &names),
            Err(NoMatch::Ambiguous)
        ));
        assert!(matches!(argmatch(b"", &names), Err(NoMatch::Ambiguous)));
        assert_eq!(argmatch(b"skip-al", &names).ok(), Some(1));
        assert!(matches!(argmatch(b"nope", &names), Err(NoMatch::Invalid)));
    }
}
