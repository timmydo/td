//! Word expansion: tilde, parameter, command and arithmetic substitution, then
//! field splitting, pathname expansion and quote removal — in that order.
//!
//! Expansion runs over `QChar`s rather than `String`s. Two bits per character
//! decide everything downstream: `quoted` (never a pathname metacharacter,
//! never a field separator) and `expanded` (came out of a substitution, so IFS
//! may split it). Collapsing to text before splitting is the classic way to get
//! `x='a b'; f $x` and `f "$x"` both wrong.

use crate::ast::{Elem, Param, ParamOp, Seg, Subscript, Word};
use crate::exec::{command_subst, Shell, Sig, R};
use crate::pattern;
use crate::{arith, exec};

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

    pub fn text(chars: &[QChar]) -> String {
        chars.iter().map(|q| q.c).collect()
    }
}

/// A field under construction. `cuts` records, as indices into `chars` and
/// in the order they happened, two things splitting has to see that are not
/// characters.
///
/// A `Quote` is where a quoted segment began, so an empty result is still a
/// field: `""` is one empty argument, while an unquoted empty `$x` is none at
/// all. A position rather than a flag because splitting needs to know which
/// PIECE the quotes fell in: `""$A""` keeps an empty field at each end, where
/// `$A` keeps none.
///
/// A `Break` is the boundary between two positional parameters of an
/// unquoted `$@` or `$*` that will be split. Splitting reads one as IFS
/// WHITESPACE whatever IFS holds: ash joins those parameters on a NUL, which
/// its splitter matches as whitespace, so a boundary absorbs the IFS
/// whitespace beside it and one non-whitespace IFS character after it, and an
/// empty parameter between two is no field.
///
/// An `End` is where an UNQUOTED expansion's characters stopped. ash splits
/// each expansion as a region of its own, and the one rule that does not
/// reach across a region's end is the non-whitespace separator that IFS
/// whitespace before it absorbs: `L='a '; R=':b'; IFS=' :'; $L$R` is `a`, an
/// empty field, `b`, where `x='a :b'; $x` is `a`, `b`. Everything else reads
/// straight through an `End`.
///
/// One list rather than two because a quote and a break can fall at the same
/// index, and which came first decides the answer: `""$@` over `("", b)` is
/// an empty field then `b`, `$@""` over `(a, "")` is `a` then an empty field.
#[derive(Default)]
struct Field {
    chars: Vec<QChar>,
    cuts: Vec<(usize, Cut)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    Quote,
    Break,
    End,
}

impl Field {
    /// A fresh field, already marked when what opens it is quoted.
    fn opened(quoted: bool) -> Field {
        Field {
            chars: Vec::new(),
            cuts: if quoted {
                vec![(0, Cut::Quote)]
            } else {
                Vec::new()
            },
        }
    }

    /// Record that a quoted segment starts here.
    fn quote(&mut self) {
        self.cuts.push((self.chars.len(), Cut::Quote));
    }

    /// Record a parameter boundary here.
    fn brk(&mut self) {
        self.cuts.push((self.chars.len(), Cut::Break));
    }

    /// Record that an unquoted expansion ended here.
    fn end(&mut self) {
        self.cuts.push((self.chars.len(), Cut::End));
    }

    /// Append another field's characters, keeping its cuts at their offsets
    /// in this one.
    fn append(&mut self, other: &Field, quoted: bool) {
        let base = self.chars.len();
        self.cuts
            .extend(other.cuts.iter().map(|&(at, cut)| (base + at, cut)));
        push_chars(&mut self.chars, &other.chars, quoted);
    }
}

/// Full expansion of one word in an argument position: splitting and pathname
/// expansion included.
pub fn expand_fields(sh: &mut Shell, w: &Word) -> R<Vec<String>> {
    let fields = expand_raw(sh, w, false, true)?;
    let split = split_fields(sh, fields);
    let mut out = Vec::new();
    for field in split {
        out.extend(glob_field(sh, &field));
    }
    Ok(out)
}

pub fn expand_word_list(sh: &mut Shell, words: &[Word]) -> R<Vec<String>> {
    let mut out = Vec::new();
    for w in words {
        out.extend(expand_fields(sh, w)?);
    }
    Ok(out)
}

/// Split a word at the `name=` its RAW text begins with. ash decides this on the
/// unexpanded text (`isassignment`, ash.c:6180), so a quote anywhere in the
/// prefix disqualifies it -- `export "n"=$x` and `export n"="$x` are ordinary
/// words that field-split, and only a bare `Lit` can carry the name.
fn assignment_split(w: &Word) -> Option<(String, Word)> {
    let Some(Seg::Lit(first)) = w.0.first() else {
        return None;
    };
    let eq = first.bytes().position(|b| b == b'=')?;
    let name = first.get(..eq)?;
    if !crate::ast::is_name(name) {
        return None;
    }
    let mut rest = Vec::new();
    match first.get(eq + 1..) {
        Some(tail) if !tail.is_empty() => rest.push(Seg::Lit(tail.to_string())),
        _ => {}
    }
    rest.extend(w.0.iter().skip(1).cloned());
    Some((format!("{name}="), Word(rest)))
}

/// The builtins whose assignment-form operands are expanded as assignments:
/// ash's `BUILTIN_ASSIGN` table entries (ash.c:10160), the only ones for which
/// `pseudovarflag` is set.
fn is_assignment_builtin(word: &str) -> bool {
    matches!(word, "export" | "readonly" | "local" | "alias")
}

