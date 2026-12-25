//! td-sh syntax tree: words (with their quoting structure preserved) and the
//! command tree the parser builds and the executor walks.
//!
//! A word is a list of segments rather than a flat string because expansion has
//! to know, per character, whether it was quoted (no pathname expansion, no
//! field splitting) and whether it came out of an expansion (field-splitting
//! eligible). Flattening early is exactly what makes naive shells mis-split
//! `$x` or glob a quoted `*`.

use crate::allocation::{Alloc, Reservations};
use td_std::{prelude::*, sync::Arc};

/// Forked shell threads share a finite allowance supplied by the caller.
#[derive(Default)]
pub struct ShellAllowance(pub Option<Arc<Alloc>>);

impl ShellAllowance {
    pub fn share(&self) -> Self {
        Self(self.0.as_ref().map(Arc::clone))
    }
}

impl Reservations for ShellAllowance {
    fn admit_allocation(&self) -> Result<(), crate::allocation::Error> {
        self.0
            .as_deref()
            .map_or(Ok(()), Reservations::admit_allocation)
    }
}

/// A lex/parse error: the message the caller prefixes with `$0: `, and whether
/// the input simply ENDED early -- which the interactive reader answers with a
/// continuation line rather than a diagnostic.
#[derive(Clone, Debug)]
pub struct SynErr {
    pub msg: String,
    /// Private, so the constructors below are the only way to set it.
    incomplete: bool,
    /// A reservation failed while reading. Carried as a flag rather than as
    /// message text so that reporting it allocates nothing; `text` answers
    /// with the static spelling.
    oom: bool,
}

impl SynErr {
    /// The input ran out where more of it was owed. The WHOLE message, since
    /// ash spells this case several ways with no common opening, and a
    /// `SynErr` cannot be passed in: that would keep the flag through a wrap.
    pub fn incomplete(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            incomplete: true,
            oom: false,
        }
    }

    /// Storage for what was being read could not be reserved. `String::new`
    /// does not allocate, so building this one cannot fail the same way.
    pub fn out_of_memory() -> Self {
        Self {
            msg: String::new(),
            incomplete: false,
            oom: true,
        }
    }

    /// The same failure in text whose end is known, which no more input can
    /// change.
    pub fn bounded(self) -> Self {
        Self {
            incomplete: false,
            ..self
        }
    }

    pub fn is_out_of_memory(&self) -> bool {
        self.oom
    }

    pub fn is_incomplete(&self) -> bool {
        self.incomplete
    }

    /// The diagnostic to print: the message, or the static out-of-memory text.
    pub fn text(&self) -> &str {
        if self.oom {
            "out of memory"
        } else {
            &self.msg
        }
    }
}

/// A message alone is a hard error. Wrapping one -- an alias splicing the
/// failure of its own replacement into a diagnostic -- therefore clears the
/// flag, which is what that caller wants: no further input completes an alias.
impl From<String> for SynErr {
    fn from(msg: String) -> Self {
        Self {
            msg,
            incomplete: false,
            oom: false,
        }
    }
}

impl From<&str> for SynErr {
    fn from(msg: &str) -> Self {
        Self {
            msg: msg.to_string(),
            incomplete: false,
            oom: false,
        }
    }
}

impl core::fmt::Display for SynErr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.text())
    }
}

pub type Syn<T> = Result<T, SynErr>;

#[derive(Clone, Debug, Default)]
pub struct Word(pub Vec<Seg>);

impl Word {
    /// The word's text when it is a single unquoted literal — the only shape a
    /// reserved word (`if`, `done`, `{`) or a function name may take.
    pub fn plain(&self) -> Option<&str> {
        match self.0.as_slice() {
            [Seg::Lit(s)] => Some(s.as_str()),
            _ => None,
        }
    }

    /// A here-document delimiter: its literal text plus whether any part of it
    /// was quoted (a quoted delimiter turns off expansion in the body).
    pub fn delimiter(&self) -> Option<(String, bool)> {
        let mut text = String::new();
        let mut quoted = false;
        for seg in &self.0 {
            match seg {
                Seg::Lit(s) => text.push_str(s),
                Seg::Quoted(s) => {
                    quoted = true;
                    text.push_str(s);
                }
                _ => return None,
            }
        }
        Some((text, quoted))
    }
}

#[derive(Clone, Debug)]
pub enum Seg {
    /// Unquoted source text: pathname-expansion metacharacters are live, but it
    /// is not field-split (splitting applies to expansion results only).
    Lit(String),
    /// Text that was inside quotes or escaped: literal everywhere.
    Quoted(String),
    Param(Box<Param>),
    /// `$(...)` / backticks — the raw source, parsed when the word is expanded.
    /// `line` is where that source starts, which `$LINENO` inside it counts on
    /// from; a backtick body is renumbered from 1, as dash renumbers it.
    /// `backtick` is which spelling wrote it, which the parser needs because
    /// the two disagree about a word that can only close a construct; see
    /// `parser::parse_subst_body`.
    Cmd {
        code: String,
        quoted: bool,
        line: u32,
        backtick: bool,
    },
    /// `$((...))` — the inner text is itself a word (it may contain `$x`), so it
    /// is expanded first and then evaluated as an arithmetic expression.
    Arith {
        expr: Word,
        quoted: bool,
    },
    /// `<(...)` / `>(...)` — the raw source. Expanding the word runs it
    /// CONCURRENTLY behind a pipe and leaves the path of this shell's end of
    /// that pipe in its place (`process::dev_fd_path`). `write` is the `>(`
    /// direction, whose command READS what the outer one writes.
    ///
    /// No `quoted` field, unlike `Cmd`: ash reads `<(` in its word scanner and
    /// only outside quotes and outside `${...}` (ash.c:12676), so there is no
    /// quoted spelling of one -- `"<(true)"` and `${v:-<(true)}` are both the
    /// literal text, measured.
    ProcSub {
        code: String,
        write: bool,
        line: u32,
    },
    /// A `${...}` whose body this shell does not serve, as its source text: ash
    /// raises `bad substitution` from its expander, so this fails there too.
    /// Not a `Param` -- `expand_param` would look the name up first.
    BadSub(String),
    /// bash's compound assignment, `name=(w1 w2 …)`: the elements, each still
    /// to be expanded. The lexer makes one only directly after a word that is
    /// exactly `name=` or `name+=`, in a position where bash would assign (see
    /// `lexer::AssignPos`), so it is always a whole assignment value. ash has
    /// no arrays; td-sh carries bash's indexed ones because scripts written
    /// for bash -- an agent harness's shell snapshot among them -- use them.
    Array(Vec<Elem>),
}