/// Expand words until at least one field exists, as ash's `fill_arglist`
/// (ash.c:8839) does. A word can expand to nothing, so "the next field" is not
/// "the next word", and the command word cannot be resolved until one appears.
fn fill_fields(
    sh: &mut Shell,
    argv: &mut Vec<String>,
    words: &mut std::slice::Iter<'_, Word>,
) -> R<bool> {
    let start = argv.len();
    for w in words.by_ref() {
        argv.extend(expand_fields(sh, w)?);
        if argv.len() > start {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Walk `command`'s options to the word it wraps, as ash's `parse_command_args`
/// (ash.c:8857) does: `-p` clusters are consumed, `--` ends them, and a bare `-`
/// is the operand. Any other option letter -- or running out of words -- means
/// the `command` builtin itself runs and nothing is wrapped, so this answers
/// `None` and the walk stops.
fn command_operand(
    sh: &mut Shell,
    argv: &mut Vec<String>,
    words: &mut std::slice::Iter<'_, Word>,
    head: usize,
) -> R<Option<usize>> {
    let mut i = head;
    loop {
        if argv.get(i + 1).is_none() && !fill_fields(sh, argv, words)? {
            return Ok(None);
        }
        i += 1;
        let Some(field) = argv.get(i) else {
            return Ok(None);
        };
        match field.as_bytes().split_first() {
            Some((b'-', opts)) if !opts.is_empty() => {
                if opts == b"-" {
                    if argv.get(i + 1).is_none() && !fill_fields(sh, argv, words)? {
                        return Ok(None);
                    }
                    return Ok(Some(i + 1));
                }
                if opts.iter().any(|&c| c != b'p') {
                    return Ok(None);
                }
            }
            _ => return Ok(Some(i)),
        }
    }
}

/// Expand a simple command's words. Identical to `expand_word_list` except for
/// the declaration builtins, whose `name=value` operands skip field splitting and
/// pathname expansion and take tilde expansion after the `=` -- the same handling
/// a real assignment gets, which is what makes `export n=$(cmd)` keep a value with
/// a space in it and `export PATH=~/bin` mean what it says. ash cannot decide this
/// until the command word is expanded and looked up, and neither can this.
///
/// The same goes for bash's compound operands, `local a=(…)`: their elements
/// are expanded here, before the builtin runs as bash expands them, and the
/// builtin itself sees only the bare name. The caller stores the arrays
/// (`exec::run_simple`), since an argument vector of strings cannot hold one.
pub fn expand_command_words(sh: &mut Shell, words: &[Word]) -> R<(Vec<String>, Decl)> {
    let mut argv: Vec<String> = Vec::new();
    let mut decl = Decl::default();
    let mut words = words.iter();
    let mut protect = false;
    let mut compound = false;
    if fill_fields(sh, &mut argv, &mut words)? {
        let mut head = 0;
        let mut nofunc = false;
        // ash's resolution loop (ash.c:10402): follow `command` through its options
        // to whatever it wraps, however many times it is repeated. Once one has been
        // followed the lookup drops functions (`DO_NOFUNC`), so `command export`
        // reaches the builtin past a function of that name -- while a function named
        // `command` is not the builtin and stops the walk before it starts.
        while let Some(name) = argv.get(head) {
            if !nofunc && sh.funcs.get(name.as_str()).is_some() {
                break;
            }
            if name != "command" {
                protect = is_assignment_builtin(name);
                compound = matches!(name.as_str(), "local" | "export" | "readonly");
                decl.after_builtin = name == "local";
                break;
            }
            match command_operand(sh, &mut argv, &mut words, head)? {
                Some(next) => {
                    head = next;
                    nofunc = true;
                }
                // `command` is a regular builtin, not an assignment one, so running
                // it rather than what it wraps protects nothing.
                None => break,
            }
        }
    }
    for w in words {
        if let Some((name, append, elems)) = compound_operand(w).filter(|_| compound) {
            let items = expand_compound(sh, elems)?;
            let bare = crate::allocation::string_in(&sh.allowance, name).map_err(exec::oom)?;
            let name = crate::allocation::string_in(&sh.allowance, name).map_err(exec::oom)?;
            crate::allocation::push_in(&sh.allowance, &mut argv, bare).map_err(exec::oom)?;
            let c = Compound {
                name,
                append,
                items,
            };
            crate::allocation::push_in(&sh.allowance, &mut decl.compounds, c).map_err(exec::oom)?;
            continue;
        }
        if protect {
            if let Some((name, value)) = assignment_split(w) {
                let value = expand_assign(sh, &value)?;
                argv.push(format!("{name}{value}"));
                continue;
            }
        }
        argv.extend(expand_fields(sh, w)?);
    }
    Ok((argv, decl))
}

/// Expansion in a context that takes exactly one word: a redirection target, a
/// `case` subject, an assignment value. No splitting, no pathname expansion.
pub fn expand_single(sh: &mut Shell, w: &Word) -> R<String> {
    Ok(QChar::text(&expand_chars(sh, w, false, false)?))
}

/// Like `expand_single` but keeping the quoting bits, so the result can be used
/// as a pattern.
pub fn expand_pattern(sh: &mut Shell, w: &Word) -> R<Vec<QChar>> {
    expand_chars(sh, w, false, false)
}

/// Expand and flatten to a single run of characters, joining the fields that a
/// `$@` may have produced on IFS's first character.
fn expand_chars(sh: &mut Shell, w: &Word, force_quoted: bool, splitting: bool) -> R<Vec<QChar>> {
    let fields = expand_raw(sh, w, force_quoted, splitting)?;
    // The fields a `$@` made are rejoined on IFS's first character, as `$*`'s
    // are, and on nothing when IFS is empty: ash's `s="$@"` at `IFS=:` is
    // `x:y z` (`word-split::IFS and joining arrays by assignments`), where
    // bash would use a space. That reaches `[[ "$@" == ... ]]` too, which ash
    // does not have and bash joins on a space. Asked only when there is
    // something to join, which spares the lookup for the common one field.
    //
    // Only a NON-splitting expansion reaches here, so no field carries a
    // `Break`, which this would otherwise close up on nothing.
    let sep = match fields.len() {
        0 | 1 => None,
        _ => ifs_value(sh).chars().next(),
    };
    let mut out: Vec<QChar> = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            if let Some(c) = sep {
                out.push(QChar {
                    c,
                    quoted: true,
                    expanded: false,
                });
            }
        }
        out.extend(f.chars.iter().copied());
    }
    Ok(out)
}

/// Expand a word to its fields-before-splitting. More than one field can come
/// out already: `"$@"` produces one per positional parameter.
fn expand_raw(sh: &mut Shell, w: &Word, force_quoted: bool, splitting: bool) -> R<Vec<Field>> {
    let mut done: Vec<Field> = Vec::new();
    let mut cur = Field::default();
    for (i, seg) in w.0.iter().enumerate() {
        match seg {
            Seg::Lit(s) => {
                // A tilde only expands at the very start of a word, and what it
                // expands to is not itself a pattern or split candidate.
                let (home, rest) = if i == 0 {
                    tilde_split(sh, s)
                } else {
                    (String::new(), s.as_str())
                };
                for c in home.chars() {
                    cur.chars.push(QChar {
                        c,
                        quoted: true,
                        expanded: false,
                    });
                }
                for c in rest.chars() {
                    cur.chars.push(QChar {
                        c,
                        quoted: force_quoted,
                        expanded: false,
                    });
                }
            }
            Seg::Quoted(s) => {
                cur.quote();
                for c in s.chars() {
                    cur.chars.push(QChar {
                        c,
                        quoted: true,
                        expanded: false,
                    });
                }
            }
            Seg::Cmd {
                code,
                quoted,
                line,
                backtick,
            } => {
                let q = *quoted || force_quoted;
                if q {
                    cur.quote();
                }
                let out = command_subst(sh, code, *line, *backtick)?;
                push_expanded(&mut cur.chars, &out, q);
                if !q {
                    cur.end();
                }
            }
            // The path is `expanded`, like a command substitution's bytes and
            // unlike a literal, so it is field-split and globbed rather than
            // taken whole: ash splits `<(true)` on `IFS=/` too (measured; the
            // COUNT differs there only because its path has fewer `/`).
            // `quoted` can only come from the CALLER -- there is no quoted
            // spelling of a process substitution, see `Seg::ProcSub` -- and no
            // caller reaches here with it set today: the only words built with
            // `force_quoted` come from `word_from_str_at`, which scans under
            // `in_braces`, where `at_procsub` refuses. Kept because the rule is
            // about the SEGMENT and not about who happens to call it. Review
            // found it unreachable.
            Seg::ProcSub { code, write, line } => {
                if force_quoted {
                    cur.quote();
                }
                let path = crate::process::open_procsub(sh, code, *write, *line)?;
                push_expanded(&mut cur.chars, &path, force_quoted);
                if !force_quoted {
                    cur.end();
                }
            }
            Seg::Arith { expr, quoted } => {
                let q = *quoted || force_quoted;
                if q {
                    cur.quote();
                }
                let text = QChar::text(&expand_chars(sh, expr, false, false)?);
                let value = arith::eval(sh, &text)?;
                push_expanded(&mut cur.chars, &value.to_string(), q);
                if !q {
                    cur.end();
                }
            }
            Seg::Param(p) => {
                expand_param(sh, p, force_quoted, splitting, &mut done, &mut cur)?;
                if !(p.quoted || force_quoted) {
                    cur.end();
                }
            }
            // Raised from HERE rather than from the parser: ash reports it while
            // expanding, so a word in a branch never taken never reports.
            Seg::BadSub(text) => return Err(sh.fatal(&format!("bad substitution: `{text}`"), 2)),
            // An array literal is an assignment's value, which `exec::assign`
            // and `expand_command_words` take apart before anything expands it.
            // The parser refuses every other place one can stand, so reaching
            // here means one slipped past it; this is the same refusal.
            Seg::Array(_) => return Err(sh.fatal("syntax error: unexpected \"(\"", 2)),
        }
    }
    done.push(cur);
    Ok(done)
}

fn push_expanded(out: &mut Vec<QChar>, text: &str, quoted: bool) {
    for c in text.chars() {
        out.push(QChar {
            c,
            quoted,
            expanded: true,
        });
    }
}

/// A slice operand: expanded, then evaluated as arithmetic. An EMPTY one is 0,
/// which is what makes `${v: :2}` and `${v::2}` the first two characters.
/// `arith::eval` answers a null expression with 0 too, so this covers only what
/// it does not call blank -- a Unicode space, which `trim` takes and arithmetic
/// refuses.
fn slice_arith(sh: &mut Shell, w: &Word) -> R<i64> {
    let text = QChar::text(&expand_chars(sh, w, false, false)?);
    if text.trim().is_empty() {
        return Ok(0);
    }
    arith::eval(sh, &text)
}

/// Resolve `offset`/`length` against a sequence of `total` elements, returning
/// the half-open range to take. A NEGATIVE offset counts back from the end; a
/// negative LENGTH is not a count but an end index measured from the end, so
/// `${v:1:-1}` drops the last character. A length that puts the end before the
/// start is fatal, as it is in bash -- the alternative is silently returning
/// nothing for what is almost always an arithmetic mistake.
fn slice_range(
    sh: &mut Shell,
    total: usize,
    offset: i64,
    length: Option<i64>,
    end_relative: bool,
) -> R<(usize, usize)> {
    let total_i = i64::try_from(total).unwrap_or(i64::MAX);
    let start = if offset < 0 {
        let s = total_i.saturating_add(offset);
        // Further back than the whole string reaches: bash yields NOTHING
        // rather than clamping to the front, and raises no error doing it --
        // not even with a length, which the in-range case below would refuse.
        if s < 0 {
            return Ok((0, 0));
        }
        s
    } else if offset > total_i {
        // Past the end is empty, and short-circuits BEFORE the length is
        // looked at: `${v:7:-9}` on six characters is empty where `${v:6:-9}`
        // is the error below. Clamping instead of returning would turn the
        // first into the second.
        return Ok((0, 0));
    } else {
        offset
    };
    let end = match length {
        None => total_i,
        // For a STRING a negative length is an end index measured from the
        // end. For the POSITIONALS bash has no such form and refuses it
        // outright -- but only once the offset is in range, since both
        // out-of-range offsets above answer empty without looking at all.
        Some(l) if l < 0 && end_relative => total_i.saturating_add(l),
        Some(l) if l < 0 => return Err(sh.fatal(&format!("{l}: substring expression < 0"), 1)),
        Some(l) => start.saturating_add(l).min(total_i),
    };
    if end < start {
        let n = length.unwrap_or(0);
        return Err(sh.fatal(&format!("{n}: substring expression < 0"), 1));
    }
    let clamp = |v: i64| usize::try_from(v.clamp(0, total_i)).unwrap_or(0);
    Ok((clamp(start), clamp(end)))
}

fn slice_chars(sh: &mut Shell, chars: &[char], offset: i64, length: Option<i64>) -> R<String> {
    let (a, b) = slice_range(sh, chars.len(), offset, length, true)?;
    Ok(chars.get(a..b).unwrap_or_default().iter().collect())
}

/// `$@`/`$*` slice. The list carries `$0` at its head, so `${@:0}` reaches it --
/// and a NEGATIVE offset counts back over that same list rather than over the
/// positionals alone, which is why `${@: -4}` with three of them yields `$0`
/// and all three. One step further back is empty, as it is for a string.
fn slice_items(
    sh: &mut Shell,
    items: &[String],
    offset: i64,
    length: Option<i64>,
) -> R<Vec<String>> {
    let (a, b) = slice_range(sh, items.len(), offset, length, false)?;
    Ok(items.get(a..b).unwrap_or_default().to_vec())
}

fn expand_param(
    sh: &mut Shell,
    p: &Param,
    force_quoted: bool,
    splitting: bool,
    done: &mut Vec<Field>,
    cur: &mut Field,
) -> R<()> {
    let quoted = p.quoted || force_quoted;

    // `${name[@]}`, `${name[*]}` and `${!name[@]}` are lists, as `$@` is.
    if matches!(
        p.index,
        Some(Subscript::All { .. } | Subscript::Keys { .. })
    ) {
        return expand_elements(sh, p, force_quoted, splitting, done, cur);
    }
    // `${name[i]}` is one element, read once here so its subscript is evaluated
    // once, however many times the operator below reads the value.
    let element = match &p.index {
        Some(Subscript::At(w)) => Some(read_element(sh, &p.name, w)?),
        _ => None,
    };
    let element = element.as_ref();

    // `$@` is the one expansion that yields several fields on its own. When
    // there are no positional parameters it contributes nothing at all — and
    // deliberately does not mark the field as quoted, so a lone `"$@"` expands
    // to zero arguments rather than one empty one.
    //
    // A plain UNQUOTED `$@` or `$*` that will be split is one run with a
    // BREAK between parameters, which splitting reads as IFS whitespace
    // whatever IFS holds -- ash's NUL join, see `Field`. Not a join on IFS's
    // first character, which leaves bash's null field for an empty parameter
    // (`one '' two` at `IFS=x`, where ash has `one two`), and not one field
    // per parameter either, which keeps a null one where a parameter starts
    // with a non-whitespace separator (`a ":b"` at `IFS=:` is `a b` in ash).
    // Under an empty IFS only the breaks split. Quoted, `"$*"` still joins
    // -- and so does a `$*` in a context that takes ONE word (`v=$*`, `case
    // $*`, a redirect target), where there is no splitting to count
    // boundaries with.
    let unquoted_split = !quoted && splitting && (p.name == "@" || p.name == "*");
    if p.op.is_none() && unquoted_split {
        for (i, v) in sh.params.clone().iter().enumerate() {
            if i > 0 {
                cur.brk();
            }
            push_expanded(&mut cur.chars, v, false);
        }
        return Ok(());
    }
    if p.op.is_none() && p.name == "@" {
        let params = sh.params.clone();
        // Each positional becomes its own field; when quoted, every one is a
        // field even if empty (so `"$@"` over ("", "b") yields two args). But a
        // quoted `$@` over ZERO params must NOT mark the field as quoted, so a
        // lone `"$@"` expands to no words rather than one empty word (POSIX).
        if quoted && !params.is_empty() {
            cur.quote();
        }
        for (i, v) in params.iter().enumerate() {
            if i > 0 {
                done.push(std::mem::replace(cur, Field::opened(quoted)));
            }
            push_expanded(&mut cur.chars, v, quoted);
        }
        return Ok(());
    }

    // `${v:off:len}`. Both operands are arithmetic, and for `$@`/`$*` the slice
    // is over the POSITIONALS rather than over their join -- so it can yield
    // several fields and is handled before the scalar path.
    if let Some(ParamOp::Substring { offset, length }) = &p.op {
        let off = slice_arith(sh, offset)?;
        let len = match length {
            Some(l) => Some(slice_arith(sh, l)?),
            None => None,
        };
        if p.name == "@" || p.name == "*" {
            // `${@:0}` is `$0` followed by the positionals, which is the one
            // place `$0` is reachable by index.
            let mut items = vec![sh.arg0.clone()];
            items.extend(sh.params.iter().cloned());
            let picked = slice_items(sh, &items, off, len)?;
            if p.name == "*" {
                // A quoted `$*` is ONE field however few elements it joins, so
                // this marks the field unconditionally where `$@` below does
                // not: `set -- "${*:9}"` passes one empty argument and
                // `set -- "${@:9}"` passes none.
                if quoted {
                    cur.quote();
                }
                // Joined on IFS's first character. A plain unquoted `$*` is
                // broken at its parameters instead (above); a slice is not,
                // and is split from this join as bash splits it.
                let sep = ifs_value(sh)
                    .chars()
                    .next()
                    .map(String::from)
                    .unwrap_or_default();
                push_expanded(&mut cur.chars, &picked.join(&sep), quoted);
                return Ok(());
            }
            // As for a plain `"$@"`: an EMPTY slice must not mark the field
            // quoted, or `set -- "${@:9}"` would pass one empty argument where
            // it should pass none.
            if quoted && !picked.is_empty() {
                cur.quote();
            }
            for (i, v) in picked.iter().enumerate() {
                if i > 0 {
                    done.push(std::mem::replace(cur, Field::opened(quoted)));
                }
                push_expanded(&mut cur.chars, v, quoted);
            }
            return Ok(());
        }
        // A SCALAR slice is an ordinary quoted expansion, so an empty result is
        // still one empty field -- unlike the positional case above, where an
        // empty slice yields none. `"${v:2:0}"` is one argument and `"${@:9}"`
        // is zero, both measured.
        if quoted {
            cur.quote();
        }
        check_set(sh, p, element)?;
        let value = read_param(sh, p, element)?.unwrap_or_default();
        let chars: Vec<char> = value.chars().collect();
        let picked = slice_chars(sh, &chars, off, len)?;
        push_expanded(&mut cur.chars, &picked, quoted);
        return Ok(());
    }

    if quoted {
        cur.quote();
    }

    if matches!(p.op, Some(ParamOp::Length)) {
        let len = match p.name.as_str() {
            // Not the COUNT: ash and dash both give the character length of the
            // `$*` join, so `set -- a b c` makes `${#@}` 5 rather than 3, and
            // `IFS=:` makes it 3. `$#` is the count.
            "@" | "*" => lookup(sh, "*").unwrap_or_default().chars().count(),
            _ => {
                check_set(sh, p, element)?;
                read_param(sh, p, element)?
                    .unwrap_or_default()
                    .chars()
                    .count()
            }
        };
        push_expanded(&mut cur.chars, &len.to_string(), quoted);
        return Ok(());
    }

    let raw = read_param(sh, p, element)?;
    // UNQUOTED, `$@`/`$*` are null by their PARAMETERS -- none, or one that is
    // empty -- so two empty ones are not null even though their join is, which
    // only shows when IFS is empty. QUOTED, the expansion IS that join, so
    // `"${*:-x}"` substitutes where `${*:-x}` does not.
    let empty = match p.name.as_str() {
        "@" | "*" if !quoted && splitting => match sh.params.as_slice() {
            [] => true,
            [only] => only.is_empty(),
            _ => false,
        },
        _ => match &raw {
            None => true,
            Some(v) => v.is_empty(),
        },
    };

    let value: Option<String> = match &p.op {
        None => {
            check_set(sh, p, element)?;
            raw
        }
        // Both are answered above, before this match runs.
        Some(ParamOp::Length | ParamOp::Substring { .. }) => raw,
        Some(ParamOp::Default { word, colon }) => {
            if raw.is_none() || (*colon && empty) {
                return push_word(sh, word, quoted, splitting, done, cur);
            }
            raw
        }
        Some(ParamOp::Alt { word, colon }) => {
            if raw.is_none() || (*colon && empty) {
                Some(String::new())
            } else {
                return push_word(sh, word, quoted, splitting, done, cur);
            }
        }
        Some(ParamOp::Assign { word, colon }) => {
            if raw.is_none() || (*colon && empty) {
                let text = QChar::text(&expand_chars(sh, word, quoted, false)?);
                match element {
                    Some(e) => {
                        let stored = crate::allocation::string_in(&sh.allowance, &text)
                            .map_err(exec::oom)?;
                        sh.set_element(&p.name, e.at, stored)?;
                    }
                    None => {
                        if !crate::ast::is_name(&p.name) {
                            return Err(sh.fatal(&format!("cannot assign to ${}", p.name), 2));
                        }
                        sh.set_var(&p.name, &text)?;
                    }
                }
                Some(text)
            } else {
                raw
            }
        }
        Some(ParamOp::Error { word, colon }) => {
            if raw.is_none() || (*colon && empty) {
                let msg = QChar::text(&expand_chars(sh, word, quoted, false)?);
                let msg = if msg.is_empty() {
                    "parameter not set".to_string()
                } else {
                    msg
                };
                return Err(sh.fatal(&format!("{}: {msg}", p.name), 2));
            }
            raw
        }
        Some(ParamOp::TrimPrefix { pat, longest }) => {
            check_set(sh, p, element)?;
            let subject = raw.unwrap_or_default();
            let units = pattern::compile(&expand_pattern(sh, pat)?);
            Some(pattern::strip_prefix(&units, &subject, *longest).unwrap_or(subject))
        }
        Some(ParamOp::TrimSuffix { pat, longest }) => {
            check_set(sh, p, element)?;
            let subject = raw.unwrap_or_default();
            let units = pattern::compile(&expand_pattern(sh, pat)?);
            Some(pattern::strip_suffix(&units, &subject, *longest).unwrap_or(subject))
        }
        Some(ParamOp::Replace { pat, repl, all }) => {
            check_set(sh, p, element)?;
            let subject = raw.unwrap_or_default();
            let units = pattern::compile(&expand_pattern(sh, pat)?);
            // The replacement is expanded even when the pattern turns out empty:
            // ash expands both before deciding, so `${v/$unset/${x:=y}}` still
            // assigns and a command substitution in it still runs.
            let rep = QChar::text(&expand_chars(sh, repl, quoted, false)?);
            if units.is_empty() {
                // No pattern: ash returns the value untouched rather than
                // matching the empty string everywhere.
                Some(subject)
            } else {
                Some(pattern::replace(&units, &subject, &rep, *all))
            }
        }
    };

    push_expanded(&mut cur.chars, &value.unwrap_or_default(), quoted);
    Ok(())
}

/// The one element a `${name[i]}` names: its index, and its value if set.
struct Element {
    at: usize,
    value: Option<String>,
}

/// Evaluate a `${name[i]}` subscript -- arithmetic, like a slice operand --
/// and read the element. A subscript that is empty, or negative past element
/// 0, is bash's `bad array subscript`.
fn read_element(sh: &mut Shell, name: &str, index: &Word) -> R<Element> {
    let text = QChar::text(&expand_chars(sh, index, false, false)?);
    let at = match text.trim().is_empty() {
        true => None,
        false => {
            let i = arith::eval(sh, &text)?;
            sh.resolve_index(name, i)
        }
    };
    let Some(at) = at else {
        return Err(exec::fatal_args(
            sh,
            format_args!("{name}[{text}]: bad array subscript"),
            1,
        ));
    };
    // Element 0 is the plain reading, so a dynamic name computes it.
    let value = match (at, sh.element(name, at)) {
        (0, _) => var_value(sh, name),
        (_, Some(v)) => Some(crate::allocation::string_in(&sh.allowance, v).map_err(exec::oom)?),
        (_, None) => None,
    };
    Ok(Element { at, value })
}

/// What `p` reads: the element `${name[i]}` named, or the parameter itself.
fn read_param(sh: &mut Shell, p: &Param, element: Option<&Element>) -> R<Option<String>> {
    match element {
        Some(Element { value: Some(v), .. }) => Ok(Some(
            crate::allocation::string_in(&sh.allowance, v).map_err(exec::oom)?,
        )),
        Some(Element { value: None, .. }) => Ok(None),
        None => Ok(lookup(sh, &p.name)),
    }
}

/// `nounset_check` for whatever `p` reads.
fn check_set(sh: &mut Shell, p: &Param, element: Option<&Element>) -> R<()> {
    match element {
        Some(e) if sh.opts.nounset && e.value.is_none() => Err(exec::fatal_args(
            sh,
            format_args!("{}[{}]: parameter not set", p.name, e.at),
            2,
        )),
        Some(_) => Ok(()),
        None => nounset_check(sh, &p.name),
    }
}

/// `${name[@]}` and `${name[*]}` with any operator, and `${!name[@]}`: a list
/// rather than one value, as `$@` and `$*` are. The list is the elements in
/// index order -- the indices, for `keys` -- and turning it into fields
/// follows this shell's own `$@` and `$*` (`push_list`). The operators are
/// bash's: `-`, `+`, `?` and `=` ask whether the list is empty, which an empty
/// array is to them as an unset one is; the trims and the substitution apply
/// to each element; `#` counts them; and a slice selects by index. `set -u`
/// never fires on one, as in bash.
fn expand_elements(
    sh: &mut Shell,
    p: &Param,
    force_quoted: bool,
    splitting: bool,
    done: &mut Vec<Field>,
    cur: &mut Field,
) -> R<()> {
    let (star, keys) = match p.index {
        Some(Subscript::Keys { star }) => (star, true),
        Some(Subscript::All { star }) => (star, false),
        _ => (false, false),
    };
    let quoted = p.quoted || force_quoted;
    // Answered from the counts, so `${#a[@]}` in a loop's test visits nothing.
    if matches!(p.op, Some(ParamOp::Length)) {
        if quoted {
            cur.quote();
        }
        let count = crate::allocation::format_in(
            &sh.allowance,
            format_args!("{}", sh.element_count(&p.name)),
        )
        .map_err(|_| Sig::Allocation)?;
        push_expanded(&mut cur.chars, &count, quoted);
        return Ok(());
    }
    let mut list: Vec<(usize, String)> =
        crate::allocation::with_capacity_in(&sh.allowance, sh.element_count(&p.name))
            .map_err(exec::oom)?;
    // A dynamic name's element 0 is computed, as its plain reading is.
    let dynamic = sh.vars.get(&p.name).is_some_and(|v| v.dynamic.is_some());
    if dynamic {
        let value = var_value(sh, &p.name).unwrap_or_default();
        let item = match keys {
            true => crate::allocation::string_in(&sh.allowance, "0").map_err(exec::oom)?,
            false => value,
        };
        crate::allocation::push_in(&sh.allowance, &mut list, (0, item)).map_err(exec::oom)?;
    }
    for (at, v) in sh.elements(&p.name).skip(usize::from(dynamic)) {
        let item = match keys {
            true => crate::allocation::format_in(&sh.allowance, format_args!("{at}"))
                .map_err(|_| Sig::Allocation)?,
            false => crate::allocation::string_in(&sh.allowance, v).map_err(exec::oom)?,
        };
        crate::allocation::push_in(&sh.allowance, &mut list, (at, item)).map_err(exec::oom)?;
    }
    match &p.op {
        None | Some(ParamOp::Length) => {}
        Some(ParamOp::Substring { offset, length }) => {
            let off = slice_arith(sh, offset)?;
            let len = match length {
                Some(l) => Some(slice_arith(sh, l)?),
                None => None,
            };
            slice_elements(sh, &mut list, off, len)?;
        }
        Some(ParamOp::Default { word, colon }) => {
            if list_absent(sh, &list, *colon, star, quoted, splitting) {
                return push_word(sh, word, quoted, splitting, done, cur);
            }
        }
        // Absent, the alternative is NOTHING -- not even an empty field when
        // quoted: bash's `"${a[@]+x}"` over an empty array is no argument.
        Some(ParamOp::Alt { word, colon }) => {
            if list_absent(sh, &list, *colon, star, quoted, splitting) {
                return Ok(());
            }
            return push_word(sh, word, quoted, splitting, done, cur);
        }
        Some(ParamOp::Error { word, colon }) => {
            if list_absent(sh, &list, *colon, star, quoted, splitting) {
                let msg = QChar::text(&expand_chars(sh, word, quoted, false)?);
                let msg = if msg.is_empty() {
                    "parameter not set"
                } else {
                    &msg
                };
                let sub = if star { '*' } else { '@' };
                return Err(exec::fatal_args(
                    sh,
                    format_args!("{}[{sub}]: {msg}", p.name),
                    2,
                ));
            }
        }
        // bash cannot assign through `[@]` and says so only when it would.
        Some(ParamOp::Assign { colon, .. }) => {
            if list_absent(sh, &list, *colon, star, quoted, splitting) {
                let sub = if star { '*' } else { '@' };
                return Err(exec::fatal_args(
                    sh,
                    format_args!("{}[{sub}]: bad array subscript", p.name),
                    1,
                ));
            }
        }
        Some(ParamOp::TrimPrefix { pat, longest }) => {
            let units = pattern::compile(&expand_pattern(sh, pat)?);
            for (_, item) in &mut list {
                if let Some(cut) = pattern::strip_prefix(&units, item, *longest) {
                    *item = cut;
                }
            }
        }
        Some(ParamOp::TrimSuffix { pat, longest }) => {
            let units = pattern::compile(&expand_pattern(sh, pat)?);
            for (_, item) in &mut list {
                if let Some(cut) = pattern::strip_suffix(&units, item, *longest) {
                    *item = cut;
                }
            }
        }
        Some(ParamOp::Replace { pat, repl, all }) => {
            let units = pattern::compile(&expand_pattern(sh, pat)?);
            let rep = QChar::text(&expand_chars(sh, repl, quoted, false)?);
            if !units.is_empty() {
                for (_, item) in &mut list {
                    *item = pattern::replace(&units, item, &rep, *all);
                }
            }
        }
    }
    push_list(sh, &list, star, quoted, splitting, done, cur)
}

/// Whether a list operand is absent to `-`, `+`, `?` and `=`: no elements at
/// all, or with the colon, null. Null is `$@`'s rule here: unquoted and split,
/// no element or one empty one; otherwise an empty JOIN, which for `@` (joined
/// on a space) is again one empty element.
fn list_absent(
    sh: &Shell,
    list: &[(usize, String)],
    colon: bool,
    star: bool,
    quoted: bool,
    splitting: bool,
) -> bool {
    if list.is_empty() {
        return true;
    }
    if !colon {
        return false;
    }
    let all_empty = list.iter().all(|(_, v)| v.is_empty());
    let one = list.len() == 1;
    if (!quoted && splitting) || !star {
        return one && all_empty;
    }
    all_empty && (one || ifs_value(sh).is_empty())
}

/// A slice of a list operand, by INDEX as bash takes it: from the first
/// element whose index is at least `off` -- a negative `off` counting back
/// from one past the highest -- taking at most `len` of them.
fn slice_elements(
    sh: &mut Shell,
    list: &mut Vec<(usize, String)>,
    off: i64,
    len: Option<i64>,
) -> R<()> {
    let end = list.last().map_or(0, |(i, _)| {
        i64::try_from(*i).unwrap_or(i64::MAX).saturating_add(1)
    });
    let from = if off < 0 {
        end.saturating_add(off)
    } else {
        off
    };
    if from < 0 {
        list.clear();
        return Ok(());
    }
    list.retain(|(i, _)| i64::try_from(*i).unwrap_or(i64::MAX) >= from);
    match len {
        None => {}
        Some(l) if l < 0 => {
            return Err(exec::fatal_args(
                sh,
                format_args!("{l}: substring expression < 0"),
                1,
            ))
        }
        Some(l) => list.truncate(usize::try_from(l).unwrap_or(usize::MAX)),
    }
    Ok(())
}

/// A list's fields, by this shell's rules for `$@` and `$*` (see
/// `expand_param`): broken at elements wherever an unquoted one is split; one
/// field joined on IFS's first character for a quoted `*`; otherwise a field
/// per element, none at all for an empty list.
fn push_list(
    sh: &Shell,
    list: &[(usize, String)],
    star: bool,
    quoted: bool,
    splitting: bool,
    done: &mut Vec<Field>,
    cur: &mut Field,
) -> R<()> {
    if !quoted && splitting {
        for (n, (_, v)) in list.iter().enumerate() {
            if n > 0 {
                cur.brk();
            }
            push_expanded(&mut cur.chars, v, false);
        }
        return Ok(());
    }
    if star {
        if quoted {
            cur.quote();
        }
        let sep = ifs_value(sh).chars().next();
        for (n, (_, v)) in list.iter().enumerate() {
            if n > 0 {
                if let Some(c) = sep {
                    push_expanded(&mut cur.chars, c.encode_utf8(&mut [0; 4]), quoted);
                }
            }
            push_expanded(&mut cur.chars, v, quoted);
        }
        return Ok(());
    }
    if quoted && !list.is_empty() {
        cur.quote();
    }
    for (n, (_, v)) in list.iter().enumerate() {
        if n > 0 {
            let next = std::mem::replace(cur, Field::opened(quoted));
            crate::allocation::push_in(&sh.allowance, done, next).map_err(exec::oom)?;
        }
        push_expanded(&mut cur.chars, v, quoted);
    }
    Ok(())
}

/// Expand a compound assignment's elements: a `[sub]=value` one to
/// `(Some(index), value)`, the value expanded as an assignment's is and the
/// subscript as arithmetic; any other to a `(None, field)` per field, split
/// and globbed as a command's argument is, as bash expands them.
pub fn expand_compound(sh: &mut Shell, elems: &[Elem]) -> R<Vec<(Option<i64>, String)>> {
    let mut out: Vec<(Option<i64>, String)> = Vec::new();
    for elem in elems {
        match elem {
            Elem::Keyed { index, value } => {
                let text = expand_single(sh, index)?;
                if text.trim().is_empty() {
                    return Err(exec::fatal_args(
                        sh,
                        format_args!("[{text}]: bad array subscript"),
                        1,
                    ));
                }
                let at = arith::eval(sh, &text)?;
                let value = expand_assign(sh, value)?;
                crate::allocation::push_in(&sh.allowance, &mut out, (Some(at), value))
                    .map_err(exec::oom)?;
            }
            Elem::Plain(w) => {
                for field in expand_fields(sh, w)? {
                    crate::allocation::push_in(&sh.allowance, &mut out, (None, field))
                        .map_err(exec::oom)?;
                }
            }
        }
    }
    Ok(out)
}

/// A declaration builtin's `name=(…)` operand, expanded.
pub struct Compound {
    pub name: String,
    pub append: bool,
    pub items: Vec<(Option<i64>, String)>,
}

/// What `expand_command_words` found beside the words: a declaration
/// builtin's compound operands, and whether the builtin is `local`, which must
/// declare the names before they are stored, rather than `export` or
/// `readonly`, which mark names already stored.
#[derive(Default)]
pub struct Decl {
    pub compounds: Vec<Compound>,
    pub after_builtin: bool,
}

/// The parts of a `name=(…)` or `name+=(…)` word.
fn compound_operand(w: &Word) -> Option<(&str, bool, &[Elem])> {
    let shape = crate::ast::assignment_shape(&w.0)?;
    match w.0.as_slice() {
        [Seg::Lit(head), Seg::Array(elems)]
            if shape.index_end.is_none() && shape.value_byte == head.len() =>
        {
            Some((shape.name, shape.append, elems))
        }
        _ => None,
    }
}

/// Append a `-` or `+` operator's word to the field being built, keeping the
/// field breaks a `"$@"` inside it makes: the word is expanded as a word, so
/// `${1+"$@"}` is the positionals one field each, which every autoconf
/// configure's re-exec relies on. A word taken as ONE string (`v=${x-"$@"}`,
/// a `case` subject) has no fields to keep and joins them as before.
fn push_word(
    sh: &mut Shell,
    word: &Word,
    quoted: bool,
    splitting: bool,
    done: &mut Vec<Field>,
    cur: &mut Field,
) -> R<()> {
    if !splitting {
        let chars = expand_chars(sh, word, quoted, splitting)?;
        push_chars(&mut cur.chars, &chars, quoted);
        return Ok(());
    }
    let mut fields = expand_raw(sh, word, quoted, splitting)?.into_iter();
    if let Some(first) = fields.next() {
        cur.append(&first, quoted);
    }
    for field in fields {
        let mut next = Field::opened(quoted);
        next.append(&field, quoted);
        done.push(std::mem::replace(cur, next));
    }
    Ok(())
}

/// Append already-expanded characters, keeping any quoting they carry but
/// marking them substitution results (so an unquoted `${x:-a b}` still splits).
fn push_chars(out: &mut Vec<QChar>, chars: &[QChar], quoted: bool) {
    for q in chars {
        out.push(QChar {
            c: q.c,
            quoted: q.quoted || quoted,
            expanded: true,
        });
    }
}

/// `set -u` for the operators that READ the value: a bare `${v}`, `${#v}`, both
/// trims and patsub. The `-`, `+` and `=` forms SUPPLY a value for an unset
/// name, which is how a script asks about one without tripping the option; `?`
/// raises its own error for unset and so needs no help from here. All four
/// therefore skip this check rather than suppressing a failure.
fn nounset_check(sh: &mut Shell, name: &str) -> R<()> {
    // A DYNAMIC name is never unset -- ash's `lookupvar` runs the func BEFORE the
    // VUNSET test, so the value exists by the time anything asks. Reaching for
    // `lookup` here would draw, and the expansion's own read would then be the
    // SECOND draw: `set -u` alone would skip a number.
    let dynamic = sh.vars.get(name).is_some_and(|v| v.dynamic.is_some());
    if sh.opts.nounset && !is_always_set(name) && !dynamic && lookup(sh, name).is_none() {
        return Err(sh.fatal(&format!("{name}: parameter not set"), 2));
    }
    Ok(())
}

/// Parameters that are always set, so `set -u` never fires on them.
fn is_always_set(name: &str) -> bool {
    // `!` is deliberately ABSENT: it is unset until a background job runs.
    matches!(name, "?" | "#" | "$" | "-" | "0" | "@" | "*")
}

/// One draw from ash's `$RANDOM`, which also REWRITES the stored text (ash's
/// `VNOFUNC` write-back) -- so the value last handed out is what an exported
/// RANDOM carries into a child. That write is why the lookup path takes `&mut`.
fn random_value(sh: &mut Shell) -> String {
    let mut gen = sh.random.unwrap_or_else(|| {
        // An unseeded sequence only has to differ per shell: the pid and the
        // clock's nanoseconds.
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        crate::random::Rand::unseeded(std::process::id(), clock)
    });
    let value = gen.next().to_string();
    sh.random = Some(gen);
    // Written straight into the map: `set_var` would fire the seeding hook and
    // reseed the generator from the value it just produced, which is what ash's
    // `VNOFUNC` avoids. The entry is always there -- only a DYNAMIC one reaches
    // here, and the flag lives on the entry.
    let allexport = sh.opts.allexport;
    if let Some(v) = sh.vars.get_mut("RANDOM") {
        v.value = Some(value.clone());
        // The write-back is a `setvareq`, which ORs in VEXPORT under `set -a`
        // like any other assignment -- so a first read under `-a` exports.
        v.exported |= allexport;
    }
    value
}

/// The line, and the WRITE-BACK that makes an exported LINENO mean something.
/// dash formats into the one static `linenovar` buffer on each read (var.c:317)
/// and exports that buffer verbatim, so what a child inherits is the value the
/// last read produced -- empty before the first, and NOT the line the `exec` is
/// on. Same shape as `random_value`'s write-back, and for the same reason;
/// unlike that one it does not OR in `allexport`, because dash's is a `fmtstr`
/// into a buffer rather than ash's `setvareq`. The value is already relative to
/// `funcline`: that subtraction is made once per command, not at each read.
fn lineno_value(sh: &mut Shell) -> String {
    let value = sh.lineno.to_string();
    if let Some(v) = sh.vars.get_mut("LINENO") {
        v.value = Some(value.clone());
    }
    value
}

/// A plain variable's value, honouring the DYNAMIC names. Both the expansion
/// path and the arithmetic evaluator go through here because
/// `$((RANDOM+RANDOM))` must draw TWICE -- reading the stored text instead
/// gives the seed added to itself.
pub fn var_value(sh: &mut Shell, name: &str) -> Option<String> {
    match sh.vars.get(name).and_then(|v| v.dynamic) {
        Some(crate::exec::Dyn::Random) => Some(random_value(sh)),
        Some(crate::exec::Dyn::Lineno) => Some(lineno_value(sh)),
        None => sh.get_var(name),
    }
}

/// The value of a parameter, or `None` when it is unset.
pub fn lookup(sh: &mut Shell, name: &str) -> Option<String> {
    match name {
        "?" => Some(sh.status.to_string()),
        "#" => Some(sh.params.len().to_string()),
        "$" => Some(std::process::id().to_string()),
        "!" => sh.last_bg.map(|p| p.to_string()),
        "-" => Some(sh.opts.letters(sh.interactive)),
        "0" => Some(sh.arg0.clone()),
        "*" => {
            let sep = ifs_value(sh)
                .chars()
                .next()
                .map(String::from)
                .unwrap_or_default();
            Some(sh.params.join(&sep))
        }
        "@" => Some(sh.params.join(" ")),
        _ => {
            if let Ok(n) = name.parse::<usize>() {
                if n == 0 {
                    return Some(sh.arg0.clone());
                }
                return sh.params.get(n - 1).cloned();
            }
            var_value(sh, name)
        }
    }
}

/// Split a literal into (substituted home, remainder). `~` and `~/...` only:
/// `~user` needs the passwd database, which `std` does not expose, so it is left
/// as written — which is also what POSIX says to do for an unknown user.
fn tilde_split<'a>(sh: &Shell, s: &'a str) -> (String, &'a str) {
    let Some(rest) = s.strip_prefix('~') else {
        return (String::new(), s);
    };
    if !(rest.is_empty() || rest.starts_with('/')) {
        return (String::new(), s);
    }
    match sh.get_var("HOME") {
        Some(home) => (home, rest),
        None => (String::new(), s),
    }
}

fn tilde_expand(sh: &Shell, s: &str) -> String {
    let (home, rest) = tilde_split(sh, s);
    format!("{home}{rest}")
}

fn is_ifs_ws(c: char) -> bool {
    c == ' ' || c == '\t' || c == '\n'
}

/// IFS as every reader of it must see it: UNSET is the default set, while
/// SET-and-empty is the request that nothing be split or separated.
pub fn ifs_value(sh: &Shell) -> String {
    sh.get_var("IFS").unwrap_or_else(|| " \t\n".to_string())
}

/// IFS field splitting, applied only to characters that came out of an
/// expansion unquoted.
///
/// A quote mark takes part as a character that is never a separator and
/// adds nothing to the piece: it stops a run of IFS whitespace from being
/// skipped and makes the piece it lands in a field even when empty. That is
/// what keeps `""$A""` at `A='  abc  def  '` four fields wide in ash -- an
/// empty one, `abc`, `def`, an empty one -- while `$A` alone is two, and it is
/// the only rule here: a quoted empty word is one empty field because its
/// mark is a piece of its own. A parameter break is IFS whitespace, under an
/// empty IFS as under any other.
fn split_fields(sh: &Shell, fields: Vec<Field>) -> Vec<Vec<QChar>> {
    let ifs = ifs_value(sh);
    let mut out: Vec<Vec<QChar>> = Vec::new();
    for field in fields {
        let is_sep = |q: &QChar| q.expanded && !q.quoted && ifs.contains(q.c);
        let is_delim = |t: &Tok| match t {
            Tok::Char(q) => is_sep(q),
            Tok::Cut(Cut::Break) => true,
            Tok::Cut(Cut::Quote | Cut::End) => false,
        };
        let is_ws = |t: &Tok| match t {
            Tok::Char(q) => is_sep(q) && is_ifs_ws(q.c),
            Tok::Cut(Cut::Break) => true,
            Tok::Cut(Cut::Quote | Cut::End) => false,
        };
        let is_end = |t: &Tok| matches!(t, Tok::Cut(Cut::End));
        let toks = tokens(field);
        let mut i = 0usize;
        // Leading IFS whitespace never makes an empty first field.
        while toks.get(i).is_some_and(|t| is_ws(t) || is_end(t)) {
            i += 1;
        }
        while i < toks.len() {
            let mut piece = Vec::new();
            while let Some(t) = toks.get(i) {
                if is_delim(t) {
                    break;
                }
                if let Tok::Char(q) = t {
                    piece.push(*q);
                }
                i += 1;
            }
            out.push(piece);
            if i >= toks.len() {
                break;
            }
            // Whitespace, and whether a region ended anywhere in it.
            let mut crossed = false;
            while let Some(t) = toks.get(i).filter(|t| is_ws(t) || is_end(t)) {
                crossed |= is_end(t);
                i += 1;
            }
            // At most one non-whitespace separator delimits a field, and the
            // whitespace that ended a field absorbs one only within its own
            // region: in the next, leading whitespace is merely skipped, so
            // `L='a  '; R='  :b'` is `a`, an empty field, `b`.
            if !crossed && toks.get(i).is_some_and(|t| is_delim(t) && !is_ws(t)) {
                i += 1;
                while toks.get(i).is_some_and(|t| is_ws(t) || is_end(t)) {
                    i += 1;
                }
            }
        }
    }
    out
}