/// One element of a compound assignment.
#[derive(Clone, Debug)]
pub enum Elem {
    /// A word, expanded as a command's argument is: split and globbed, each
    /// field its own element at the index after the one before.
    Plain(Word),
    /// `[sub]=value`: the value, expanded as an assignment's is, at the index
    /// the arithmetic `sub` names.
    Keyed { index: Word, value: Word },
}

#[derive(Clone, Debug)]
pub struct Param {
    /// A name, a positional digit string, or one of `@ * # ? - $ !`.
    pub name: String,
    pub op: Option<ParamOp>,
    pub quoted: bool,
    /// `${name[...]}`: which element(s) of an indexed array. `None` is the
    /// plain parameter, which for an array is its element 0, as in bash.
    pub index: Option<Subscript>,
}

/// The subscript of a `${name[...]}`.
#[derive(Clone, Debug)]
pub enum Subscript {
    /// `[@]` or `[*]`: every element, in index order. `star` is `[*]`, which
    /// joins quoted where `[@]` keeps a field per element, as `$*` and `$@` do.
    All { star: bool },
    /// `${!name[@]}` / `${!name[*]}`: the indices that are set, in order.
    Keys { star: bool },
    /// `[expr]`: one element. The expression is arithmetic, like a slice
    /// operand, and a negative value counts back from one past the highest
    /// index that is set.
    At(Word),
}

#[derive(Clone, Debug)]
pub enum ParamOp {
    /// `${#name}`
    Length,
    /// `${name-w}` / `${name:-w}`; `colon` also tests for empty, not just unset.
    Default { word: Word, colon: bool },
    /// `${name=w}` / `${name:=w}`
    Assign { word: Word, colon: bool },
    /// `${name?w}` / `${name:?w}`
    Error { word: Word, colon: bool },
    /// `${name+w}` / `${name:+w}`
    Alt { word: Word, colon: bool },
    /// `${name%pat}` / `${name%%pat}`
    TrimSuffix { pat: Word, longest: bool },
    /// `${name#pat}` / `${name##pat}`
    TrimPrefix { pat: Word, longest: bool },
    /// `${name/pat/repl}` / `${name//pat/repl}`. ash has no bash `#`/`%`
    /// anchors, so a leading `#` or `%` is an ordinary pattern character.
    Replace { pat: Word, repl: Word, all: bool },
    /// `${name:off}` / `${name:off:len}`. Both operands are ARITHMETIC, not
    /// words, so `${v:n+1}` reads `n` as a variable the way `$((n+1))` does.
    Substring { offset: Word, length: Option<Word> },
}

#[derive(Clone, Debug)]
pub enum RedirKind {
    /// `<`
    In,
    /// `>`
    Out,
    /// `>>`
    Append,
    /// `<>`
    ReadWrite,
    /// `>|` — write, overriding `set -C`
    Clobber,
    /// `<&`
    DupIn,
    /// `>&`
    DupOut,
    /// `&>` — the target is a FILE, and on fd 1 stderr follows stdout to it.
    /// NOT a spelling of `>&`: see `plan_redirs`.
    OutBoth,
    /// `<<` / `<<-`; the body is already tab-stripped and, when the delimiter
    /// was unquoted, lexed for expansions.
    Here(Word),
}

#[derive(Clone, Debug)]
pub struct Redir {
    /// The redirected descriptor when written explicitly (`2>`), else the
    /// operator's default.
    pub fd: Option<u32>,
    pub kind: RedirKind,
    /// The target: a filename, or an fd number / `-` for the dup operators.
    /// Unused (and empty) for `Here`.
    pub word: Word,
}

#[derive(Clone, Debug)]
pub struct Assign {
    pub name: String,
    /// `name[expr]=value`: the element's subscript, an arithmetic word.
    pub index: Option<Word>,
    /// `name+=value`: append to the value (or, for `name+=(…)`, after the
    /// highest element) rather than replace it.
    pub append: bool,
    /// The value word. A compound assignment's is exactly one `Seg::Array`.
    pub value: Word,
}

impl Assign {
    /// The elements of a compound assignment, `name=(…)`.
    pub fn elements(&self) -> Option<&[Elem]> {
        match self.value.0.as_slice() {
            [Seg::Array(elems)] => Some(elems),
            _ => None,
        }
    }
}

/// Where the parts of an assignment word lie, found without allocating so the
/// lexer can ask it of every word it scans. The NAME and the operator must be
/// unquoted literal text, as ash's `isassignment` requires of `name=`; a
/// subscript may hold anything, including quotes and expansions, up to the
/// `]` that closes it at bracket depth zero in literal text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssignShape<'a> {
    pub name: &'a str,
    /// The subscript's closing `]`: its segment, and its byte offset in that
    /// segment's literal text. The subscript starts just past the `[` that
    /// follows the name in segment 0.
    pub index_end: Option<(usize, usize)>,
    pub append: bool,
    /// Where the value starts: a segment, and a byte offset into it when that
    /// segment is the literal holding the `=`.
    pub value_seg: usize,
    pub value_byte: usize,
}

/// `name=`, `name+=`, `name[sub]=` and `name[sub]+=` at the start of a word's
/// segments. A slice rather than a `Word` so the lexer can ask it of a word it
/// has not finished building.
pub fn assignment_shape(segs: &[Seg]) -> Option<AssignShape<'_>> {
    let Some(Seg::Lit(first)) = segs.first() else {
        return None;
    };
    let end = first
        .bytes()
        .position(|b| !(b == b'_' || b.is_ascii_alphanumeric()))
        .unwrap_or(first.len());
    let name = first.get(..end)?;
    if !is_name(name) {
        return None;
    }
    let operator = |seg: usize, text: &str, at: usize| -> Option<(bool, usize, usize)> {
        let rest = text.get(at..)?;
        if rest.starts_with('=') {
            Some((false, seg, at + 1))
        } else if rest.starts_with("+=") {
            Some((true, seg, at + 2))
        } else {
            None
        }
    };
    if first.as_bytes().get(end) != Some(&b'[') {
        let (append, value_seg, value_byte) = operator(0, first, end)?;
        return Some(AssignShape {
            name,
            index_end: None,
            append,
            value_seg,
            value_byte,
        });
    }
    let (seg_no, at) = close_subscript(segs, end)?;
    let Some(Seg::Lit(text)) = segs.get(seg_no) else {
        return None;
    };
    let (append, value_seg, value_byte) = operator(seg_no, text, at + 1)?;
    Some(AssignShape {
        name,
        index_end: Some((seg_no, at)),
        append,
        value_seg,
        value_byte,
    })
}