/// One step of a field as splitting reads it.
enum Tok {
    Char(QChar),
    Cut(Cut),
}

/// A field's characters with its cuts interleaved, each before the character
/// it was recorded at and in the order it was recorded.
fn tokens(field: Field) -> Vec<Tok> {
    let mut cuts = field.cuts.into_iter().peekable();
    let mut toks = Vec::with_capacity(field.chars.len() + cuts.len());
    for (at, q) in field.chars.into_iter().enumerate() {
        while let Some((_, cut)) = cuts.next_if(|(m, _)| *m <= at) {
            toks.push(Tok::Cut(cut));
        }
        toks.push(Tok::Char(q));
    }
    toks.extend(cuts.map(|(_, cut)| Tok::Cut(cut)));
    toks
}

/// Pathname expansion. With no match (or `set -f`) the field is used as written,
/// which is what POSIX requires and what scripts rely on.
fn glob_field(sh: &Shell, field: &[QChar]) -> Vec<String> {
    if sh.opts.noglob || !pattern::has_meta(field) {
        return vec![QChar::text(field)];
    }
    let mut matched = glob_walk(sh, field);
    if matched.is_empty() {
        return vec![QChar::text(field)];
    }
    matched.sort();
    matched
}

/// Split a flattened pattern into path components. A `/` separates whether or
/// not a backslash precedes it -- ash's `expmeta` scan reaches the slash through
/// the escape and still treats it as the component boundary -- and that
/// backslash is dropped, so `dir\/*` walks `dir/` rather than looking for a
/// directory whose name ends in a backslash.
fn glob_components(chars: &[char]) -> Vec<Vec<char>> {
    let mut comps = Vec::new();
    let mut cur = Vec::new();
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        match (c, chars.get(i + 1)) {
            ('\\', Some('/')) => {
                comps.push(std::mem::take(&mut cur));
                i += 2;
            }
            ('\\', Some(&n)) => {
                cur.push('\\');
                cur.push(n);
                i += 2;
            }
            ('/', _) => {
                comps.push(std::mem::take(&mut cur));
                i += 1;
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }
    comps.push(cur);
    comps
}

fn glob_walk(sh: &Shell, field: &[QChar]) -> Vec<String> {
    let comps = glob_components(&pattern::preglob(field));
    // A trailing separator selects directories only. Belt-and-braces on Linux,
    // where the trailing slash left ON the path below makes the kernel refuse to
    // stat anything else -- this states the rule locally instead of resting on
    // that, and on the slash surviving `resolve`.
    let trailing_slash = comps.len() > 1 && comps.last().is_some_and(Vec::is_empty);

    // The result is built out of the ORIGINAL text, separators included, as
    // ash's `expmeta` builds `expdir`. Repeated slashes are therefore copied
    // rather than normalised -- `dir//*` lists `dir//f1` -- and an EMPTY
    // component is exactly what carries the extra one. A leading empty
    // component is what roots the walk, so absoluteness needs no flag.
    let mut results: Vec<String> = vec![String::new()];
    let mut globbed = false;
    for (i, comp) in comps.iter().enumerate() {
        if i > 0 {
            for r in &mut results {
                r.push('/');
            }
        }
        if !pattern::has_meta_chars(comp) {
            // The literal components are PATHS, not patterns, so their escapes
            // are spent here rather than handed to the matcher.
            let lit = pattern::unescape(comp);
            for r in &mut results {
                r.push_str(&lit);
            }
            continue;
        }
        globbed = true;
        let units = pattern::compile_chars(comp);
        // A leading `.` is only matched by an explicit literal `.`, and ash
        // steps over ONE leading backslash before asking (ash.c:7957), so `\.f*`
        // reaches dotfiles exactly as `.f*` does.
        let dot_at = usize::from(comp.first() == Some(&'\\'));
        let literal_dot = comp.get(dot_at) == Some(&'.');
        let mut next = Vec::new();
        for base in &results {
            let dir = if base.is_empty() {
                sh.cwd.clone()
            } else {
                sh.resolve(base)
            };
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') && !literal_dot {
                    continue;
                }
                if pattern::matches(&units, &name) {
                    next.push(format!("{base}{name}"));
                }
            }
        }
        results = next;
    }
    if !globbed {
        return Vec::new();
    }
    // The trailing separator is already on the path, the empty final component
    // having carried it, so this only decides WHICH results survive.
    results
        .into_iter()
        .filter(|p| {
            let full = sh.resolve(p);
            if trailing_slash {
                full.is_dir()
            } else {
                full.symlink_metadata().is_ok()
            }
        })
        .collect()
}

/// Assignment values take tilde expansion after `=` and after every unquoted
/// `:` — the `PATH=~/bin:~/sbin` idiom.
pub fn expand_assign(sh: &mut Shell, w: &Word) -> R<String> {
    let mut segs: Vec<Seg> = Vec::new();
    let mut at_start = true;
    for seg in &w.0 {
        match seg {
            Seg::Lit(s) if at_start || s.contains(':') => {
                segs.push(Seg::Lit(tilde_after_colons(sh, s, at_start)));
            }
            other => segs.push(other.clone()),
        }
        at_start = false;
    }
    expand_single(sh, &Word(segs))
}

fn tilde_after_colons(sh: &Shell, s: &str, at_start: bool) -> String {
    let mut out = String::new();
    let mut first = true;
    for part in s.split(':') {
        if !first {
            out.push(':');
        }
        if first && !at_start {
            out.push_str(part);
        } else {
            out.push_str(&tilde_expand(sh, part));
        }
        first = false;
    }
    out
}

impl Shell {
    pub fn syntax_error(&self, error: crate::ast::SynErr) -> Sig {
        if error.is_out_of_memory() {
            return Sig::Allocation;
        }
        self.fatal(error.text(), 2)
    }

    /// Report `msg` on stderr and unwind with `status` — used for the expansion
    /// errors POSIX makes fatal in a non-interactive shell (`set -u`, `${x:?}`).
    pub fn fatal(&self, msg: &str, status: i32) -> Sig {
        let _ = exec::diag(self, msg);
        Sig::Abort(status)
    }