/// The `]` closing the `[` at byte `open` of segment 0, as (segment, byte).
/// Brackets count only in literal text: a quoted or expanded `]` is part of
/// what the brackets hold.
fn close_subscript(segs: &[Seg], open: usize) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    for (seg_no, seg) in segs.iter().enumerate() {
        let Seg::Lit(text) = seg else {
            continue;
        };
        let start = if seg_no == 0 { open } else { 0 };
        for (at, b) in text.bytes().enumerate().skip(start) {
            match b {
                b'[' => depth += 1,
                b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some((seg_no, at));
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Split an owned word at an assignment's boundaries: the subscript runs from
/// byte `index_from` of segment 0 to `index_end`, and the value from
/// `value_at` to the end. A literal can hold the end of one part and the start
/// of the next -- `a[1]=x` is one segment carrying all three -- and any other
/// segment lies wholly inside one part, so it MOVES there: copying an
/// expansion segment would be an allocation with no fallible form.
pub fn split_word(
    allowance: &impl crate::allocation::Reservations,
    w: Word,
    index_from: usize,
    index_end: Option<(usize, usize)>,
    value_at: (usize, usize),
) -> Result<(Option<Word>, Word), crate::allocation::Error> {
    let (value_seg, value_byte) = value_at;
    let mut index: Vec<Seg> = Vec::new();
    let mut value: Vec<Seg> = Vec::new();
    for (n, seg) in w.0.into_iter().enumerate() {
        match seg {
            Seg::Lit(text) => {
                if let Some((end_seg, end_byte)) = index_end {
                    if n <= end_seg {
                        let from = if n == 0 { index_from } else { 0 };
                        let to = if n == end_seg { end_byte } else { text.len() };
                        push_lit(allowance, &mut index, text.get(from..to))?;
                    }
                }
                if n >= value_seg {
                    let from = if n == value_seg { value_byte } else { 0 };
                    push_lit(allowance, &mut value, text.get(from..))?;
                }
            }
            other => {
                let into = match index_end {
                    Some((end_seg, _)) if n < end_seg => &mut index,
                    _ => &mut value,
                };
                crate::allocation::push_in(allowance, into, other)?;
            }
        }
    }
    Ok((index_end.map(|_| Word(index)), Word(value)))
}

/// Append the non-empty part of a split literal.
fn push_lit(
    allowance: &impl crate::allocation::Reservations,
    out: &mut Vec<Seg>,
    text: Option<&str>,
) -> Result<(), crate::allocation::Error> {
    match text {
        Some(t) if !t.is_empty() => {
            let lit = crate::allocation::string_in(allowance, t)?;
            crate::allocation::push_in(allowance, out, Seg::Lit(lit))
        }
        _ => Ok(()),
    }
}

/// Classify one word of a compound assignment: `[sub]=value`, with the
/// brackets and the `=` unquoted, or a plain word.
pub fn element(
    allowance: &impl crate::allocation::Reservations,
    w: Word,
) -> Result<Elem, crate::allocation::Error> {
    let keyed = match w.0.first() {
        Some(Seg::Lit(first)) if first.starts_with('[') => {
            close_subscript(&w.0, 0).filter(|&(seg, at)| match w.0.get(seg) {
                Some(Seg::Lit(text)) => text.as_bytes().get(at + 1) == Some(&b'='),
                _ => false,
            })
        }
        _ => None,
    };
    let Some((seg, at)) = keyed else {
        return Ok(Elem::Plain(w));
    };
    let (index, value) = split_word(allowance, w, 1, Some((seg, at)), (seg, at + 2))?;
    Ok(Elem::Keyed {
        index: index.unwrap_or_default(),
        value,
    })
}

#[derive(Clone, Debug)]
pub struct IfArm {
    pub cond: List,
    pub body: List,
}

#[derive(Clone, Debug)]
pub struct CaseItem {
    pub patterns: Vec<Word>,
    pub body: List,
}

#[derive(Clone, Debug)]
pub enum Cmd {
    Simple {
        assigns: Vec<Assign>,
        words: Vec<Word>,
        redirs: Vec<Redir>,
    },
    /// `( list )` — always its own environment.
    Subshell { body: List, redirs: Vec<Redir> },
    /// `{ list; }` — runs in the current environment.
    Group { body: List, redirs: Vec<Redir> },
    If {
        arms: Vec<IfArm>,
        otherwise: Option<List>,
        redirs: Vec<Redir>,
    },
    For {
        var: String,
        /// `None` for `for x; do` — iterate the positional parameters.
        words: Option<Vec<Word>>,
        body: List,
        redirs: Vec<Redir>,
    },
    Loop {
        until: bool,
        cond: List,
        body: List,
        redirs: Vec<Redir>,
    },
    Case {
        word: Word,
        items: Vec<CaseItem>,
        redirs: Vec<Redir>,
    },
    /// `[[ expr ]]` — the conditional command. Not a builtin: its operands are
    /// neither field-split nor pathname-expanded, and `<`/`>`/`&&` inside it are
    /// comparisons rather than redirections and list operators, so it has to be
    /// syntax. busybox ash provides it under `ASH_BASH_COMPAT`, which td's
    /// defconfig enables, so it is in this shell's model.
    Cond { expr: CondExpr, redirs: Vec<Redir> },
    /// `(( expr ))` — bash's arithmetic command, read only under its name. The
    /// word is what `$(( ))` holds.
    Arith { expr: Word, redirs: Vec<Redir> },
    /// `name() compound` — `Arc` so a call site can hold the body while the
    /// definition is redefined out from under it. `line` is the definition's
    /// own, kept because it is not the body's: dash reports `$LINENO` inside a
    /// function RELATIVE to it (`funcline`, eval.c:996).
    FuncDef {
        /// `None` for a definition nothing can ever name -- a quoted or an
        /// expanded one, which ash files under the word's own text. Parsed
        /// and not registered, which is ash's own unreachable definition
        /// observably. A `/` name is NOT one of these: it is registered, and
        /// `Funcs::get` is what refuses it at the lookup.
        name: Option<String>,
        /// A `Stage` and not a bare `Cmd` because the body is a command node
        /// too, and a compound's OWN line is what its header expands under:
        /// `f() for x in "$LINENO"; do …` is the definition's line in dash,
        /// not the caller's.
        body: Arc<Stage>,
        line: u32,
    },
}

/// The expression inside `[[ ]]`. A tree rather than an argument vector — which
/// is what `test` gets — because the operators bind: `!` tighter than `&&`,
/// `&&` tighter than `||`, and parentheses group. `test` recovers that from a
/// flat argv at run time and has to guess at ambiguities; here the parser knows.
#[derive(Clone, Debug)]
pub enum CondExpr {
    /// A bare word: true when it expands to a non-empty string.
    Word(Word),
    /// `-X word`, the unary operators `test` already serves, plus `-v`.
    Unary {
        op: String,
        arg: Word,
    },
    /// `lhs OP rhs`. The RHS of `==`/`!=`/`=` is a PATTERN, which is why it
    /// stays a `Word` here: its quoting decides, per character, whether a `*`
    /// matches anything or itself.
    Binary {
        op: CondOp,
        lhs: Word,
        rhs: Word,
    },
    Not(Box<CondExpr>),
    And(Box<CondExpr>, Box<CondExpr>),
    Or(Box<CondExpr>, Box<CondExpr>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithCmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CondOp {
    /// `==` and `=`: the right side is a pattern.
    Match,
    /// `!=`: the right side is a pattern.
    NoMatch,
    /// `<` / `>`: string order. NOT numeric -- `[[ 10 < 9 ]]` is true, and the
    /// numeric spellings are the `-lt` family.
    Before,
    After,
    /// `-eq`, `-ne`, `-lt`, `-le`, `-gt`, `-ge`. Both operands are ARITHMETIC
    /// EXPRESSIONS, not integers -- `[[ 1+1 -eq 2 ]]` and, with `x=5`,
    /// `[[ x -eq 5 ]]` are both true, where `test x -eq 5` is an error. That is
    /// why these do not defer to `test` the way the file operators below do.
    Arith(ArithCmp),
    /// `=~`: the right side is a POSIX extended regular expression, SEARCHED
    /// for rather than matched whole, and quoting makes a part of it literal
    /// exactly as it does for `Match` above -- which is why this too keeps a
    /// `Word` rather than a string.
    Regex,
    /// `-ef`, `-nt`, `-ot`: file comparisons, which ARE `test`'s, spelled here
    /// rather than duplicated.
    File(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conn {
    And,
    Or,
}

/// One command of a pipeline, with the input line it starts on. Per COMMAND
/// and not per pipeline because that is where dash keeps it (eval.c:751), and
/// the difference shows the moment a pipeline spans lines: in `true |\n  echo
/// $LINENO` the second stage reports its own line, not the first's.
#[derive(Clone, Debug)]
pub struct Stage {
    pub line: u32,
    pub cmd: Cmd,
}

/// How bash's `time` reports: its own three lines, or `-p`'s POSIX ones.
/// Ordered so that among repeated `time`s one `-p` decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TimeFormat {
    Bash,
    Posix,
}

/// Where a command stands in its source, in characters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug)]
pub struct Pipeline {
    pub span: Span,
    pub bang: bool,
    /// Only a source read as bash's sets this.
    pub time: Option<TimeFormat>,
    pub cmds: Vec<Stage>,
}

#[derive(Clone, Debug)]
pub struct AndOr {
    pub span: Span,
    pub first: Pipeline,
    pub rest: Vec<(Conn, Pipeline)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sep {
    Seq,
    Bg,
}

#[derive(Clone, Debug, Default)]
pub struct List {
    pub items: Vec<(AndOr, Sep)>,
}

/// True for a portable variable/function name: `[A-Za-z_][A-Za-z0-9_]*`.
pub fn is_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Split a word at the `name=` its RAW text begins with. ash decides this on the
/// unexpanded text (`isassignment`, ash.c:6180), so a quote anywhere in the
/// prefix disqualifies it -- `export "n"=$x` and `export n"="$x` are ordinary
/// words that field-split, and only a bare `Lit` can carry the name.
pub fn assignment_prefix(w: &Word) -> Option<(&str, &str)> {
    let Some(Seg::Lit(first)) = w.0.first() else {
        return None;
    };
    let eq = first.bytes().position(|b| b == b'=')?;
    let name = first.get(..eq)?;
    if !is_name(name) {
        return None;
    }
    Some((first.get(..=eq)?, first.get(eq + 1..)?))
}

/// The builtins whose assignment-form operands are expanded as assignments:
/// ash's `BUILTIN_ASSIGN` table entries (ash.c:10160), the only ones for which
/// `pseudovarflag` is set.
pub fn is_assignment_builtin(word: &str) -> bool {
    use builtin::Builtin::{Alias, Export, Local, Readonly};
    matches!(
        builtin::lookup(word),
        Some(Export | Readonly | Local | Alias)
    )
}

/// The parts of a `name=(…)` or `name+=(…)` word.
pub fn compound_operand(w: &Word) -> Option<(&str, bool, &[Elem])> {
    let shape = assignment_shape(&w.0)?;
    match w.0.as_slice() {
        [Seg::Lit(head), Seg::Array(elems)]
            if shape.index_end.is_none() && shape.value_byte == head.len() =>
        {
            Some((shape.name, shape.append, elems))
        }
        _ => None,
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum CommandField {
    Operand,
    Next,
    EndOptions,
    Builtin,
}

pub fn command_field(field: &str) -> CommandField {
    match field.as_bytes().split_first() {
        Some((b'-', b"-")) => CommandField::EndOptions,
        Some((b'-', opts)) if !opts.is_empty() => {
            if opts.iter().all(|&c| c == b'p') {
                CommandField::Next
            } else {
                CommandField::Builtin
            }
        }
        _ => CommandField::Operand,
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Operands {
    pub protect: bool,
    pub compound: bool,
    pub local: bool,
}

/// Follow nested command wrappers one expanded field at a time. Only
/// the original head can resolve to a shell function (ash DO_NOFUNC).
#[derive(Default)]
pub enum CommandScan {
    #[default]
    Head,
    Options,
    Wrapped,
}

impl CommandScan {
    pub fn field(&mut self, field: &str, function: impl FnOnce() -> bool) -> Option<Operands> {
        match self {
            Self::Head if function() => return Some(Operands::default()),
            Self::Options => match command_field(field) {
                CommandField::EndOptions => {
                    *self = Self::Wrapped;
                    return None;
                }
                CommandField::Next => return None,
                CommandField::Builtin => return Some(Operands::default()),
                CommandField::Operand => {}
            },
            _ => {}
        }
        if field == "command" {
            *self = Self::Options;
            return None;
        }
        Some(Operands {
            protect: is_assignment_builtin(field),
            compound: matches!(field, "local" | "export" | "readonly"),
            local: field == "local",
        })
    }
}

/// Split a literal into (substituted home, remainder). `~` and `~/...` only:
/// `~user` needs the passwd database, which `std` does not expose, so it is left
/// as written — which is also what POSIX says to do for an unknown user.
pub fn tilde_split<'a>(home: Option<&'a str>, s: &'a str) -> (&'a str, &'a str) {
    let Some(rest) = s.strip_prefix('~') else {
        return ("", s);
    };
    if !(rest.is_empty() || rest.starts_with('/')) {
        return ("", s);
    }
    match home {
        Some(home) => (home, rest),
        None => ("", s),
    }
}

/// Borrow untouched segments. Only leading literals and colon-separated
/// components can expose an assignment tilde.
pub fn assignment_segments<'a>(
    a: &impl Reservations,
    home: Option<&str>,
    tail: &str,
    rest: &'a [Seg],
    segs: &mut Vec<td_std::borrow::Cow<'a, Seg>>,
) -> Result<(), crate::allocation::Error> {
    use td_std::borrow::Cow;
    let literal = |text: &str, start| {
        let mut out = String::new();
        assignment_literal(a, home, text, start, &mut out)?;
        Ok::<_, crate::allocation::Error>(Cow::Owned(Seg::Lit(out)))
    };
    let before = segs.len();
    let result = (|| {
        if !tail.is_empty() {
            crate::allocation::push_in(a, segs, literal(tail, true)?)?;
        }
        for seg in rest {
            let item = match seg {
                Seg::Lit(s) if segs.len() == before || s.contains(':') => {
                    literal(s, segs.len() == before)?
                }
                other => Cow::Borrowed(other),
            };
            crate::allocation::push_in(a, segs, item)?;
        }

        Ok(())
    })();
    if result.is_err() {
        segs.truncate(before);
    }
    result
}

pub fn assignment_literal(
    a: &impl Reservations,
    home: Option<&str>,
    s: &str,
    at_start: bool,
    out: &mut String,
) -> Result<(), crate::allocation::Error> {
    let before = out.len();
    let result = (|| {
        for (i, part) in s.split(':').enumerate() {
            if i != 0 {
                crate::allocation::push_str_in(a, out, ":")?;
            }
            let (prefix, rest) = if i == 0 && !at_start {
                ("", part)
            } else {
                tilde_split(home, part)
            };
            crate::allocation::push_str_in(a, out, prefix)?;
            crate::allocation::push_str_in(a, out, rest)?;
        }
        Ok(())
    })();
    if result.is_err() {
        out.truncate(before);
    }
    result
}

pub const STDOUT: u32 = 1;
/// The largest descriptor number a `>&n` target may name. ash parses the digits
/// with `bb_strtou` into an `int` and refuses a negative result (ash.c:12017), so
/// the boundary is `INT_MAX` and not the width of whatever td-sh parses into --
/// measured: `>&2147483647` is a dup that fails, `>&2147483648` is fatal.
const MAX_FD: u32 = i32::MAX as u32;

fn default_fd(r: &Redir) -> u32 {
    if let Some(fd) = r.fd {
        return fd;
    }
    match &r.kind {
        RedirKind::In | RedirKind::DupIn | RedirKind::Here(_) | RedirKind::ReadWrite => 0,
        _ => 1,
    }
}

/// One redirection with everything decided that can be decided before any
/// descriptor moves — ash's `expredir` product (ash.c:9621), which settles the
/// WHOLE list and only then lets `redirect` open anything.
///
/// A here-document is deliberately not part of it: `expredir`'s switch has no
/// `NHERE`/`NXHERE` arm, so the body expands at `openhere` time and keeps its
/// place among the opens.
pub enum Plan<'a> {
    Here(&'a Word),
    Read(String),
    /// `>`, which `set -C` protects -- as it does `BothFile`, the other kind
    /// that truncates.
    Write(String),
    /// `>|`, the spelling that overrides it.
    Clobber(String),
    Append(String),
    ReadWrite(String),
    /// `>&-`
    Close,
    /// `n>&n`
    Same,
    /// `>&n`. Whether `n` is OPEN is not asked here: a failed dup is
    /// `redirect`-time in ash, which is why `: >victim 2>&7` truncates there too.
    From(u32),
    /// `>&word` on fd 1: the target is a FILE and both streams go to it.
    BothFile(String),
}

pub enum PlanError<E> {
    Expansion(E),
    BadNumber,
    Ambiguous(String),
}

/// Expand targets once, leaving here-document evaluation to the open phase.
pub fn plan_redirection<E>(
    r: &Redir,
    expand: impl FnOnce() -> Result<String, E>,
) -> Result<(u32, Plan<'_>), PlanError<E>> {
    let dest = default_fd(r);
    let plan = match &r.kind {
        RedirKind::Here(body) => Plan::Here(body),
        RedirKind::DupIn | RedirKind::DupOut => {
            let target = expand().map_err(PlanError::Expansion)?;
            // `>&-` closes only spelled BARE. ash tests the lone dash in the
            // PARSER, on the unexpanded word (`LONE_DASH`, ash.c:12012), and
            // a word needing expansion never reaches that test -- so `>&'-'`
            // and `>&$dash` are ordinary non-digit targets, a file on fd 1
            // and an error anywhere else. `plain` is that same "one unquoted
            // literal".
            let closes = r.word.plain() == Some("-");
            classify_dup(dest, target, closes)?
        }
        // `&>file` is NOT `>&file`, and the difference is the fd. ash
        // lexes `&>` straight to NTO2 (ash.c:12815) and reapplies the digit
        // prefix, so `2&>f` is NTO2 on fd 2; `>&file` is NTOFD promoted to
        // NTO2 at `expredir`, and it is that promotion that raises for a
        // prefix other than 1 (ash.c:9663). Whether stderr follows is then
        // the DESTINATION's question at redirect time (ash.c:5893), so on
        // any other fd this is an ordinary truncating write -- measured:
        // `2&>out` puts stderr alone in the file where `2>&out` is fatal.
        RedirKind::OutBoth => {
            let target = expand().map_err(PlanError::Expansion)?;
            if dest == STDOUT {
                Plan::BothFile(target)
            } else {
                Plan::Write(target)
            }
        }
        RedirKind::In => Plan::Read(expand().map_err(PlanError::Expansion)?),
        RedirKind::Out => Plan::Write(expand().map_err(PlanError::Expansion)?),
        RedirKind::Clobber => Plan::Clobber(expand().map_err(PlanError::Expansion)?),
        RedirKind::Append => Plan::Append(expand().map_err(PlanError::Expansion)?),
        RedirKind::ReadWrite => Plan::ReadWrite(expand().map_err(PlanError::Expansion)?),
    };

    Ok((dest, plan))
}

/// `>&2`, `<&0`, `>&-` (close), for the redirection whose own descriptor is
/// `dest`. A numeric target dups that descriptor; a BARE `-` closes, which is
/// `closes` -- the caller decides it from the unexpanded word. Both fatal
/// spellings are raised HERE, in phase 1, which is where ash raises them.
fn classify_dup<E>(dest: u32, target: String, closes: bool) -> Result<Plan<'static>, PlanError<E>> {
    if closes {
        return Ok(Plan::Close);
    }
    // ash classifies on ALL-DIGITS FIRST (`isdigit_str`, ash.c:560) and only then
    // asks what the digits mean, so a digit string is a descriptor spelling
    // whatever its length: one too large to BE a descriptor is fatal rather than
    // a filename, and the empty string satisfies that predicate too and takes the
    // same arm. Digits also exclude the leading `+` that `u32::from_str` accepts,
    // which the self-dup below would turn from a wrong descriptor into a SILENT
    // one: `3>&+3` would read as `3>&3` and succeed on a closed fd 3.
    if target.bytes().all(|b| b.is_ascii_digit()) {
        let Some(n) = target.parse::<u32>().ok().filter(|n| *n <= MAX_FD) else {
            return Err(PlanError::BadNumber);
        };
        return Ok(if n == dest { Plan::Same } else { Plan::From(n) });
    }
    // Not a descriptor. On fd 1 that is not an error but busybox ash's
    // `BASH_REDIR_OUTPUT`, which td's defconfig enables for the same reason
    // `[[` is available: the word names a FILE, and both stdout and stderr
    // are pointed at it -- bash's `&>` under another spelling. The gate is
    // the DESTINATION and not the direction, measured: `1<&f` does exactly
    // what `1>&f` does, while `0<&f`, `<&f` and `2>&f` are all errors.
    //
    // It truncates, so `set -C` guards it as it guards `>` -- in `open_planned`,
    // since that is an open. There is no `>|` spelling of this operator to
    // override with, so the check there is unconditional.
    if dest == STDOUT {
        return Ok(Plan::BothFile(target));
    }
    // Not a descriptor and not on fd 1, so there is nothing it can name: ash
    // raises this from `expredir`, before `redirectsafe` and before any
    // redirection is applied, so it is fatal rather than a status.
    Err(PlanError::Ambiguous(target))
}

/// Command classification shared by expansion, execution and completion.
pub mod builtin {
    #[derive(Clone, Copy, Debug)]
    pub enum Builtin {
        Colon,
        True,
        Ulimit,
        Umask,
        False,
        Echo,
        Printf,
        Exit,
        Return,
        Break,
        Continue,
        Shift,
        Set,
        Unset,
        Export,
        Readonly,
        Read,
        Getopts,
        Test,
        Eval,
        Cd,
        Pwd,
        Dot,
        Times,
        Command,
        Wait,
        Alias,
        Unalias,
        Jobs,
        Fg,
        Bg,
        Exec,
        Trap,
        Local,
        Type,
        /// bash's `builtin`. Not in `names!`: only a shell invoked as
        /// `bash` has it, so the executor resolves it.
        Direct,
    }

    // Generate both consumers from the same spellings. The original
    // argv still distinguishes test from [ and source from dot.
    macro_rules! names {
        ($($name:literal => $kind:ident,)*) => {
            pub const NAMES: &[&str] = &[$($name,)*];
            pub fn lookup(name: &str) -> Option<Builtin> {
                match name {
                    $($name => Some(Builtin::$kind),)*
                    _ => None,
                }
            }
        }
    }
    names! {
        ":" => Colon,
        "[" => Test,
        "." => Dot,
        "alias" => Alias,
        "bg" => Bg,
        "break" => Break,
        "cd" => Cd,
        "command" => Command,
        "continue" => Continue,
        "echo" => Echo,
        "eval" => Eval,
        "exec" => Exec,
        "exit" => Exit,
        "export" => Export,
        "false" => False,
        "fg" => Fg,
        "getopts" => Getopts,
        "jobs" => Jobs,
        "local" => Local,
        "printf" => Printf,
        "pwd" => Pwd,
        "read" => Read,
        "readonly" => Readonly,
        "return" => Return,
        "set" => Set,
        "shift" => Shift,
        "source" => Dot,
        "test" => Test,
        "times" => Times,
        "trap" => Trap,
        "true" => True,
        "type" => Type,
        "ulimit" => Ulimit,
        "umask" => Umask,
        "unalias" => Unalias,
        "unset" => Unset,
        "wait" => Wait,
    }

    /// POSIX "special built-in" (2.14): a variable assignment prefixed on one persists
    /// in the current environment, and (outside interactive use) an error aborts the
    /// script. Regular builtins get transient prefix assignments instead.
    pub fn is_special(bi: Builtin) -> bool {
        matches!(
            bi,
            Builtin::Colon
                | Builtin::Dot
                | Builtin::Break
                | Builtin::Exec
                | Builtin::Continue
                | Builtin::Eval
                | Builtin::Exit
                | Builtin::Export
                | Builtin::Readonly
                | Builtin::Return
                | Builtin::Set
                | Builtin::Shift
                | Builtin::Times
                | Builtin::Trap
                | Builtin::Unset
        )
    }

    /// ash's `spclbltin` (`IS_BUILTIN_SPECIAL`, ash.c:10419): the POSIX list above
    /// plus `local`. ash decides two things from that one value -- whether a
    /// redirection error is fatal (10484) and whether the prefix assignments get a
    /// local frame (10420) -- so both call sites read it here rather than each
    /// restating the exception.
    pub fn is_ash_special(bi: Builtin) -> bool {
        is_special(bi) || matches!(bi, Builtin::Local)
    }

    /// Whether this command WORD is in ash's `spclbltin` set: the POSIX list above,
    /// plus `local`, ash's own addition -- which is what keeps a top-level `local` an
    /// error rather than a frame that authorises itself.
    ///
    /// A plain lookup with nothing named by hand: every word ash marks special
    /// resolves to a `Builtin` here, `times` and `source` last. A hand-named arm
    /// would be a second source of truth able to keep a word special after its
    /// `is_special` entry went, which is why there is none.
    ///
    /// One bit in ash (`name[0] & 1`, ash.c:8205), of whose three consequences this
    /// answers two: it blocks the local-var frame `evalcommand` pushes, and it is
    /// what `type` reports as "special". The third -- a redirection failure being
    /// FATAL rather than a skipped command -- is decided on the `Builtin` itself,
    /// which every special word now has.
    pub fn is_ash_special_word(word: &str) -> bool {
        lookup(word).is_some_and(is_ash_special)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn completion_and_execution_share_the_special_spellings() {
            for (i, name) in NAMES.iter().enumerate() {
                assert!(lookup(name).is_some());
                assert!(!NAMES.iter().take(i).any(|n| n == name));
            }
            for name in ["source", ".", "times", ":"] {
                assert!(is_ash_special_word(name));
            }
            for name in ["test", "["] {
                assert!(matches!(lookup(name), Some(Builtin::Test)));
                assert!(!is_ash_special_word(name));
            }
            assert!(is_ash_special_word("local"));
            assert!(!is_special(Builtin::Local));
            assert!(!is_ash_special_word("command"));
            assert!(lookup("Test").is_none());
        }
    }
}

#[cfg(test)]
mod operand_tests {
    use super::*;
    #[test]
    fn assignment_tildes_respect_segment_boundaries() -> Result<(), crate::allocation::Error> {
        let rest = [Seg::Quoted("~".into()), Seg::Lit("~:~/bin".into())];
        let a = Alloc::UNLIMITED;
        let mut segs = Vec::new();
        assignment_segments(&a, Some("/home"), "~", &rest, &mut segs)?;
        assert!(matches!(segs.first().map(|s|s.as_ref()),Some(Seg::Lit(s)) if s=="/home"));
        assert!(matches!(
            segs.get(1),
            Some(td_std::borrow::Cow::Borrowed(Seg::Quoted(_)))
        ));
        assert!(matches!(segs.last().map(|s|s.as_ref()),Some(Seg::Lit(s)) if s=="~:/home/bin"));
        segs.reserve(3);
        assert!(assignment_segments(&Alloc::new(0), None, "", &rest, &mut segs).is_err());
        assert_eq!(segs.len(), 3);
        assert!(matches!(segs.last().map(|s|s.as_ref()),Some(Seg::Lit(s)) if s=="~:/home/bin"));
        Ok(())
    }
    #[test]
    fn wrapped_declarations_cross_option_and_field_boundaries() {
        let mut scan = CommandScan::default();
        assert_eq!(scan.field("command", || false), None);
        for field in ["-pp", "command", "--"] {
            assert_eq!(scan.field(field, || true), None);
        }
        assert_eq!(
            scan.field("local", || true),
            Some(Operands {
                protect: true,
                compound: true,
                local: true
            })
        );
        assert_eq!(
            CommandScan::default().field("command", || true),
            Some(Operands::default())
        );
        assert_eq!(
            CommandScan::Options.field("-v", || false),
            Some(Operands::default())
        );
    }
    #[test]
    fn redirections_distinguish_literals_and_expanded_targets() {
        let mut r = Redir {
            fd: None,
            kind: RedirKind::DupOut,
            word: Word(vec![Seg::Quoted("-".into())]),
        };
        let plan = |r: &Redir, target: &str| {
            matches!(
                plan_redirection(r, || Ok::<_, ()>(target.into())),
                Ok((1, Plan::BothFile(_)))
            )
        };
        assert!(plan(&r, "-"));
        assert!(plan(&r, "+1"));
        assert!(matches!(
            plan_redirection(&r, || Ok::<_, ()>("2147483648".into())),
            Err(PlanError::BadNumber)
        ));
        r.word = Word(vec![Seg::Lit("-".into())]);
        assert!(matches!(
            plan_redirection(&r, || Ok::<_, ()>("-".into())),
            Ok((1, Plan::Close))
        ));
        r.kind = RedirKind::Here(Word(vec![]));
        assert!(matches!(
            plan_redirection(&r, || Err(())),
            Ok((0, Plan::Here(_)))
        ));
    }
    #[test]
    fn only_bare_names_and_command_path_flags_are_special() {
        let plain = Word(vec![Seg::Lit("x=y=z".into())]);
        assert_eq!(assignment_prefix(&plain), Some(("x=", "y=z")));
        assert_eq!(
            assignment_prefix(&Word(vec![Seg::Quoted("x=".into())])),
            None
        );
        assert_eq!(command_field("-"), CommandField::Operand);
        assert_eq!(command_field("-pp"), CommandField::Next);
        assert_eq!(command_field("--"), CommandField::EndOptions);
        assert_eq!(command_field("-pv"), CommandField::Builtin);
    }
}