    /// The one spelling of a readonly refusal. `unset_var` answers with a bool,
    /// so `getopts`' OPTARG unset has to raise its own and would otherwise drift
    /// from the assignment path silently.
    pub fn readonly_fatal(&self, name: &str) -> Sig {
        self.fatal(&format!("{name}: is read only"), 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh_with(pairs: &[(&str, &str)]) -> Shell {
        let mut sh = Shell::new_for_test();
        for (k, v) in pairs {
            let _ = sh.set_var(k, v);
        }
        sh
    }

    /// The single word `src` lexes to, for the cases that assert an ERROR --
    /// `fields` swallows one to keep the passing assertions readable.
    fn word(src: &str) -> Word {
        crate::lexer::tokenize(&crate::exec::ShellAllowance::default(), src, 1)
            .ok()
            .and_then(|l| {
                l.toks.into_iter().find_map(|p| match p.tok {
                    crate::lexer::Tok::Word(w) => Some(w),
                    _ => None,
                })
            })
            .unwrap_or_else(|| Word(Vec::new()))
    }

    fn fields(sh: &mut Shell, src: &str) -> Vec<String> {
        let words = crate::lexer::tokenize(&crate::exec::ShellAllowance::default(), src, 1)
            .ok()
            .map(|l| {
                l.toks
                    .into_iter()
                    .filter_map(|p| match p.tok {
                        crate::lexer::Tok::Word(w) => Some(w),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut out = Vec::new();
        for w in &words {
            out.extend(expand_fields(sh, w).unwrap_or_default());
        }
        out
    }

    #[test]
    fn at_inside_a_default_or_alternative_word_keeps_its_fields() {
        // autoconf re-execs configure with `${1+"$@"}`: joining the positionals
        // there hands the new shell ONE argument holding all of them.
        let mut sh = sh_with(&[]);
        sh.params = vec!["a b".into(), String::new(), "c".into()];
        let all = ["a b", "", "c"].map(String::from).to_vec();
        assert_eq!(fields(&mut sh, r#"${1+"$@"}"#), all);
        assert_eq!(fields(&mut sh, r#""${1+$@}""#), all);
        assert_eq!(fields(&mut sh, r#"${unset-"$@"}"#), all);
        assert_eq!(fields(&mut sh, r#"${unset:-"$@"}"#), all);
        assert_eq!(
            fields(&mut sh, r#"x${1:+"$@"}y"#),
            ["xa b", "", "cy"].map(String::from).to_vec()
        );
        // Unquoted, the word's `$@` fields split like a bare `$@`'s.
        assert_eq!(
            fields(&mut sh, "${unset-$@}"),
            ["a", "b", "c"].map(String::from).to_vec()
        );
        // A context that takes ONE string joins them, as before.
        assert_eq!(
            expand_single(&mut sh, &word(r#"${unset-"$@"}"#)).ok(),
            Some("a b  c".to_string())
        );
        // With no positionals the word is "$@" over nothing: no field at all,
        // unless the whole expansion is quoted, which is one empty field.
        sh.params.clear();
        assert!(fields(&mut sh, r#"${unset-"$@"}"#).is_empty());
        assert!(fields(&mut sh, r#"${1+"$@"}"#).is_empty());
        assert_eq!(fields(&mut sh, r#""${unset-$@}""#), vec![String::new()]);
    }

    #[test]
    fn unquoted_expansion_splits_quoted_does_not() {
        let mut sh = sh_with(&[("x", "a b c")]);
        assert_eq!(fields(&mut sh, "$x"), vec!["a", "b", "c"]);
        assert_eq!(fields(&mut sh, "\"$x\""), vec!["a b c"]);
    }

    #[test]
    fn literal_text_is_never_split() {
        let mut sh = sh_with(&[("IFS", ":")]);
        // The literal colon is not a separator; the expanded one is.
        assert_eq!(fields(&mut sh, "a:b"), vec!["a:b"]);
        let mut sh = sh_with(&[("IFS", ":"), ("x", "a:b")]);
        assert_eq!(fields(&mut sh, "$x"), vec!["a", "b"]);
    }

    #[test]
    fn empty_expansion_yields_no_field_but_empty_quotes_do() {
        let mut sh = sh_with(&[("x", "")]);
        assert!(fields(&mut sh, "$x").is_empty());
        assert_eq!(fields(&mut sh, "\"$x\""), vec![""]);
        assert_eq!(fields(&mut sh, "''"), vec![""]);
    }

    #[test]
    fn patsub_is_ashs_with_no_bash_anchors() {
        let mut sh = sh_with(&[("s", "xx_xx_xx"), ("v", "a/b/c"), ("e", "")]);
        assert_eq!(fields(&mut sh, "${s/xx?/yy_}"), vec!["yy_xx_xx"]);
        assert_eq!(fields(&mut sh, "${s//xx?/yy_}"), vec!["yy_yy_xx"]);
        // ash has no `#`/`%` anchors, so those are ordinary pattern characters
        // and a pattern starting with one simply does not match.
        assert_eq!(fields(&mut sh, "${s/#?xx/_yy}"), vec!["xx_xx_xx"]);
        assert_eq!(fields(&mut sh, "${s/%?xx/_yy}"), vec!["xx_xx_xx"]);
        // A leading slash is pattern data, so these replace `/` and `/b`.
        assert_eq!(fields(&mut sh, "${v////-}"), vec!["a-b-c"]);
        assert_eq!(fields(&mut sh, "${v///b/-}"), vec!["a-/c"]);
        // No replacement word deletes; an empty PATTERN returns the value whole.
        assert_eq!(fields(&mut sh, "${v//\\/}"), vec!["abc"]);
        assert_eq!(fields(&mut sh, "${v/}"), vec!["a/b/c"]);
        assert_eq!(fields(&mut sh, "${v//}"), vec!["a/b/c"]);
        // An unset name is the empty subject, not an error.
        assert_eq!(fields(&mut sh, "\"${nope/a/X}\""), vec![""]);
        assert_eq!(fields(&mut sh, "\"${e//a/X}\""), vec![""]);
        // An empty pattern against an EMPTY subject is the one place the two
        // empty-cases meet: the pattern wins, so nothing is replaced. Dropping
        // the empty-pattern guard shows up only here, because everywhere else an
        // empty pattern matches only the empty string and so never applies.
        assert_eq!(fields(&mut sh, "\"${e/${nope}/X}\""), vec![""]);
        assert_eq!(fields(&mut sh, "\"${e//${nope}/X}\""), vec![""]);
        // The REPLACEMENT is expanded even when the pattern came out empty, so an
        // assignment inside it still takes: ash expands both before deciding.
        assert_eq!(fields(&mut sh, "\"${e/${nope}/${w:=SIDE}}\""), vec![""]);
        assert_eq!(sh.get_var("w").as_deref(), Some("SIDE"));
    }

    /// Expand one source word, KEEPING the error -- `fields` swallows it, and
    /// whether an expansion fails is exactly what these assertions are about.
    fn try_expand(sh: &mut Shell, src: &str) -> R<Vec<String>> {
        let toks = crate::lexer::tokenize(&crate::exec::ShellAllowance::default(), src, 1)
            .map_err(|e| sh.fatal(&e.msg, 2))?;
        let mut out = Vec::new();
        for p in toks.toks {
            if let crate::lexer::Tok::Word(w) = p.tok {
                out.extend(expand_fields(sh, &w)?);
            }
        }
        Ok(out)
    }

    #[test]
    fn nounset_reaches_every_operator_that_reads_the_value() {
        let mut sh = sh_with(&[("set", "x")]);
        sh.opts.nounset = true;
        // Reading an unset name is an error however the value is consumed --
        // bare, its length, either trim, or patsub. Only `${#v}` and the three
        // pattern operators were missing the check.
        for src in ["${v}", "${#v}", "${v#x}", "${v%x}", "${v/x/y}", "${v//x/y}"] {
            assert!(
                try_expand(&mut sh, src).is_err(),
                "{src} should be a nounset error"
            );
        }
        // The forms that SUPPLY a value for an unset name suppress it, which is
        // how a script asks about a name without tripping `set -u`.
        for src in ["${v-d}", "${v:-d}", "${v+a}", "${v:+a}", "${v=d}"] {
            assert!(
                try_expand(&mut sh, src).is_ok(),
                "{src} should not trip nounset"
            );
        }
        // Set-but-empty is SET: only an unset name errors.
        let mut sh = sh_with(&[("e", "")]);
        sh.opts.nounset = true;
        for src in ["${e}", "${#e}", "${e#x}", "${e/x/y}"] {
            assert!(try_expand(&mut sh, src).is_ok(), "{src}");
        }
        // `$@`/`$*` are always set, even with no positionals.
        for src in ["${@}", "${*}", "${#@}", "${#*}"] {
            assert!(try_expand(&mut sh, src).is_ok(), "{src}");
        }
        // And their LENGTH is the length of the `$*` join, not the count -- so
        // asserting only that they do not error would bless a wrong value.
        let mut sh = sh_with(&[]);
        sh.params = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(fields(&mut sh, "${#@}"), vec!["5"]);
        assert_eq!(fields(&mut sh, "${#*}"), vec!["5"]);
        assert_eq!(fields(&mut sh, "$#"), vec!["3"]);
        let _ = sh.set_var("IFS", ":");
        assert_eq!(fields(&mut sh, "${#@}"), vec!["5"]);
        // `$!` is the one special parameter that is genuinely UNSET until a
        // background job runs, so it errors like any other unset name -- and
        // expands to nothing without `-u`, where a `0` would name process zero.
        let mut sh = Shell::new_for_test();
        assert_eq!(lookup(&mut sh, "!"), None);
        sh.opts.nounset = true;
        for src in ["${!}", "${#!}", "${!#x}", "${!/x/y}"] {
            assert!(
                try_expand(&mut sh, src).is_err(),
                "{src} should trip nounset"
            );
        }
        assert!(try_expand(&mut sh, "${!-none}").is_ok());
        // The check fires BEFORE the pattern and replacement are expanded, so a
        // side effect in either never happens. The previous landing made patsub
        // expand its replacement eagerly, which is exactly what would hoist that
        // work above this check; nothing else in the tree would notice.
        let mut sh = sh_with(&[]);
        sh.opts.nounset = true;
        assert!(try_expand(&mut sh, "${v/${w:=D}/z}").is_err());
        assert_eq!(
            lookup(&mut sh, "w"),
            None,
            "the replacement must not have run"
        );
        assert!(try_expand(&mut sh, "${v#${w:=D}}").is_err());
        assert_eq!(lookup(&mut sh, "w"), None, "the pattern must not have run");
        // With the subject SET both run, which is what makes the above a
        // statement about ordering rather than about patsub being lazy.
        let _ = sh.set_var("v", "A");
        assert!(try_expand(&mut sh, "${v/${w:=D}/z}").is_ok());
        assert_eq!(lookup(&mut sh, "w").as_deref(), Some("D"));
        sh.last_bg = Some(4321);
        for src in ["${!}", "${#!}"] {
            assert!(
                try_expand(&mut sh, src).is_ok(),
                "{src} after a background job"
            );
        }
    }

    #[test]
    fn parameter_defaults_and_trims() {
        let mut sh = sh_with(&[("f", "archive.tar.gz"), ("e", "")]);
        assert_eq!(fields(&mut sh, "${nope:-anon}"), vec!["anon"]);
        assert_eq!(fields(&mut sh, "${f:-anon}"), vec!["archive.tar.gz"]);
        assert_eq!(fields(&mut sh, "${e:-anon}"), vec!["anon"]);
        assert_eq!(fields(&mut sh, "${e-anon}"), vec![""; 0]);
        assert_eq!(fields(&mut sh, "${#f}"), vec!["14"]);
        assert_eq!(fields(&mut sh, "${f%.gz}"), vec!["archive.tar"]);
        assert_eq!(fields(&mut sh, "${f%%.*}"), vec!["archive"]);
        assert_eq!(fields(&mut sh, "${f#archive.}"), vec!["tar.gz"]);
    }

    #[test]
    fn default_word_is_split_but_its_quotes_survive() {
        let mut sh = sh_with(&[]);
        assert_eq!(fields(&mut sh, "${nope:-a b}"), vec!["a", "b"]);
        assert_eq!(fields(&mut sh, "${nope:-\"a b\"}"), vec!["a b"]);
    }

    #[test]
    fn positional_parameters() {
        let mut sh = sh_with(&[]);
        sh.params = vec!["one".into(), "two three".into()];
        assert_eq!(fields(&mut sh, "$#"), vec!["2"]);
        assert_eq!(fields(&mut sh, "\"$@\""), vec!["one", "two three"]);
        assert_eq!(fields(&mut sh, "$@"), vec!["one", "two", "three"]);
        assert_eq!(fields(&mut sh, "\"$*\""), vec!["one two three"]);
        sh.params.clear();
        assert!(fields(&mut sh, "\"$@\"").is_empty());
        assert_eq!(fields(&mut sh, "\"$*\""), vec![""]);
    }

    /// An escaped slash still SEPARATES -- ash's `expmeta` scan reaches it
    /// through the escape -- and the backslash it carried is dropped.
    #[test]
    fn an_escaped_slash_is_still_a_component_separator() {
        let split = |s: &str| {
            super::glob_components(&s.chars().collect::<Vec<_>>())
                .iter()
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
        // A trailing backslash has nothing to pair with and is kept whole.
        assert_eq!(split("a\\"), vec!["a\\"]);
    }

    #[test]
    fn quoted_glob_characters_do_not_expand() {
        let mut sh = sh_with(&[]);
        // Nothing matches `*.nonexistent-td-sh`, so the field stays literal.
        assert_eq!(
            fields(&mut sh, "*.nonexistent-td-sh"),
            vec!["*.nonexistent-td-sh"]
        );
        assert_eq!(fields(&mut sh, "'*'"), vec!["*"]);
    }

    /// Every expectation below was measured against bash 5.2.
    #[test]
    fn a_substring_counts_from_either_end() {
        let mut sh = sh_with(&[("v", "abcdef")]);
        assert_eq!(fields(&mut sh, "${v:0}"), vec!["abcdef"]);
        assert_eq!(fields(&mut sh, "${v:2}"), vec!["cdef"]);
        assert_eq!(fields(&mut sh, "${v:2:3}"), vec!["cde"]);
        // A zero length is an empty field, not the rest of the string.
        assert_eq!(fields(&mut sh, "\"${v:2:0}\""), vec![""]);
        // An offset past the end clamps rather than failing.
        assert_eq!(fields(&mut sh, "\"${v:7}\""), vec![""]);
        // A negative offset counts back from the end -- and needs the space or
        // the parens, since `${v:-1}` is the DEFAULT operator.
        assert_eq!(fields(&mut sh, "${v: -2}"), vec!["ef"]);
        assert_eq!(fields(&mut sh, "${v:(-2)}"), vec!["ef"]);
        assert_eq!(fields(&mut sh, "${v:-1}"), vec!["abcdef"]);
        // A negative LENGTH is an end index measured from the end, not a count.
        assert_eq!(fields(&mut sh, "${v:1:-1}"), vec!["bcde"]);
        assert_eq!(fields(&mut sh, "\"${v:0:-6}\""), vec![""]);
        // Characters, not bytes.
        let mut u = sh_with(&[("v", "--\u{3bc}--")]);
        assert_eq!(fields(&mut u, "${v:1:3}"), vec!["-\u{3bc}-"]);
    }

    /// Both operands are ARITHMETIC, so they read variables and operators the
    /// way `$(( ))` does, and an EMPTY one is zero.
    #[test]
    fn substring_operands_are_arithmetic() {
        let mut sh = sh_with(&[("v", "abcdef"), ("n", "2")]);
        assert_eq!(fields(&mut sh, "${v:1+1}"), vec!["cdef"]);
        assert_eq!(fields(&mut sh, "${v:1+1:2*1}"), vec!["cd"]);
        assert_eq!(fields(&mut sh, "${v:n}"), vec!["cdef"]);
        assert_eq!(fields(&mut sh, "${v:n:n}"), vec!["cd"]);
        assert_eq!(fields(&mut sh, "${v:0x2:010}"), vec!["cdef"]);
        assert_eq!(fields(&mut sh, "${v:${#v}-2}"), vec!["ef"]);
        let mut e = sh_with(&[("v", "123")]);
        assert_eq!(fields(&mut e, "${v:0}"), vec!["123"]);
        assert_eq!(fields(&mut e, "\"${v::}\""), vec![""]);
        assert_eq!(fields(&mut e, "${v: }"), vec!["123"]);
    }

    /// The colon between offset and length is found at the TOP level, so one
    /// inside a substitution or a ternary is not it.
    #[test]
    fn the_slice_colon_is_found_at_the_top_level() {
        let mut sh = sh_with(&[("v", "abcdef")]);
        // `1>0?1:2` is one expression whose colon belongs to the ternary.
        assert_eq!(fields(&mut sh, "${v:1>0?1:2}"), vec!["bcdef"]);
        assert_eq!(fields(&mut sh, "${v:$(echo 1):$(echo 2)}"), vec!["bc"]);
    }

    /// `$@`/`$*` slice the POSITIONALS rather than their join, so a slice of
    /// `$@` is several fields. `${@:0}` is the one place `$0` has an index.
    #[test]
    fn a_positional_slice_yields_fields() {
        let mut sh = Shell::new_for_test();
        sh.params = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(fields(&mut sh, "${@:1:2}"), vec!["a", "b"]);
        assert_eq!(fields(&mut sh, "${@:2}"), vec!["b", "c"]);
        // A negative offset counts from the last POSITIONAL, not from `$0`.
        assert_eq!(fields(&mut sh, "${@: -2}"), vec!["b", "c"]);
        assert_eq!(fields(&mut sh, "\"${@:9}\""), Vec::<String>::new());
        // `$*` joins on IFS's first character instead.
        assert_eq!(fields(&mut sh, "\"${*:1:2}\""), vec!["a b"]);
        let _ = sh.set_var("IFS", "-");
        assert_eq!(fields(&mut sh, "\"${*:1:2}\""), vec!["a-b"]);
        // Quoting keeps each element one field even when it contains a blank.
        let mut q = Shell::new_for_test();
        q.params = vec!["x y".into(), "z".into()];
        assert_eq!(fields(&mut q, "\"${@:1:1}\""), vec!["x y"]);
        assert_eq!(fields(&mut q, "${@:1:1}"), vec!["x", "y"]);
    }

    /// An unquoted `$*` that splits never joins: it breaks at each parameter,
    /// and under an EMPTY IFS only those breaks split, so a parameter's own
    /// spaces survive. `word-split::$* with empty IFS` grades it.
    #[test]
    fn an_unquoted_star_does_not_join_when_ifs_is_empty() {
        let mut sh = Shell::new_for_test();
        sh.params = vec!["1 2".into(), "3  4".into()];
        let _ = sh.set_var("IFS", "");
        assert_eq!(fields(&mut sh, "$*"), vec!["1 2", "3  4"]);
        assert_eq!(fields(&mut sh, "${*}"), vec!["1 2", "3  4"]);
        assert_eq!(fields(&mut sh, "$@"), vec!["1 2", "3  4"]);
        // Quoted it still joins, with nothing between: `"$*"` is one field
        // however empty the separator is.
        assert_eq!(fields(&mut sh, "\"$*\""), vec!["1 23  4"]);
    }

    /// Unquoted, `$*` is null by its PARAMETERS -- none, or one empty one --
    /// so two empty ones are not null; quoted it is their join, which under an
    /// empty IFS is. The corpus grades the two spellings as separate cases with
    /// opposite answers (`var-op-test::$* ("" "") and - and + (IFS=)` against
    /// `::"$*" ("" "") and - and + (IFS=)`).
    #[test]
    fn whether_star_is_null_depends_on_whether_it_is_quoted() {
        let mut sh = Shell::new_for_test();
        sh.params = vec!["".into(), "".into()];
        let _ = sh.set_var("IFS", "");
        assert_eq!(fields(&mut sh, "${*:-SUB}"), Vec::<&str>::new());
        assert_eq!(fields(&mut sh, "\"${*:-SUB}\""), vec!["SUB"]);
        // `:+` is the same question answered the other way round -- and the one
        // place this follows the corpus AGAINST dash 0.5.12, which strips its
        // splitting flag for `:+` and so leaves the word unsubstituted.
        assert_eq!(fields(&mut sh, "${*:+SUB}"), vec!["SUB"]);
        // A SINGLE-WORD context asks the join even unquoted, because there is
        // no splitting to count boundaries with: dash keys this on the same
        // flag, not on quoting. `v=${*:-SUB}` is `SUB` where `c ${*:-SUB}` is
        // no field at all.
        assert_eq!(
            expand_single(&mut sh, &word("${*:-SUB}")).ok(),
            Some("SUB".into())
        );
        // One empty parameter is null either way: the SECOND is what turns it.
        sh.params = vec!["".into()];
        assert_eq!(fields(&mut sh, "${*:-SUB}"), vec!["SUB"]);
        assert_eq!(fields(&mut sh, "\"${*:-SUB}\""), vec!["SUB"]);
    }

    /// Inside a double-quoted `${...}`, the WORD of a substitution operator is
    /// itself a double-quoted body: a `'` is an ordinary character while a `"`
    /// still opens a quoted run. The PATTERN operators are the other way round,
    /// which is the asymmetry `var-sub-quote::"${undef-'c d'}" and
    /// "${foo%'c d'}" are parsed differently` grades.
    #[test]
    fn a_quoted_substitution_word_keeps_its_single_quotes() {
        let mut sh = Shell::new_for_test();
        assert_eq!(fields(&mut sh, "\"${u-'c d'}\""), vec!["'c d'"]);
        assert_eq!(fields(&mut sh, "\"${u-\"c d\"}\""), vec!["c d"]);
        // The backslash follows double-quote rules: KEPT before a `'`, which it
        // does not escape there, and consumed before a `"`, which it does.
        assert_eq!(fields(&mut sh, "\"${u-a\\'b}\""), vec!["a\\'b"]);
        assert_eq!(fields(&mut sh, "\"${u-a\\\"b}\""), vec!["a\"b"]);
        // `}` is special HERE and nowhere else, so the backslash protecting one
        // is consumed where a plain `"a\}b"` keeps it.
        assert_eq!(fields(&mut sh, "\"${u-a\\}b}\""), vec!["a}b"]);
        assert_eq!(fields(&mut sh, "\"a\\}b\""), vec!["a\\}b"]);
        // Every operator on the roster, not just `-`: narrowing it is a change
        // the corpus cannot see.
        assert_eq!(fields(&mut sh, "\"${a='c d'}\""), vec!["'c d'"]);
        assert_eq!(fields(&mut sh, "\"${b+'c d'}\""), vec![""]);
        let _ = sh.set_var("s", "x");
        assert_eq!(fields(&mut sh, "\"${s+'c d'}\""), vec!["'c d'"]);
        assert_eq!(fields(&mut sh, "\"${s?'c d'}\""), vec!["x"]);
        // Unquoted, the `'` quotes as it always did.
        assert_eq!(fields(&mut sh, "${u-'c d'}"), vec!["c d"]);
        // And a pattern's quotes are real even inside the same outer quotes.
        let _ = sh.set_var("foo", "a b c d");
        assert_eq!(fields(&mut sh, "\"${foo%'c d'}\""), vec!["a b "]);
    }

    /// Inside double quotes a `'` quotes nothing, so it does not protect the
    /// `}` that ENDS the expansion either -- `"${u-'x}y'}"` is the word `'x`
    /// followed by the literal outer text `y'}`. A `"` still protects one, and
    /// `$'...'` is not a construct there. The rule is the SUBSTITUTION
    /// operators' alone: a pattern's quotes are real, which is why
    /// `"${v#'}'}"` still strips a brace.
    #[test]
    fn a_quote_protects_a_brace_only_where_it_quotes() {
        let mut sh = Shell::new_for_test();
        assert_eq!(fields(&mut sh, "\"${u-it's}\""), vec!["it's"]);
        assert_eq!(fields(&mut sh, "\"${u-'x}y'}\""), vec!["'xy'}"]);
        assert_eq!(fields(&mut sh, "\"${u-$'a}b'}\""), vec!["$'ab'}"]);
        // A `"` does protect it, and its backslash-brace is consumed because
        // that brace is the expansion's, not the string's.
        assert_eq!(fields(&mut sh, "\"${u-\"a}b\"}\""), vec!["a}b"]);
        assert_eq!(fields(&mut sh, "${u-\"a\\}b\"}"), vec!["a}b"]);
        // The pattern side is unchanged: those quotes quote.
        let _ = sh.set_var("v", "}");
        assert_eq!(fields(&mut sh, "\"${v#'}'}\""), vec![""]);
        // Which means name and operator must be split exactly as the parser
        // splits them: `${#x}` is a length, but `${#-x}` is the parameter `#`
        // with a default, so its body IS double-quoted syntax.
        sh.params = vec!["a".into(), "b".into()];
        assert_eq!(fields(&mut sh, "\"${#-'}'}\""), vec!["2'}"]);
        assert_eq!(fields(&mut sh, "\"${#v}\""), vec!["1"]);
        // The whole operator roster, and the colon form, take the rule too.
        let _ = sh.set_var("s", "x");
        assert_eq!(fields(&mut sh, "\"${s+'x}y'}\""), vec!["'xy'}"]);
        assert_eq!(fields(&mut sh, "\"${u='x}y'}\""), vec!["'xy'}"]);
        assert_eq!(fields(&mut sh, "\"${z:-'x}y'}\""), vec!["'xy'}"]);
    }

    /// With `'` demoted, nothing shields a `}` inside a NESTED construct, so
    /// each is copied whole and lexed on its own -- where a `'` quotes again.
    /// A bare `{` stops nesting too, as it does in dash: only `${` opens a
    /// level, so `"${u-'a{b'}c}"` ends at the brace after the quoted one.
    #[test]
    fn a_nested_construct_keeps_its_own_quoting() {
        let mut sh = Shell::new_for_test();
        let _ = sh.set_var("w", "}");
        assert_eq!(
            fields(&mut sh, "\"${u-$(printf '%s' 'a}b')}\""),
            vec!["a}b"]
        );
        assert_eq!(fields(&mut sh, "\"${u-${w#'}'}}\""), vec![""]);
        assert_eq!(fields(&mut sh, "\"${u-'a{b'}c}\""), vec!["'a{b'c}"]);
        // A `"` run inside the word, which pins the quoted-outer spelling that
        // the unquoted one below does not reach.
        assert_eq!(fields(&mut sh, "\"${u-\"a\\}b\"}\""), vec!["a}b"]);
        assert_eq!(fields(&mut sh, "${u-\"a\\}b\"}"), vec!["a}b"]);
    }

    /// The `:-`/`:+` WORD inherits the outer splitting flag, as dash's
    /// `VSMINUS`/`VSPLUS` inherit `EXP_FULL` while `:=`/`:?` strip it. Without
    /// that, a nested `${undef:-${*:-SUB}}` answers the inner one as a
    /// single-word context and substitutes where dash and bash yield nothing.
    #[test]
    fn the_default_word_inherits_the_outer_splitting_flag() {
        let mut sh = Shell::new_for_test();
        sh.params = vec!["".into(), "".into()];
        let _ = sh.set_var("IFS", "");
        assert_eq!(fields(&mut sh, "${undef:-${*:-SUB}}"), Vec::<&str>::new());
        assert_eq!(fields(&mut sh, "\"${undef:-${*:-SUB}}\""), vec!["SUB"]);
    }

    /// Skipping the join is bounded to contexts that SPLIT. A single-word
    /// context has nothing to undo the join with, so several fields would be
    /// rejoined on a space that is not the separator: `IFS=; v=$*` is `ab`,
    /// never `a b`. Nothing in the corpus covers this -- its only `$*`
    /// assignment case runs at `IFS=:` -- so the guard lives here.
    #[test]
    fn a_single_word_context_still_joins_the_star() {
        let mut sh = Shell::new_for_test();
        sh.params = vec!["a".into(), "b".into()];
        let _ = sh.set_var("IFS", "");
        assert_eq!(expand_single(&mut sh, &word("$*")).ok(), Some("ab".into()));
        assert_eq!(
            expand_single(&mut sh, &word("-$*-")).ok(),
            Some("-ab-".into())
        );
        // `$@` is rejoined the same way, as ash's is: on nothing here, on
        // IFS's first character when there is one, on a space when unset.
        assert_eq!(expand_single(&mut sh, &word("$@")).ok(), Some("ab".into()));
        assert_eq!(
            expand_single(&mut sh, &word("\"$@\"")).ok(),
            Some("ab".into())
        );
        let _ = sh.set_var("IFS", ":x");
        assert_eq!(expand_single(&mut sh, &word("$@")).ok(), Some("a:b".into()));
        sh.unset_var("IFS");
        assert_eq!(expand_single(&mut sh, &word("$@")).ok(), Some("a b".into()));
    }

    /// A plain unquoted `$@` or `$*` that splits breaks at each parameter,
    /// and the break is IFS WHITESPACE whatever IFS holds -- ash's NUL join.
    /// So an EMPTY parameter is no field at all (`word-split::IFS=x and ''
    /// and $@`), where bash's join-then-split leaves a null one, and a
    /// parameter that starts with a non-whitespace separator loses it to the
    /// break, where one field per parameter would keep a null field. Every
    /// answer below was measured on busybox 1.37.0's ash.
    #[test]
    fn an_unquoted_star_breaks_at_parameters_as_whitespace() {
        let mut sh = Shell::new_for_test();
        let mut at = |params: &[&str], ifs: &str, src: &str| {
            sh.params = params.iter().map(|p| p.to_string()).collect();
            let _ = sh.set_var("IFS", ifs);
            fields(&mut sh, src)
        };
        assert_eq!(at(&["", "a"], ":", "$*"), vec!["a"]);
        assert_eq!(at(&["", "a"], ":", "$@"), vec!["a"]);
        assert_eq!(at(&["one", "", "two"], "zx", "$*"), vec!["one", "two"]);
        // A parameter's own separators still split it, and a trailing one
        // still makes no empty field: `a:` is `a`, not `a` and nothing.
        assert_eq!(at(&["a:", "b::c"], ":", "$*"), vec!["a", "b", "", "c"]);
        // A separator just after a break is absorbed by it.
        assert_eq!(at(&["a", ":b"], ":", "$*"), vec!["a", "b"]);
        assert_eq!(at(&["a", ":"], ":", "$*"), vec!["a"]);
        assert_eq!(at(&["a", ":", "b"], ":", "$*"), vec!["a", "b"]);
        assert_eq!(at(&["a", "", ":b"], ":", "$@"), vec!["a", "b"]);
        assert_eq!(at(&["a ", ": b"], " :", "$*"), vec!["a", "b"]);
        // Under an empty IFS only the breaks split.
        assert_eq!(at(&["1 2", "", "3"], "", "=$*="), vec!["=1 2", "3="]);
        // A quote at the same index as a break keeps the order it came in.
        assert_eq!(at(&["", "b"], ":", "\"\"$@"), vec!["", "b"]);
        assert_eq!(at(&["a", ""], ":", "$@\"\""), vec!["a", ""]);
        // Quoted, the join is one field with the empty parameter inside it.
        assert_eq!(at(&["", "a"], ":", "\"$*\""), vec![":a"]);
    }

    /// The whitespace that ends a field absorbs one following non-whitespace
    /// separator only inside the expansion it came from; across into the
    /// next, the separator makes an empty field. Measured on ash.
    #[test]
    fn a_separator_is_absorbed_only_within_its_own_expansion() {
        let mut sh = sh_with(&[("IFS", " :"), ("L", "a "), ("R", ":b"), ("X", "a :b")]);
        assert_eq!(fields(&mut sh, "$X"), vec!["a", "b"]);
        assert_eq!(fields(&mut sh, "$L$R"), vec!["a", "", "b"]);
        let mut sh = sh_with(&[("IFS", " :"), ("L", "a  "), ("R", "  :b")]);
        assert_eq!(fields(&mut sh, "$L$R"), vec!["a", "", "b"]);
        // A trailing empty parameter's break is whitespace that cannot reach
        // into the next expansion either.
        let mut sh = sh_with(&[("IFS", ":"), ("x", ":b")]);
        sh.params = vec!["a".into(), "".into()];
        assert_eq!(fields(&mut sh, "$*$x"), vec!["a", "", "b"]);
        // A separator that is itself the delimiter is unaffected.
        let mut sh = sh_with(&[("IFS", ":"), ("L", "a"), ("R", ":b")]);
        assert_eq!(fields(&mut sh, "$L$R"), vec!["a", "b"]);
    }

    /// KNOWN DIVERGENCE, pinned so changing it is deliberate: ash never lets
    /// whitespace absorb a separator in the expansion right after a quoted
    /// `"$@"` with parameters (its `nulonly` region leaves `ifsspc` unset), so
    /// `set -- a b; IFS=': '; y='  :c'; f "$@"$y` is `a`, `b`, an empty
    /// field, `c` there. This shell absorbs it. No corpus case reaches it.
    #[test]
    fn whitespace_after_a_quoted_at_still_absorbs_here() {
        let mut sh = sh_with(&[("IFS", ": "), ("y", "  :c")]);
        sh.params = vec!["a".into(), "b".into()];
        assert_eq!(fields(&mut sh, "\"$@\"$y"), vec!["a", "b", "c"]);
    }

    /// An empty quoted string is part of the PIECE it lands in, so a field
    /// that holds nothing else survives splitting: ash keeps an empty field at
    /// each end of `""$A""` and between `$A""$B`, and keeps none for `$A`.
    #[test]
    fn an_empty_quote_keeps_the_piece_it_lands_in() {
        let mut sh = sh_with(&[("A", "  abc  def  "), ("L", "a  "), ("R", "  b")]);
        assert_eq!(fields(&mut sh, "$A"), vec!["abc", "def"]);
        assert_eq!(fields(&mut sh, "\"\"$A\"\""), vec!["", "abc", "def", ""]);
        assert_eq!(fields(&mut sh, "''$A"), vec!["", "abc", "def"]);
        assert_eq!(fields(&mut sh, "$A''"), vec!["abc", "def", ""]);
        assert_eq!(fields(&mut sh, "x\"\"$A"), vec!["x", "abc", "def"]);
        assert_eq!(fields(&mut sh, "$L\"\"$R"), vec!["a", "", "b"]);
        assert_eq!(fields(&mut sh, "$L\"$unset\"$R"), vec!["a", "", "b"]);
        assert_eq!(fields(&mut sh, "$L$R"), vec!["a", "b"]);
        // The mark travels with an operator's word, at its own offset.
        assert_eq!(fields(&mut sh, "$L${unset-\"\"}$R"), vec!["a", "", "b"]);
    }

    /// Every operator over `$@` acts on the JOIN rather than on each positional
    /// as bash does -- every one but the SLICE, asserted beside them because
    /// that contrast is the trap. Only the unquoted `${@%a}` has an ash golden
    /// (`var-op-strip::Remove const suffix is vectorized on $@ array`,
    /// `## N-I dash/ash`); the rest pin this shell, so the model cannot be
    /// "fixed" one operator at a time.
    #[test]
    fn an_operator_over_at_acts_on_the_join_except_the_slice() {
        let mut sh = Shell::new_for_test();
        sh.params = vec!["1a".into(), "2a".into(), "3a".into()];
        // The suffix comes off the JOIN, so only the LAST element loses it.
        assert_eq!(fields(&mut sh, "${@%a}"), vec!["1a", "2a", "3"]);
        assert_eq!(fields(&mut sh, "\"${@%a}\""), vec!["1a 2a 3"]);
        // Unquoted, these agree with bash by accident: neither pattern touches
        // a separator, so the re-split reproduces the same fields.
        assert_eq!(fields(&mut sh, "${@#1}"), vec!["a", "2a", "3a"]);
        assert_eq!(fields(&mut sh, "${@//a/X}"), vec!["1X", "2X", "3X"]);
        // Quoted, the accident ends -- the default included, so what collapses
        // is the join and not the patterns.
        assert_eq!(fields(&mut sh, "\"${@#1}\""), vec!["a 2a 3a"]);
        assert_eq!(fields(&mut sh, "\"${@//a/X}\""), vec!["1X 2X 3X"]);
        assert_eq!(fields(&mut sh, "\"${@:-z}\""), vec!["1a 2a 3a"]);
        // The slice acts on the LIST, so it keeps its fields and agrees with
        // bash exactly where the others diverge.
        assert_eq!(fields(&mut sh, "\"${@:1:2}\""), vec!["1a", "2a"]);
        assert_eq!(fields(&mut sh, "\"${@:1}\""), vec!["1a", "2a", "3a"]);
    }

    /// `$@` with NO positionals is SET-and-empty here, not unset, so `-` does
    /// not substitute and `+` does -- the opposite of bash, and what the corpus
    /// records as `## BUG dash/zsh` in `var-op-test::$@ (empty) and - and +`.
    #[test]
    fn an_empty_at_is_set_rather_than_unset() {
        let mut sh = Shell::new_for_test();
        sh.params = Vec::new();
        assert_eq!(fields(&mut sh, "${@-z}"), Vec::<&str>::new());
        assert_eq!(fields(&mut sh, "${@+z}"), vec!["z"]);
        // The colon forms test emptiness and agree with bash.
        assert_eq!(fields(&mut sh, "${@:-z}"), vec!["z"]);
        assert_eq!(fields(&mut sh, "${@:+z}"), Vec::<&str>::new());
    }

    /// An offset that reaches outside the sequence answers EMPTY and raises no
    /// error -- not even with a length, which an in-range offset would refuse.
    /// Clamping it to the front instead would return a prefix nobody asked for.
    #[test]
    fn an_out_of_range_offset_is_empty_rather_than_clamped() {
        let mut sh = sh_with(&[("v", "abcdef")]);
        assert_eq!(fields(&mut sh, "\"${v: -6}\""), vec!["abcdef"]);
        assert_eq!(fields(&mut sh, "\"${v: -7}\""), vec![""]);
        assert_eq!(fields(&mut sh, "\"${v: -7:3}\""), vec![""]);
        assert_eq!(fields(&mut sh, "\"${v: -7:-1}\""), vec![""]);
        // Past the END short-circuits BEFORE the length is looked at, which is
        // what separates these two: one is empty, the other an error.
        assert_eq!(fields(&mut sh, "\"${v:7:-9}\""), vec![""]);
        assert!(expand_fields(&mut sh, &word("${v:6:-9}")).is_err());
        assert!(expand_fields(&mut sh, &word("${v:2:-9}")).is_err());
    }

    /// A negative offset over the positionals counts back over the list that
    /// carries `$0`, so `${@: -4}` with three of them reaches `$0` itself. And
    /// a negative LENGTH, which is an end index for a string, is simply refused
    /// here -- bash has no end-relative form for the positionals.
    #[test]
    fn a_positional_slice_counts_over_arg0_and_refuses_a_negative_length() {
        let mut sh = Shell::new_for_test();
        sh.arg0 = "SH".into();
        sh.params = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(fields(&mut sh, "${@: -3}"), vec!["a", "b", "c"]);
        assert_eq!(fields(&mut sh, "${@: -4}"), vec!["SH", "a", "b", "c"]);
        assert_eq!(fields(&mut sh, "\"${@: -5}\""), Vec::<String>::new());
        assert!(expand_fields(&mut sh, &word("${@:1:-1}")).is_err());
        assert!(expand_fields(&mut sh, &word("${*:1:-1}")).is_err());
        // But an out-of-range offset still answers empty without looking at it.
        assert_eq!(fields(&mut sh, "\"${@:99:-1}\""), Vec::<String>::new());
    }

    /// A quoted `$*` is ONE field however few elements it joins, where a quoted
    /// `$@` selecting nothing is no field at all. Only `$#` shows the
    /// difference, which is why it needs its own test.
    #[test]
    fn a_quoted_star_slice_is_always_one_field() {
        let mut sh = Shell::new_for_test();
        sh.params = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(fields(&mut sh, "\"${*:9}\""), vec![""]);
        assert_eq!(fields(&mut sh, "\"${*:1:0}\""), vec![""]);
        assert_eq!(fields(&mut sh, "\"${@:9}\""), Vec::<String>::new());
        // Unquoted, an empty join is no field at all.
        assert_eq!(fields(&mut sh, "${*:9}"), Vec::<String>::new());
    }
}
