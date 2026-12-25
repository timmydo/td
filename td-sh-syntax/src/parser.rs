//! Recursive-descent parser for the POSIX shell grammar over the lexer's token
//! stream.
//!
//! Reserved words are resolved here rather than in the lexer because they are
//! positional: `done` ends a loop only where a command could start, and is an
//! ordinary argument in `echo done`. Alias substitution is here for the same
//! reason -- only the grammar knows which positions can start a command word --
//! and happens at the token fetch, as dash's does.

use crate::ast::ShellAllowance;
use td_std::prelude::*;
use td_std::sync::Arc;

use crate::ast::{
    is_name, AndOr, ArithCmp, Assign, CaseItem, Cmd, CondExpr, CondOp, Conn, IfArm, List, Pipeline,
    Redir, RedirKind, Seg, Sep, Span, Stage, Syn, SynErr, TimeFormat, Word,
};
use crate::lexer::{tokenize, Op, Placed, Scan, Tok};

/// Alias name -> replacement text. Ordered so `alias` lists deterministically.
pub type Aliases = td_std::collections::BTreeMap<String, String>;

/// Parse with no aliases in force. Every runtime path carries a table, so this
/// is the grammar tests' entry point.
#[cfg(test)]
fn parse(src: &str) -> Syn<List> {
    parse_aliased_at(&ShellAllowance::default(), src, &Aliases::new(), 1)
}

/// Parse a complete test input using one alias table and line offset.
#[cfg(test)]
pub fn parse_aliased_at(
    allowance: &ShellAllowance,
    src: &str,
    aliases: &Aliases,
    line: u32,
) -> Syn<List> {
    drain(Units::at(allowance, src, line, false), aliases)
}

/// The same for a command-substitution BODY. `backtick` is which spelling wrote
/// it, which decides what a word that can only CLOSE a construct means there.
///
/// ash reads all three spellings with ONE parser (`parsebackq`, ash.c:13132),
/// which calls `list(2)`: its `tokendlist` check ENDS the list at such a word
/// rather than refusing it. What differs is what the caller then does with the
/// word the list stopped on. An old-style `` `…` `` clears `tokpushback` and
/// drops it -- silently, with status 0, along with the rest of the body -- so
/// `` echo `echo A; fi; echo B` `` prints `A`. `$( )` and `<( )`/`>( )` instead
/// demand a `)` and raise on anything else, so the same body is a syntax error
/// naming the word.
///
/// Ending is narrower than the refusal it replaces, not a carve-out from it:
/// `list(2)` is consulted only where a list ITEM may start, so a closer after
/// `&&`, `||`, `|` or `!`, or inside a nested `( )`, `{ }`, `if` or loop, is a
/// syntax error in a backtick body too, and `while` is why -- a closer read as
/// a command name in a loop body never terminates.
///
/// Refusing at the word rather than ending and then demanding `)` reaches the
/// same status and names the same token; only ash's `(expecting ")")` suffix is
/// missing. This shell does build that suffix -- `{ echo A; )` names `"}"` here
/// exactly as ash does -- but not at THIS refusal, which reports the word where
/// ash reports the terminator its caller wanted.
///
/// WHEN it refuses also differs, and that is not this rule's doing: a body is
/// parsed where it is EXPANDED, not where it is read, so a refusal lands after
/// earlier commands have run and never lands at all in a branch not taken. ash
/// parses the whole script first and refuses before running any of it. The same
/// lateness lets an alias defined earlier in the same parse unit reach a body
/// that ash reads with no alias in force. Both belong to deferred body parsing,
/// which is its own increment. All rows measured against busybox ash 1.37.0.
pub fn parse_subst_body(
    allowance: &ShellAllowance,
    src: &str,
    aliases: &Aliases,
    line: u32,
    backtick: bool,
    bash: bool,
) -> Syn<List> {
    let mut units = Units::at(allowance, src, line, bash);
    units.end_at_closer = backtick;
    drain(units, aliases)
}

/// Read a prompt unit directly from the editor. A continuation resumes the
/// same parser. A blank line finishes immediately and returns to PS1.
pub fn prompt_unit(
    allowance: &ShellAllowance,
    aliases: &Aliases,
    line: u32,
    bash: bool,
    source: &mut dyn FnMut() -> More,
) -> Syn<List> {
    let mut units = Units::over(Scan::new_at(allowance, "", line, bash), Some(source));
    let mut list = List { items: Vec::new() };
    // Read the first editor submission. It may contain several pasted lines.
    let _ = units.peek();
    loop {
        while matches!(
            units.toks.get(units.pos).map(|p| &p.tok),
            Some(Tok::Newline)
        ) {
            units.bump();
        }
        if units.pos >= units.toks.len() {
            return units.pending.take().map_or(Ok(list), Err);
        }
        match units.next_unit(aliases) {
            Some(unit) => {
                let unit = unit?;
                if list.items.is_empty() {
                    list = unit;
                } else {
                    crate::allocation::reserve_vec(allowance, &mut list.items, unit.items.len())
                        .map_err(|_| SynErr::out_of_memory())?;
                    for item in unit.items {
                        crate::allocation::push_in(allowance, &mut list.items, item)
                            .map_err(|_| SynErr::out_of_memory())?;
                    }
                }
            }
            None => break,
        }
    }
    Ok(list)
}

fn drain(mut units: Units<'_>, aliases: &Aliases) -> Syn<List> {
    let mut items = Vec::new();
    while let Some(unit) = units.next_unit(aliases) {
        items.extend(unit?.items);
    }
    Ok(List { items })
}

/// Bound on command-nesting depth. Every nested compound (`( … )`, `{ … }`, `if`,
/// loops, `case`, a function body) re-enters `parse_command`, so guarding that one
/// node bounds the recursive-descent stack: pathological input like `((((…))))`
/// errors as a syntax error instead of overflowing the stack and aborting. Real
/// scripts nest a handful deep; this only fires far past any legitimate program.
const MAX_PARSE_DEPTH: u32 = 256;

/// Bound on substitutions per parse unit -- a unit being a whole compound command,
/// however long. The in-use guard already stops an alias re-entering itself, but a
/// chain of aliases that each name several others still expands exponentially.
const MAX_ALIAS_EXPANSIONS: u32 = 4096;

/// The `-X` operators `[[ ]]` takes one operand for: `test`'s roster, plus the
/// three it does not serve. `v` (is this NAME set) has no `test` spelling; `o`
/// (is this shell option on) reads what `set -o` writes; and `a` is file-exists
/// here where in `test` it is the binary AND operator -- inside `[[ ]]` the
/// connective is `&&`, so the letter is free and bash gives it `-e`'s meaning.
/// `G`/`N`/`O` are deliberately absent: they are missing from this shell's
/// `test` too, and adding them belongs there, where both constructs get them.
fn is_cond_unary(w: &str) -> bool {
    matches!(w.strip_prefix('-'), Some(u) if u.len() == 1 && "znefdrwxshLtbcpSugkvoa".contains(u))
}

/// Reserved words that can only CLOSE or continue a construct. Reaching a
/// command position means the construct they belong to is not open, which ash
/// refuses rather than running: `while :; do fi; done` is a syntax error there
/// and an ENDLESS `fi: not found` without this. `case`/`if`/`for`/`while`/
/// `until`/`{` are absent because each does start one.
const CANNOT_START_COMMAND: &[&str] = &[
    "then", "else", "elif", "fi", "do", "done", "esac", "in", "}",
];

/// ash's `tokendlist` (ash.c:8643) restricted to its reserved WORDS: the ones
/// that END a list where a list item may start, rather than being refused
/// there. `in` is the one word on the list above that is absent here -- it
/// cannot start a command either, but it does not end a list, so
/// `` echo `echo A; in` `` is a syntax error in ash where `` echo `echo A; fi` ``
/// is not (both measured). `tokendlist`'s non-word members are handled by
/// `at_backtick_end` directly (`)`, `;;`) or by `at_eof` (a closing backtick,
/// end of file).
const ENDS_A_LIST: &[&str] = &["then", "else", "elif", "fi", "do", "done", "esac", "}"];

/// What ash takes as the body of a `function NAME` written WITHOUT parentheses
/// (ash.c:12132). `[[` is on it because this build has BASH_TEST2; a word, a
/// `!`, a redirection or a nested definition is a syntax error there rather
/// than a body.
const FUNCTION_BODY_OPENS: &[&str] = &["{", "if", "case", "until", "while", "for", "[["];

/// Reserved words. dash resolves these BEFORE aliases, so `alias if=…` never fires
/// where a keyword is recognized.
pub fn is_reserved(w: &str) -> bool {
    matches!(
        w,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "while"
            | "until"
            | "for"
            | "in"
            | "{"
            | "}"
            | "!"
            | "function"
    )
}

/// What the grammar says about the next token, in dash's terms: whether an alias
/// is looked up there at all (CHKALIAS), and whether a reserved word wins (CHKKWD).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Chk {
    /// A command word may start here.
    Command,
    /// The assignment prefix of a simple command, where an alias still expands but
    /// a reserved word is an ordinary word.
    Word,
    /// Nowhere a command starts. Only a blank-terminated replacement reaches here.
    None,
}

/// A replacement spliced into the token stream, live until the parse passes its
/// end: dash's ALIASINUSE, plus the trailing blank it checks when popping one.
struct Region {
    name: String,
    end: usize,
    blank: bool,
}

/// One source's tokens, handed out a parse unit at a time -- dash's `list(1)`:
/// and-or lists up to the first newline the grammar does not consume. Running each
/// unit before the next is parsed is what makes an `alias` visible to the next line
/// but not to the rest of its own, and it costs one lexing pass, not one per line.
pub struct Units<'input> {
    toks: Vec<Placed>,
    /// The scan this source's tokens come from, kept alive because it OWNS the
    /// here-document bodies: an id is minted (and a placeholder pushed) when
    /// `<<` is scanned, and the body is written into that slot later.
    scan: Scan,
    /// What stopped the lexer, raised only once a parse needs the text there.
    pending: Option<SynErr>,
    /// Set when a fetch ran off the end of the tokens, which is how `pending`
    /// becomes this unit's error rather than a bare end-of-file one.
    hit_end: bool,
    pos: usize,
    depth: u32,
    budget: u32,
    /// The table this unit is parsed under, copied because the caller runs each
    /// unit -- with `&mut Shell` -- before asking for the next.
    aliases: Aliases,
    active: Vec<Region>,
    /// Index of the token a blank-terminated replacement made a candidate.
    force_at: Option<usize>,
    /// Where more input comes from, for a script arriving a line at a time.
    /// `None` is a whole-string source, which is sealed from the start.
    source: Option<&'input mut dyn FnMut() -> More>,
    /// A source that FAILED rather than ended. Kept rather than raised, because
    /// the units already parsed have run and the driver reports it after them.
    source_error: Option<String>,
    /// Set once the scan has yielded its `Eof` or its error. Without it a fetch
    /// past the end would pull again and append a SECOND `Eof` every time.
    spent: bool,
    /// Whether a word that can only CLOSE a construct ENDS the list where a
    /// list item may start, rather than being refused. On for a backtick body
    /// only; see `parse_subst_body`.
    end_at_closer: bool,
}

/// What a streaming source hands back. `Eof` and `Failed` are distinct because a
/// script whose input broke did not end, and must not be run as though it had.
pub enum More {
    Line(String),
    Eof,
    Failed(String),
}

impl<'input> Units<'input> {
    pub fn new(allowance: &ShellAllowance, src: &str, bash: bool) -> Self {
        Units::at(allowance, src, 1, bash)
    }

    /// A whole-string source whose first line is numbered `line`.
    pub fn at(allowance: &ShellAllowance, src: &str, line: u32, bash: bool) -> Self {
        let mut scan = Scan::new_at(allowance, src, line, bash);
        scan.seal();
        Units::over(scan, None)
    }

    /// A source read a line at a time, parsed ONCE however many lines a unit
    /// spans: running off the end of the tokens asks `source` for another line
    /// and resumes, rather than re-lexing and re-parsing everything before it.
    pub fn streaming(
        allowance: &ShellAllowance,
        bash: bool,
        source: &'input mut dyn FnMut() -> More,
    ) -> Self {
        Units::over(Scan::new(allowance, "", bash), Some(source))
    }

    /// Nothing is pulled here. Every token this parse sees arrives through
    /// `ensure`, so that the scan is asked exactly once for its end: a second
    /// ask after an error returns a fresh `Eof` -- the scanner having consumed
    /// the input the error was found in -- and that `Eof` would mask `hit_end`,
    /// leaving the lexer's error unreported and its half-read command run.
    fn over(scan: Scan, source: Option<&'input mut dyn FnMut() -> More>) -> Self {
        Units {
            toks: Vec::new(),
            scan,
            pending: None,
            hit_end: false,
            end_at_closer: false,
            pos: 0,
            depth: 0,
            budget: 0,
            aliases: Aliases::new(),
            active: Vec::new(),
            force_at: None,
            source,
            source_error: None,
            spent: false,
        }
    }

    /// The input failure that ended the source, if it was a failure.
    pub fn source_error(&mut self) -> Option<String> {
        self.source_error.take()
    }

    /// Buffer tokens through index `upto`, reading more input while the scan
    /// says the text so far stops inside a construct. The parser looks ahead at
    /// most one token, so holding this through `pos + 1` is what lets every
    /// `&self` peek keep handing out a borrow into `toks`.
    fn ensure(&mut self, upto: usize) {
        while !self.spent && self.toks.len() <= upto {
            let chunk = self.scan.pull();
            self.toks.extend(chunk.toks);
            if let Some(e) = chunk.error {
                self.pending = Some(e);
                self.spent = true;
                return;
            }
            if !chunk.incomplete {
                self.spent = true;
                return;
            }
            // The pull may already have answered the fetch; asking the source
            // anyway would take a line THIS unit does not need, which on a
            // shared stdin is a line the commands in it were owed.
            if self.toks.len() > upto {
                return;
            }
            let Some(source) = self.source.as_mut() else {
                self.spent = true;
                return;
            };
            match source() {
                More::Line(text) => self.scan.feed(&text),
                More::Eof => self.scan.seal(),
                More::Failed(e) => {
                    self.source_error = Some(e);
                    self.scan.seal();
                }
            }
        }
    }

    /// Read on until here-document `id` has its body. The parser copies the
    /// body into the redirection as it parses, but the lexer only fills it at
    /// the END of the operator's line -- which under a streaming source is a
    /// later pull than the one that produced the `<<` token.
    fn ensure_heredoc(&mut self, id: usize) {
        while !self.spent && self.scan.heredoc_pending(id) {
            let chunk = self.scan.pull();
            self.toks.extend(chunk.toks);
            if let Some(e) = chunk.error {
                self.pending = Some(e);
                self.spent = true;
                return;
            }
            if !chunk.incomplete {
                self.spent = true;
                return;
            }
            if !self.scan.heredoc_pending(id) {
                return;
            }
            let Some(source) = self.source.as_mut() else {
                self.spent = true;
                return;
            };
            match source() {
                More::Line(text) => self.scan.feed(&text),
                More::Eof => self.scan.seal(),
                More::Failed(e) => {
                    self.source_error = Some(e);
                    self.scan.seal();
                }
            }
        }
    }

    /// Buffer through the end of the input LINE starting at `from`, so
    /// `line_end` finds the real newline rather than the end of what has been
    /// read. Only an alias replacement that trails off in a comment needs it.
    fn ensure_line(&mut self, from: usize) {
        let mut i = from;
        loop {
            self.ensure(i);
            match self.toks.get(i).map(|p| &p.tok) {
                None | Some(Tok::Newline) | Some(Tok::Eof) => return,
                _ => i += 1,
            }
        }
    }

    /// The next unit, or `None` at the end of the source.
    pub fn next_unit(&mut self, aliases: &Aliases) -> Option<Syn<List>> {
        self.aliases.clone_from(aliases);
        // `active`/`force_at` deliberately survive: a replacement containing a
        // newline spans the boundary, and dash keeps ALIASINUSE across its units.
        self.depth = 0;
        self.budget = MAX_ALIAS_EXPANSIONS;
        let parsed = self.parse_unit();
        if self.hit_end {
            // The parse reached where lexing stopped, so what stopped it is the
            // real error -- and everything before here has already run.
            if let Some(e) = self.pending.take() {
                return Some(Err(e));
            }
        }
        parsed.transpose()
    }

    fn parse_unit(&mut self) -> Syn<Option<List>> {
        let mut items = Vec::new();
        loop {
            self.check_alias(Chk::Command)?;
            if matches!(self.peek(), Some(Tok::Newline)) {
                self.bump();
                return Ok(Some(List { items }));
            }
            if self.at_eof() || self.at_backtick_end() {
                return Ok((!items.is_empty()).then_some(List { items }));
            }
            let and_or = self.parse_and_or()?;
            let (sep, explicit) = match self.peek_op() {
                Some(Op::Semi) => {
                    self.bump();
                    (Sep::Seq, true)
                }
                Some(Op::Amp) => {
                    self.bump();
                    (Sep::Bg, true)
                }
                _ => (Sep::Seq, false),
            };
            items.push((and_or, sep));
            if matches!(self.peek(), Some(Tok::Newline)) {
                self.bump();
                return Ok(Some(List { items }));
            }
            if !explicit {
                break;
            }
        }
        // ash's `list()` raises here only when `chknl` is clear, which is
        // `list(1)` -- the top level. `list(2)` pushes the token back and ends
        // the list, so a backtick body stops at anything that is not a
        // separator: `` `echo A )` `` and `` `echo A ((` `` print `A` there.
        if self.at_eof() || self.end_at_closer {
            return Ok(Some(List { items }));
        }
        Err(self.unexpected(None))
    }

    /// A CHKNL|CHKKWD|CHKALIAS point: a newline is not a token where a command may
    /// start, and a replacement can leave more of them behind -- one ending in a
    /// comment eats the rest of its line -- so the two go round together.
    fn open_command(&mut self) -> Syn<()> {
        loop {
            self.skip_newlines();
            if !self.check_alias(Chk::Command)? {
                return Ok(());
            }
        }
    }

    /// dash's CHKALIAS point: substitute the alias named by the token at `pos`,
    /// rescanning the replacement in place so it can name further aliases. Reports
    /// whether anything was substituted.
    fn check_alias(&mut self, chk: Chk) -> Syn<bool> {
        let mut any = false;
        loop {
            self.settle();
            let Some((name, value)) = self.alias_here(chk) else {
                return Ok(any);
            };
            self.expand(&name, &value)?;
            any = true;
        }
    }

    /// The alias the token at `pos` names, if this position may take one: where the
    /// grammar allows one, or on the token after a blank-terminated replacement --
    /// dash sets its check when popping one, wherever that lands.
    fn alias_here(&mut self, chk: Chk) -> Option<(String, String)> {
        if chk == Chk::None && self.force_at != Some(self.pos) {
            return None;
        }
        // Through the fetch, not `toks` directly: under a streaming source the
        // candidate may not be buffered yet, and reading the vector would miss
        // it. `A \<newline> B` is exactly that -- the fold ends the fed line, so
        // B arrives only when asked for.
        self.ensure(self.pos);
        // Only an unquoted literal word is a candidate: `'hi'` and `$cmd` are not.
        let Some(Tok::Word(w)) = self.toks.get(self.pos).map(|p| &p.tok) else {
            return None;
        };
        let name = w.plain()?;
        if (chk == Chk::Command && is_reserved(name)) || self.active.iter().any(|r| r.name == name)
        {
            return None;
        }
        let value = self.aliases.get(name)?.clone();
        Some((name.to_string(), value))
    }

    /// Splice a replacement in place of the alias word, so the grammar sees it: an
    /// alias may supply syntax (`alias L='{'`), which is why substitution has to
    /// happen before the parser reads the token rather than after.
    fn expand(&mut self, name: &str, value: &str) -> Syn<()> {
        self.budget = self
            .budget
            .checked_sub(1)
            .ok_or_else(|| "alias expansion too deep".to_string())?;
        // The replacement stands where the NAME stood, so it is LEXED from
        // there: dash reads an alias body off the same input, so `$LINENO`
        // inside one -- and inside a `$( )` inside one -- is the line the alias
        // was invoked on, and a body with a newline in it reports the next.
        // Where dash goes further and this shell does not is the REST of the
        // script: dash shifts it by the body's newlines, so a two-line body
        // makes the file's line 4 report 5.
        let named = self.toks.get(self.pos);
        let line = named.map_or(1, |p| p.line);
        // The text of a command is what was typed, which is the name.
        let span = named.map_or_else(Span::default, |p| p.span);
        // Neither this nor the unclosed here-document below is incomplete input
        // however it failed: no amount of further input can complete a
        // replacement, so the unit loop must stop rather than read on. Both go
        // through `From<String>`, which clears the flag whatever the wrapped
        // message says.
        let bash = self.scan.bash();
        let allowance = self.scan.allowance();
        let lexed = tokenize(allowance, value, line, bash).map_err(|e| {
            if e.is_out_of_memory() {
                return e;
            }
            crate::allocation::format_in(allowance, format_args!("alias `{name}': {e}"))
                .map(SynErr::from)
                .unwrap_or_else(|_| SynErr::out_of_memory())
        })?;
        // A here-document the replacement OPENED but did not close is refused
        // rather than run. ash reads that body from the enclosing input, this
        // splices TOKENS and cannot; ending it here would give the alias an
        // empty body and hand the script's here-document DATA back to the
        // parser as commands.
        if let Some(delim) = lexed.heredoc_ran_out {
            let text = crate::allocation::format_in(
                allowance,
                format_args!(
                    "alias `{name}': syntax error: unexpected end of file (expecting {delim:?})"
                ),
            )
            .map_err(|_| SynErr::out_of_memory())?;
            return Err(text.into());
        }
        let base = self.scan.push_heredocs(lexed.heredocs);
        let sub: Vec<Placed> = lexed
            .toks
            .into_iter()
            .filter(|p| !matches!(p.tok, Tok::Eof))
            // Renumber onto the end of this source's table so a here-document
            // written inside an alias still resolves.
            .map(|p| Placed {
                line: p.line,
                span,
                tok: match p.tok {
                    Tok::Op(Op::DLess(id)) => Tok::Op(Op::DLess(id + base)),
                    tok => tok,
                },
            })
            .collect();
        let end = self.pos + sub.len();
        // A replacement that trails off inside a comment comments out the rest of
        // the line it was written on: dash reads the replacement from the same
        // input stream, so the comment runs to the next newline of the INPUT.
        let over = if lexed.ended_in_comment {
            self.ensure_line(self.pos + 1);
            self.line_end(self.pos + 1)
        } else {
            self.pos + 1
        };
        self.splice(self.pos, over, sub);
        self.active.push(Region {
            name: name.to_string(),
            end,
            blank: value.ends_with([' ', '\t']),
        });
        Ok(())
    }

    /// Replace `toks[at..over]` with `sub`, carrying the recorded replacement ends
    /// across the shift.
    fn splice(&mut self, at: usize, over: usize, sub: Vec<Placed>) {
        let at = at.min(self.toks.len());
        let over = over.max(at).min(self.toks.len());
        let added = sub.len();
        self.toks.splice(at..over, sub);
        for r in &mut self.active {
            r.end = reindex(r.end, at, over, added);
        }
    }

    /// The newline ending the line token `from` sits on, or the end of the stream.
    fn line_end(&self, from: usize) -> usize {
        let mut i = from;
        while !matches!(
            self.toks.get(i).map(|p| &p.tok),
            None | Some(Tok::Newline) | Some(Tok::Eof)
        ) {
            i += 1;
        }
        i
    }

    /// dash's popstring: drop the replacements the parse has passed the end of.
    /// Their names become expandable again, and one that ended in a blank makes the
    /// token landed on a candidate wherever it sits.
    fn settle(&mut self) {
        while self.active.last().is_some_and(|r| r.end <= self.pos) {
            if self.active.pop().is_some_and(|r| r.blank) {
                self.force_at = Some(self.pos);
            }
        }
    }

    /// Where the token at `pos` starts, for `span_from`.
    fn span_start(&mut self) -> u32 {
        self.ensure(self.pos);
        self.toks.get(self.pos).map_or(0, |p| p.span.start)
    }

    /// What was read from `start` up to the token at `pos`.
    fn span_from(&self, start: u32) -> Span {
        let last = self.pos.checked_sub(1).and_then(|at| self.toks.get(at));
        Span {
            start,
            end: last.map_or(start, |p| p.span.end),
        }
    }

    /// The input line of the token at `pos`. Off the end it is the last token's,
    /// so a line is never invented: the caller is about to fail the parse there.
    fn line(&mut self) -> u32 {
        self.ensure(self.pos);
        self.toks
            .get(self.pos)
            .or_else(|| self.toks.last())
            .map_or(1, |p| p.line)
    }

    /// The line a failed parse stopped on. ash sets `errlinno` from the
    /// parser's own position (`raise_error_syntax`, ash.c:1477) rather than
    /// from the last command's, which is what `$LINENO` still holds -- so
    /// without this a syntax error carries the line of whatever ran BEFORE it,
    /// which can be anywhere.
    pub fn error_line(&mut self) -> u32 {
        self.line()
    }

    fn tok_at(&mut self, i: usize) -> Option<&Tok> {
        // The refill belongs HERE and not one fetch earlier: filling ahead of
        // the fetch reads a line the current unit does not need, which for a
        // shared stdin is a line the commands in it were owed.
        self.ensure(i);
        let tok = self.toks.get(i).map(|p| &p.tok);
        if tok.is_none() {
            self.hit_end = true;
        }
        tok
    }

    fn peek(&mut self) -> Option<&Tok> {
        self.tok_at(self.pos)
    }

    fn bump(&mut self) {
        if self.pos < self.toks.len() {
            self.pos += 1;
        }
        self.settle();
    }

    fn at_eof(&mut self) -> bool {
        matches!(self.peek(), None | Some(Tok::Eof))
    }

    /// A backtick body's `list(2)` end, at a position where a list item may
    /// START. Only `parse_unit` asks, so this is the body's OUTERMOST list and
    /// nothing else, which is where ash consults `tokendlist`. The token is left
    /// unread, so the next `parse_unit` stops at once with no items and `drain`
    /// ends -- discarding the rest of the body without running or reporting it,
    /// and without even LEXING it, as ash does.
    ///
    /// `)` and `;;` are `tokendlist` members too (TRP and TENDCASE), and no
    /// other machinery takes them here: `parse_list`'s terminators serve nested
    /// bodies, and this list has none. Its closing backtick and end of file are
    /// already `at_eof`.
    fn at_backtick_end(&mut self) -> bool {
        if !self.end_at_closer {
            return false;
        }
        if matches!(self.peek_op(), Some(Op::RParen | Op::DSemi)) {
            return true;
        }
        matches!(self.peek_reserved(), Some(w) if ENDS_A_LIST.contains(&w))
    }

    fn peek_op(&mut self) -> Option<Op> {
        match self.peek() {
            Some(Tok::Op(op)) => Some(*op),
            _ => None,
        }
    }

    /// The next token's text when it is an unquoted literal word — the only
    /// shape that can be a reserved word.
    fn peek_reserved(&mut self) -> Option<&str> {
        match self.peek() {
            Some(Tok::Word(w)) => w.plain(),
            _ => None,
        }
    }

    /// How ash NAMES the token a parse stopped on (`tokname`, ash.c:11895):
    /// the four classes -- `word`, `newline`, `redirection`, `end of file` --
    /// bare, and anything with a spelling of its own in quotes. `kw` is whether
    /// this position recognises keywords, which is what makes `do` `"do"` after
    /// a list and `word` in a `case` pattern: ash names what was LEXED, and its
    /// lexer is told per position.
    fn tokname(&mut self, kw: bool) -> String {
        match self.peek() {
            None | Some(Tok::Eof) => "end of file".to_string(),
            Some(Tok::Newline) => "newline".to_string(),
            Some(Tok::IoNumber(_)) => "redirection".to_string(),
            Some(Tok::Arith(_)) => "\"((\"".to_string(),
            Some(Tok::Op(op)) if op.is_redirect() => "redirection".to_string(),
            Some(Tok::Op(op)) => format!("\"{}\"", op.text()),
            Some(Tok::Word(w)) => match w.plain() {
                Some(t) if kw && is_reserved(t) => format!("\"{t}\""),
                _ => "word".to_string(),
            },
        }
    }

    /// ash's `raise_error_unexpected_syntax`: the token that stopped the parse,
    /// and the one the grammar was owed where there is one to name.
    fn unexpected(&mut self, expecting: Option<&str>) -> SynErr {
        self.unexpected_named(expecting, true)
    }

    /// The same from a WORD position, where a reserved word is just a word.
    fn unexpected_in_word(&mut self, expecting: Option<&str>) -> SynErr {
        self.unexpected_named(expecting, false)
    }

    fn unexpected_named(&mut self, expecting: Option<&str>, kw: bool) -> SynErr {
        let tok = self.tokname(kw);
        let msg = match expecting {
            Some(want) => format!("syntax error: unexpected {tok} (expecting {want})"),
            None => format!("syntax error: unexpected {tok}"),
        };
        // `end of file` is the input running out, which another line completes;
        // every other name is a token that arrived, which none does.
        if self.at_eof() {
            SynErr::incomplete(msg)
        } else {
            msg.into()
        }
    }

    fn describe(&mut self) -> String {
        match self.peek() {
            None | Some(Tok::Eof) => "end of input".to_string(),
            Some(Tok::Newline) => "newline".to_string(),
            Some(Tok::Op(op)) => format!("`{}`", op.text()),
            Some(Tok::IoNumber(n)) => format!("`{n}`"),
            Some(Tok::Arith(_)) => "`((`".to_string(),
            Some(Tok::Word(w)) => match w.plain() {
                Some(t) => format!("`{t}`"),
                None => "a word".to_string(),
            },
        }
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek(), Some(Tok::Newline)) {
            self.bump();
        }
    }

    fn expect_op(&mut self, want: Op) -> Syn<()> {
        self.expect_op_named(want, true)
    }

    /// `expect_op` from a WORD position -- a `case` pattern's `)`, where ash
    /// names a reserved word `word` because its lexer was not told to look.
    fn expect_op_in_word(&mut self, want: Op) -> Syn<()> {
        self.expect_op_named(want, false)
    }

    fn expect_op_named(&mut self, want: Op, kw: bool) -> Syn<()> {
        if self.peek_op() == Some(want) {
            self.bump();
            return Ok(());
        }
        let want = format!("\"{}\"", want.text());
        Err(self.unexpected_named(Some(&want), kw))
    }

    fn expect_reserved(&mut self, want: &str) -> Syn<()> {
        if self.peek_reserved() == Some(want) {
            self.bump();
            return Ok(());
        }
        let want = format!("\"{want}\"");
        Err(self.unexpected(Some(&want)))
    }

    fn take_word(&mut self, expecting: Option<&str>) -> Syn<Word> {
        // No command starts here (a redirection target, a `case` pattern, a `for`
        // list word), but a blank-terminated replacement still reaches this far.
        self.check_alias(Chk::None)?;
        match self.peek() {
            Some(Tok::Word(w)) if has_array(w) => Err(array_out_of_place()),
            Some(Tok::Word(w)) => {
                let w = w.clone();
                self.bump();
                Ok(w)
            }
            // A word POSITION, so a reserved word would be named `word` --
            // which nothing reaching here can be, the `Word` arm above having
            // matched first. End of file names itself and needs no arm.
            _ => Err(self.unexpected_in_word(expecting)),
        }
    }

    /// True where a list ends: at EOF, at `)`, at `;;`, or at one of the
    /// caller's closing reserved words. `allow_closers` is off where a CLOSER
    /// may not end the list yet -- see `parse_list`. End of file is not one of
    /// them: ash
    /// handles `TEOF` in the switch above its `tokendlist` check, so it ends a
    /// list whatever the flag says, and `{ ` still reports the `}` it wanted
    /// rather than whatever a command position makes of end of file.
    fn at_list_end(&mut self, terms: &[&str], allow_closers: bool) -> bool {
        match self.peek() {
            None | Some(Tok::Eof) => true,
            _ if !allow_closers => false,
            Some(Tok::Op(Op::RParen)) | Some(Tok::Op(Op::DSemi)) => true,
            Some(Tok::Word(w)) => w.plain().is_some_and(|s| terms.contains(&s)),
            _ => false,
        }
    }

    /// A body where the grammar demands a command: ash's `list(0)`. Its
    /// terminator check is skipped on the FIRST iteration -- `nlflag` starts at
    /// 0, the check wants exactly 2, and `nlflag |= 2` runs after it -- so a
    /// closer arriving before any item falls through to `parse_command`, which
    /// refuses it. That is the whole of why `{ }`, `( )`, `if true; then fi`
    /// and `while true; do done` are syntax errors in ash rather than empty
    /// bodies. The loop is why it matters beyond conformance: a `while` body
    /// that parses empty is a loop with nothing in it to fail, return or be
    /// interrupted, which this shell entered and never left.
    ///
    /// Newlines cannot reach the check either way. `list(0)` sets `CHKNL`, so
    /// its lexer skips them, which is why `{`, a newline and `}` is refused
    /// exactly as `{ }` is rather than being an empty list ended by the line.
    fn parse_list(&mut self, terms: &[&str]) -> Syn<List> {
        self.parse_list_inner(terms, true)
    }

    /// A body that MAY be empty: ash's `list(2)`, whose check is live from the
    /// first iteration. A `case` arm is the only caller -- ash reads one with
    /// `list(2)` (ash.c:12351) -- so `case x in x) ;; esac` and `case x in x)
    /// esac` are both legal, where every list above refuses the same emptiness.
    /// A backtick body is `list(2)` too, but its outermost list is `parse_unit`
    /// and `at_backtick_end` answers for it.
    fn parse_arm_list(&mut self, terms: &[&str]) -> Syn<List> {
        self.parse_list_inner(terms, false)
    }

    fn parse_list_inner(&mut self, terms: &[&str], first_required: bool) -> Syn<List> {
        let mut items = Vec::new();
        loop {
            // Before the terminator test, not after: `alias t=then` has to become
            // `then` for `if …; t …; fi` to see the arm end.
            self.open_command()?;
            if self.at_list_end(terms, !first_required || !items.is_empty()) {
                break;
            }
            let and_or = self.parse_and_or()?;
            let (sep, explicit) = match self.peek_op() {
                Some(Op::Semi) => {
                    self.bump();
                    (Sep::Seq, true)
                }
                Some(Op::Amp) => {
                    self.bump();
                    (Sep::Bg, true)
                }
                _ => (Sep::Seq, false),
            };
            items.push((and_or, sep));
            if !explicit && !matches!(self.peek(), Some(Tok::Newline)) {
                break;
            }
        }
        Ok(List { items })
    }

    fn parse_and_or(&mut self) -> Syn<AndOr> {
        let start = self.span_start();
        let first = self.parse_pipeline()?;
        let mut rest = Vec::new();
        loop {
            let conn = match self.peek_op() {
                Some(Op::AndIf) => Conn::And,
                Some(Op::OrIf) => Conn::Or,
                _ => break,
            };
            self.bump();
            self.open_command()?;
            rest.push((conn, self.parse_pipeline()?));
        }
        let span = self.span_from(start);
        Ok(AndOr { span, first, rest })
    }

    fn parse_pipeline(&mut self) -> Syn<Pipeline> {
        let start = self.span_start();
        // Every command in the grammar is reached through here, so this is the one
        // place a command word's alias check has to be made.
        //
        // ONE `!`, because ash's `pipeline()` reads it with an `if` and not a
        // loop (ash.c:11957). A second reaches a command position, which
        // `parse_command_inner` refuses -- the word after the `!` is a command
        // word, which is why the alias check runs on both sides of it.
        //
        // bash's `time` stands here too, on either side of the `!`, and
        // repeating it changes nothing: the pipeline is timed once.
        self.check_alias(Chk::Command)?;
        let mut bang = false;
        let mut time = None;
        loop {
            if !bang && self.peek_reserved() == Some("!") {
                self.bump();
                bang = true;
            } else if self.scan.bash() && self.peek_reserved() == Some("time") {
                self.bump();
                time = Some(self.time_options()?).max(time);
            } else {
                break;
            }
            self.check_alias(Chk::Command)?;
        }
        // `time` with nothing after it times nothing, successfully.
        let first = if time.is_some() && self.at_list_terminator() {
            self.nothing()
        } else {
            self.staged()?
        };
        let mut cmds = vec![first];
        while self.peek_op() == Some(Op::Pipe) {
            self.bump();
            self.open_command()?;
            cmds.push(self.staged()?);
        }
        let span = self.span_from(start);
        Ok(Pipeline {
            span,
            bang,
            time,
            cmds,
        })
    }

    /// `time`'s own words: `-p` if it is next, then a `--`. What follows is
    /// the pipeline, a `-p` after the `--` included. Either word asks for the
    /// POSIX format, as in bash's grammar, and an alias may supply either.
    fn time_options(&mut self) -> Syn<TimeFormat> {
        self.check_alias(Chk::Command)?;
        let mut format = TimeFormat::Bash;
        if self.peek_reserved() == Some("-p") {
            self.bump();
            format = TimeFormat::Posix;
            self.check_alias(Chk::Command)?;
        }
        if self.peek_reserved() == Some("--") {
            self.bump();
            format = TimeFormat::Posix;
        }
        Ok(format)
    }

    /// bash's `list_terminator`: the tokens a bare `time` may stand before.
    fn at_list_terminator(&mut self) -> bool {
        self.at_eof() || matches!(self.peek(), Some(Tok::Newline | Tok::Op(Op::Semi)))
    }

    /// A command with no words, assignments or redirections.
    fn nothing(&mut self) -> Stage {
        Stage {
            line: self.line(),
            cmd: Cmd::Simple {
                assigns: Vec::new(),
                words: Vec::new(),
                redirs: Vec::new(),
            },
        }
    }

    /// One command with the line it opens on, read BEFORE the command is
    /// parsed -- afterwards the position is past it, and a command that spans
    /// lines would be stamped with the line it ended on.
    fn staged(&mut self) -> Syn<Stage> {
        let line = self.line();
        let cmd = self.parse_command()?;
        Ok(Stage { line, cmd })
    }

    /// Depth-guarded entry to command parsing. Every recursive descent through
    /// the COMMAND grammar bottoms out here, so this counter bounds its stack
    /// use. `cond_term` shares the same counter for the same reason: its
    /// parentheses recurse without passing through here.
    fn parse_command(&mut self) -> Syn<Cmd> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            self.depth -= 1;
            return Err("syntax error: command nesting too deep".into());
        }
        let result = self.parse_command_inner();
        self.depth -= 1;
        result
    }

    fn parse_command_inner(&mut self) -> Syn<Cmd> {
        if self.peek_op() == Some(Op::LParen) {
            self.bump();
            let body = self.parse_list(&[])?;
            self.expect_op(Op::RParen)?;
            let redirs = self.parse_redirs()?;
            return Ok(Cmd::Subshell { body, redirs });
        }
        if let Some(Tok::Arith(expr)) = self.peek() {
            let expr = expr.clone();
            self.bump();
            let redirs = self.parse_redirs()?;
            return Ok(Cmd::Arith { expr, redirs });
        }
        match self.peek_reserved() {
            Some("if") => return self.parse_if(),
            Some("while") => return self.parse_loop(false),
            Some("until") => return self.parse_loop(true),
            Some("for") => return self.parse_for(),
            Some("case") => return self.parse_case(),
            Some("function") => return self.parse_function_word_def(),
            Some("{") => {
                self.bump();
                let body = self.parse_list(&["}"])?;
                self.expect_reserved("}")?;
                let redirs = self.parse_redirs()?;
                return Ok(Cmd::Group { body, redirs });
            }
            _ => {}
        }
        // `[[` is dispatched here rather than through `is_reserved`, which would
        // also stop it being a command NAME -- and `[[` reaching a PATH lookup
        // is what any shell without this does, so the word keeps that meaning
        // everywhere except the one position the grammar claims it.
        if self.peek_reserved() == Some("[[") {
            return self.parse_cond();
        }
        // A second `!`, or one opening a stage that is not the head. `TNOT`
        // carries no `tokendlist` bit (ash.c:8657), so unlike the closers below
        // it never ends a backtick body -- `` `! fi` `` is a syntax error.
        if self.peek_reserved() == Some("!") {
            return Err("syntax error: unexpected \"!\"".into());
        }
        // Before the function-definition test, or `fi() { … }` defines one where
        // ash refuses it. The text is ash's spelling exactly. `at_backtick_end`
        // diverts only the OUTERMOST list-item start of a backtick body, so a
        // NESTED one still arrives here -- which is why `` `(echo A; fi)` `` is
        // refused rather than ended.
        if let Some(w) = self.peek_reserved() {
            if CANNOT_START_COMMAND.contains(&w) {
                return Err(format!("syntax error: unexpected \"{w}\"").into());
            }
        }
        if self.at_func_def() {
            return self.parse_func_def();
        }
        self.parse_simple()
    }

    /// `[[ expr ]]`.
    ///
    /// Parsed off the ORDINARY token stream rather than through a second lexer
    /// mode: `[[` and `]]` arrive as plain words, and the operators the shell
    /// spells with punctuation (`<`, `>`, `&&`, `||`, `(`, `)`) arrive as the
    /// same `Op`s a command line uses. Reading them back as comparisons here is
    /// what makes `[[ a < b ]]` a string test where `a < b` is a redirection,
    /// with no change to how anything outside the brackets lexes.
    fn parse_cond(&mut self) -> Syn<Cmd> {
        self.expect_reserved("[[")?;
        let expr = self.cond_or()?;
        // A newline is skipped where a TERM is expected (see `cond_term_inner`)
        // and refused everywhere else, which is bash's rule. Here the
        // expression is COMPLETE, so what may follow is `]]`; bash calls a
        // newline in this position an error too, and saying which beats
        // "expected `]]`, found newline".
        if matches!(self.peek(), Some(Tok::Newline)) {
            return Err("syntax error: `[[` expression ended before `]]`".into());
        }
        self.expect_reserved("]]")?;
        let redirs = self.parse_redirs()?;
        Ok(Cmd::Cond { expr, redirs })
    }

    /// The chains are bounded as well as the nesting, and by the same constant.
    /// Parsing `a && b && c` iterates rather than recursing, but the TREE it
    /// builds is left-deep -- one level per term -- and both the evaluator and
    /// the tree's own `Drop` walk that spine recursively. A 100k-term chain
    /// therefore aborted the shell exactly as nested parentheses did, with
    /// nothing in the parser's stack to show for it. Bounding the tree at parse
    /// time is what makes the depth `eval_cond` and `Drop` see finite.
    fn cond_or(&mut self) -> Syn<CondExpr> {
        let mut left = self.cond_and()?;
        let mut chain = 0u32;
        while self.peek_op() == Some(Op::OrIf) {
            chain += 1;
            if chain > MAX_PARSE_DEPTH {
                return Err("syntax error: `[[` expression too long".into());
            }
            self.bump();
            let right = self.cond_and()?;
            left = CondExpr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn cond_and(&mut self) -> Syn<CondExpr> {
        let mut left = self.cond_term()?;
        let mut chain = 0u32;
        while self.peek_op() == Some(Op::AndIf) {
            chain += 1;
            if chain > MAX_PARSE_DEPTH {
                return Err("syntax error: `[[` expression too long".into());
            }
            self.bump();
            let right = self.cond_term()?;
            left = CondExpr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    /// Depth-guarded, sharing `parse_command`'s counter. `( … )` and `!` recurse
    /// here WITHOUT going through `parse_command`, so without this the bound
    /// that stops `((((…))))` overflowing the stack would not cover the same
    /// shape inside `[[ ]]` -- and a stack overflow is the shell dying rather
    /// than a diagnostic, whatever the panic strategy. Verified: 100k
    /// nested parens abort without it and are a syntax error with it.
    fn cond_term(&mut self) -> Syn<CondExpr> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            self.depth -= 1;
            return Err("syntax error: `[[` nesting too deep".into());
        }
        let result = self.cond_term_inner();
        self.depth -= 1;
        result
    }

    fn cond_term_inner(&mut self) -> Syn<CondExpr> {
        // A newline is skipped exactly where a TERM is expected, which is what
        // reaching this function means: after `[[`, after `&&`, after `||`,
        // after `(` and after `!`. It is NOT skipped where an OPERAND or the
        // closer is expected -- after a binary or unary operator, before `)`,
        // before `]]` -- and those are in `cond_operand` and the callers.
        // Measured against bash 5.2 in all ten positions rather than assumed:
        // it accepts the first five and refuses the rest.
        while matches!(self.peek(), Some(Tok::Newline)) {
            self.bump();
        }
        if self.peek_reserved() == Some("!") {
            self.bump();
            return Ok(CondExpr::Not(Box::new(self.cond_term()?)));
        }
        if self.peek_op() == Some(Op::LParen) {
            self.bump();
            let inner = self.cond_or()?;
            self.expect_op(Op::RParen)?;
            return Ok(inner);
        }
        // A unary operator claims the word after it. Checked before the binary
        // shape because `-n` and `-z` take one operand where `-eq` takes two,
        // and both start with `-`.
        if let Some(op) = self.peek_reserved().filter(|w| is_cond_unary(w)) {
            let op = op.to_string();
            self.bump();
            let arg = self.cond_operand()?;
            return Ok(CondExpr::Unary { op, arg });
        }
        let lhs = self.cond_operand()?;
        let Some(op) = self.peek_cond_op() else {
            return Ok(CondExpr::Word(lhs));
        };
        self.bump();
        let rhs = self.cond_operand()?;
        Ok(CondExpr::Binary { op, lhs, rhs })
    }

    /// The binary operator at the cursor, whether it arrived as a word (`==`,
    /// `-eq`) or as punctuation the lexer already claimed (`<`, `>`).
    fn peek_cond_op(&mut self) -> Option<CondOp> {
        match self.peek_op() {
            Some(Op::Less) => return Some(CondOp::Before),
            Some(Op::Great) => return Some(CondOp::After),
            _ => {}
        }
        let w = self.peek_reserved()?;
        Some(match w {
            "==" | "=" => CondOp::Match,
            "!=" => CondOp::NoMatch,
            "=~" => CondOp::Regex,
            "-eq" => CondOp::Arith(ArithCmp::Eq),
            "-ne" => CondOp::Arith(ArithCmp::Ne),
            "-lt" => CondOp::Arith(ArithCmp::Lt),
            "-le" => CondOp::Arith(ArithCmp::Le),
            "-gt" => CondOp::Arith(ArithCmp::Gt),
            "-ge" => CondOp::Arith(ArithCmp::Ge),
            "-ef" => CondOp::File("-ef"),
            "-nt" => CondOp::File("-nt"),
            "-ot" => CondOp::File("-ot"),
            _ => return None,
        })
    }

    /// One operand word. `]]` is refused here so a missing operand is reported
    /// against the operator that wanted it rather than swallowing the closer and
    /// failing at end of input.
    fn cond_operand(&mut self) -> Syn<Word> {
        match self.peek() {
            Some(Tok::Word(w)) if has_array(w) => Err(array_out_of_place()),
            Some(Tok::Word(w)) if w.plain() != Some("]]") => {
                let w = w.clone();
                self.bump();
                Ok(w)
            }
            // An `IoNumber` is digits written HARD AGAINST a redirection
            // operator, so inside `[[ ]]` it can only come from `2>1` -- and
            // bash calls that a conditional syntax error rather than a
            // comparison of "2" with "1". Turning it back into a word would
            // silently answer a question the user did not ask. (`[[ 2 -gt 1 ]]`
            // never reaches here: the space makes `2` an ordinary word.)
            Some(Tok::IoNumber(_)) => {
                Err("syntax error: unexpected redirection inside `[[`".into())
            }
            // NOT ash's `missing ]]`: there that is the test builtin at RUN
            // time and the shell survives it, so borrowing the words would
            // describe a parse error as something it is not.
            None | Some(Tok::Eof) => Err(self.unexpected(Some("\"]]\""))),
            _ => Err(format!(
                "syntax error: expected an operand inside `[[`, found {}",
                self.describe()
            )
            .into()),
        }
    }

    /// ash tests the SHAPE and not the spelling: one word, no assignment
    /// prefix, no redirection (ash.c:12165), with its own name check commented
    /// out beside a note that bash allows `123` and `..`. Two of the three are
    /// this POSITION -- a word with `(` next, reached before an assignment or a
    /// redirection has been taken -- so the assignment is the one left to ask.
    fn at_func_def(&mut self) -> bool {
        let Some(Tok::Word(w)) = self.peek() else {
            return false;
        };
        if is_ash_assignment(w) || has_array(w) {
            return false;
        }
        matches!(self.tok_at(self.pos + 1), Some(Tok::Op(Op::LParen)))
    }

    fn parse_func_def(&mut self) -> Syn<Cmd> {
        // `plain` is None for a quoted or expanded name, which ash files under
        // the word's own text -- control bytes and all -- so no later word can
        // spell it. That is what `func_body`'s `None` says. A `/` name IS
        // stored: ash defines it and the LOOKUP is what refuses it.
        let name = match self.peek() {
            Some(Tok::Word(w)) => w.plain().map(str::to_string),
            _ => return Err("syntax error: expected a function name".into()),
        };
        self.bump();
        self.expect_op(Op::LParen)?;
        // The `)` TOKEN's line, which is where dash takes it (`ndefun.linno =
        // plinno` at parser.c:569, with `)` just read). Not the NAME's, so a
        // definition folded across a `\` counts from the parentheses; and not
        // the BODY's, so `f()` with its `{` on the next line still counts from
        // the `f()`. Both spellings measured.
        let line = self.line();
        self.expect_op(Op::RParen)?;
        // The body is a command position like any other, so an alias may supply it:
        // `alias B='{ echo yes; }'` then `f()` / `B`.
        self.open_command()?;
        self.func_body(name, line)
    }

    /// The body both spellings share, its position already opened by the
    /// caller. They share it because ash does: `()` clears the `function` flag
    /// and reaches the same `do_func` the bare form does (ash.c:12163).
    fn func_body(&mut self, name: Option<String>, line: u32) -> Syn<Cmd> {
        let body = self.staged()?;
        if matches!(body.cmd, Cmd::Simple { .. }) {
            return Err(match &name {
                Some(n) => {
                    format!("syntax error: the body of function `{n}` must be a compound command")
                }
                None => "syntax error: a function body must be a compound command".to_string(),
            }
            .into());
        }
        Ok(Cmd::FuncDef {
            name,
            body: Arc::new(body),
            line,
        })
    }

    /// `function NAME [()] <compound>` — bash's spelling, which ash takes when
    /// built with BASH_FUNCTION and the reference build is. WITH the
    /// parentheses ash clears its `function_flag` (ash.c:12144) and rejoins the
    /// ordinary `NAME()` path; without them only `FUNCTION_BODY_OPENS` follows,
    /// and the NAME is any word rather than an `is_name` one either way.
    fn parse_function_word_def(&mut self) -> Syn<Cmd> {
        self.bump();
        // ash reads the NAME with `savecheckkwd` (ash.c:12085), which is
        // CHKALIAS and not CHKKWD: an alias fires here, a keyword does not.
        self.check_alias(Chk::Word)?;
        // The `)`'s line for the bare spelling, so the NAME's here: taking it
        // anywhere later makes the two disagree about `$LINENO` in a body.
        let mut line = self.line();
        // `plain` is None for a quoted or expanded name, which ash takes as
        // readily -- see `FuncDef::name`. The assignment test is asked of the
        // WORD, since `a="$x"` is that shape too.
        let taken = match self.peek() {
            Some(Tok::Word(w)) => Some((w.plain().map(str::to_string), is_ash_assignment(w))),
            _ => None,
        };
        let Some((name, assignment)) = taken else {
            // ash passes TWORD whatever stopped it (ash.c:12095), so the
            // expectation stands at end of file as well.
            return Err(self.unexpected(Some("word")));
        };
        // ash files an assignment-shaped name as a VARIABLE, leaving `do_func`
        // (ash.c:12163) without the one argument it tests for.
        if assignment {
            // ash files the word as a VARIABLE and stops on what follows, so
            // the token it names is the body's, not the name's.
            self.bump();
            return Err(self.unexpected(None));
        }
        self.bump();
        // CHKNL|CHKKWD (ash.c:12133): newlines are skipped and an alias does
        // NOT fire. The `()` spelling rejoins the ordinary path below, where
        // one does.
        self.skip_newlines();
        if self.peek_op() == Some(Op::LParen) {
            self.bump();
            line = self.line();
            self.expect_op(Op::RParen)?;
            self.open_command()?;
        } else if !self
            .peek_reserved()
            .is_some_and(|w| FUNCTION_BODY_OPENS.contains(&w))
        {
            return Err(self.unexpected(None));
        }
        self.func_body(name, line)
    }

    fn parse_if(&mut self) -> Syn<Cmd> {
        self.expect_reserved("if")?;
        let mut arms = Vec::new();
        let cond = self.parse_list(&["then"])?;
        self.expect_reserved("then")?;
        let body = self.parse_list(&["elif", "else", "fi"])?;
        arms.push(IfArm { cond, body });
        let mut otherwise = None;
        loop {
            match self.peek_reserved() {
                Some("elif") => {
                    self.bump();
                    let cond = self.parse_list(&["then"])?;
                    self.expect_reserved("then")?;
                    let body = self.parse_list(&["elif", "else", "fi"])?;
                    arms.push(IfArm { cond, body });
                }
                Some("else") => {
                    self.bump();
                    otherwise = Some(self.parse_list(&["fi"])?);
                    break;
                }
                _ => break,
            }
        }
        self.expect_reserved("fi")?;
        let redirs = self.parse_redirs()?;
        Ok(Cmd::If {
            arms,
            otherwise,
            redirs,
        })
    }

    fn parse_loop(&mut self, until: bool) -> Syn<Cmd> {
        self.expect_reserved(if until { "until" } else { "while" })?;
        let cond = self.parse_list(&["do"])?;
        self.expect_reserved("do")?;
        let body = self.parse_list(&["done"])?;
        self.expect_reserved("done")?;
        let redirs = self.parse_redirs()?;
        Ok(Cmd::Loop {
            until,
            cond,
            body,
            redirs,
        })
    }

    fn parse_for(&mut self) -> Syn<Cmd> {
        self.expect_reserved("for")?;
        // dash reads the loop variable with its keyword and alias checks off, but a
        // blank-terminated replacement still reaches it: `alias F='for '` then
        // `F eye ...` expands `eye`.
        self.check_alias(Chk::None)?;
        let var = match self.peek() {
            Some(Tok::Word(w)) => match w.plain() {
                Some(n) if is_name(n) => n.to_string(),
                _ => return Err("syntax error: bad for loop variable".into()),
            },
            _ => return Err("syntax error: bad for loop variable".into()),
        };
        self.bump();
        self.open_command()?;
        let words = if self.peek_reserved() == Some("in") {
            self.bump();
            let mut ws = Vec::new();
            loop {
                // Before the test, not inside `take_word`: a replacement can be the
                // operator that ENDS the list (`alias S=';'`).
                self.check_alias(Chk::None)?;
                if !matches!(self.peek(), Some(Tok::Word(_))) {
                    break;
                }
                ws.push(self.take_word(Some("word"))?);
            }
            // A list that stopped on something that is neither a separator
            // nor a newline is the error ITSELF here, before any `do` is owed.
            let stopped = !matches!(self.peek(), Some(Tok::Newline))
                && self.peek_op() != Some(Op::Semi)
                && !self.at_eof();
            if stopped {
                return Err(self.unexpected(None));
            }
            Some(ws)
        } else {
            None
        };
        if self.peek_op() == Some(Op::Semi) {
            self.bump();
        }
        self.open_command()?;
        self.expect_reserved("do")?;
        let body = self.parse_list(&["done"])?;
        self.expect_reserved("done")?;
        let redirs = self.parse_redirs()?;
        Ok(Cmd::For {
            var,
            words,
            body,
            redirs,
        })
    }

    fn parse_case(&mut self) -> Syn<Cmd> {
        self.expect_reserved("case")?;
        let word = self.take_word(Some("word"))?;
        self.open_command()?;
        self.expect_reserved("in")?;
        let mut items = Vec::new();
        loop {
            self.skip_newlines();
            self.check_alias(Chk::None)?;
            if self.peek_reserved() == Some("esac") {
                break;
            }
            if self.at_eof() {
                return Err(self.unexpected(Some("\"esac\"")));
            }
            if self.peek_op() == Some(Op::LParen) {
                self.bump();
            }
            let mut patterns = vec![self.take_word(Some("word"))?];
            while self.peek_op() == Some(Op::Pipe) {
                self.bump();
                patterns.push(self.take_word(Some("word"))?);
            }
            self.expect_op_in_word(Op::RParen)?;
            let body = self.parse_arm_list(&["esac"])?;
            items.push(CaseItem { patterns, body });
            if self.peek_op() == Some(Op::DSemi) {
                self.bump();
            } else {
                break;
            }
        }
        self.skip_newlines();
        self.expect_reserved("esac")?;
        let redirs = self.parse_redirs()?;
        Ok(Cmd::Case {
            word,
            items,
            redirs,
        })
    }

    fn parse_simple(&mut self) -> Syn<Cmd> {
        let mut assigns: Vec<Assign> = Vec::new();
        let mut words: Vec<Word> = Vec::new();
        let mut redirs: Vec<Redir> = Vec::new();
        loop {
            // dash holds the alias check open across the whole assignment prefix
            // and its redirections, so `FOO=1 al` and `>f al` expand -- but with
            // keywords off past the first word, so `FOO=1 if` is a command named
            // `if`. Past the command word only a blank-terminated replacement
            // still reaches an argument.
            self.check_alias(if !words.is_empty() {
                Chk::None
            } else if assigns.is_empty() && redirs.is_empty() {
                Chk::Command
            } else {
                Chk::Word
            })?;
            match self.peek() {
                Some(Tok::IoNumber(n)) => {
                    let n = *n;
                    self.bump();
                    redirs.push(self.parse_redir(Some(n))?);
                }
                Some(Tok::Op(op)) if op.is_redirect() => {
                    redirs.push(self.parse_redir(None)?);
                }
                Some(Tok::Word(w)) => {
                    let w = w.clone();
                    // Only a leading run of `name=value` words are assignments;
                    // after the command word they are ordinary arguments.
                    let w = if words.is_empty() {
                        match as_assignment(self.scan.allowance(), w)? {
                            Ok(a) => {
                                assigns.push(a);
                                self.bump();
                                continue;
                            }
                            Err(w) => w,
                        }
                    } else {
                        w
                    };
                    // An array literal as an ARGUMENT is a compound value only
                    // for the declaration builtins, as in bash; the lexer's
                    // reading of position is cruder than this, so this is
                    // where anything else is refused.
                    if has_array(&w) && !declares(&words) {
                        return Err(array_out_of_place());
                    }
                    words.push(w);
                    self.bump();
                }
                _ => break,
            }
        }
        if assigns.is_empty() && words.is_empty() && redirs.is_empty() {
            // Running out of input where a command was due is incomplete, not
            // wrong -- `f ()` on its own line still has its body coming -- and
            // `unexpected` reads that off the token it names.
            return Err(self.unexpected(None));
        }
        // An array cannot be a command's environment. bash refuses `a[1]=x cmd`
        // at run time and quietly drops `a=(…) cmd`; td-sh refuses both as it
        // reads them, so a script finds out before anything has run.
        if !words.is_empty()
            && assigns
                .iter()
                .any(|a| a.index.is_some() || a.elements().is_some())
        {
            return Err("syntax error: an array assignment cannot prefix a command".into());
        }
        Ok(Cmd::Simple {
            assigns,
            words,
            redirs,
        })
    }

    fn parse_redirs(&mut self) -> Syn<Vec<Redir>> {
        let mut redirs = Vec::new();
        // Only the FIRST token after a compound command is checked, which is what
        // dash's one `checkkwd` before its redirection loop amounts to: an alias
        // may carry the redirection itself (`alias R='>/dev/null'`).
        self.check_alias(Chk::Command)?;
        loop {
            match self.peek() {
                Some(Tok::IoNumber(n)) => {
                    let n = *n;
                    self.bump();
                    redirs.push(self.parse_redir(Some(n))?);
                }
                Some(Tok::Op(op)) if op.is_redirect() => {
                    redirs.push(self.parse_redir(None)?);
                }
                _ => return Ok(redirs),
            }
        }
    }

    fn parse_redir(&mut self, fd: Option<u32>) -> Syn<Redir> {
        let Some(op) = self.peek_op() else {
            return Err(self.unexpected(None));
        };
        self.bump();
        if let Op::DLess(id) = op {
            // The delimiter word follows the operator; its body was collected
            // by the lexer at the end of the line.
            let _delim = self.take_word(None)?;
            self.ensure_heredoc(id);
            if self.scan.heredoc_pending(id) {
                if let Some(error) = self.pending.take_if(|error| error.is_out_of_memory()) {
                    return Err(error);
                }
            }
            let body = self.scan.heredocs().get(id).cloned().unwrap_or_default();
            return Ok(Redir {
                fd,
                kind: RedirKind::Here(body),
                word: Word::default(),
            });
        }
        let kind = match op {
            Op::Less => RedirKind::In,
            Op::Great => RedirKind::Out,
            Op::DGreat => RedirKind::Append,
            Op::LessGreat => RedirKind::ReadWrite,
            Op::Clobber => RedirKind::Clobber,
            Op::LessAnd => RedirKind::DupIn,
            Op::GreatAnd => RedirKind::DupOut,
            Op::AmpGreat => RedirKind::OutBoth,
            other => return Err(format!("syntax error near `{}`", other.text()).into()),
        };
        let word = self.take_word(None)?;
        Ok(Redir { fd, kind, word })
    }
}

/// Where an index recorded in the old token stream lands once `toks[a..b]` has
/// become `added` tokens.
fn reindex(e: usize, a: usize, b: usize, added: usize) -> usize {
    if e <= a {
        e
    } else if e >= b {
        (e + added).saturating_sub(b - a)
    } else {
        // Inside the replaced span: what it pointed past is gone.
        a + added
    }
}

/// Split an assignment word -- `name=v`, bash's `name+=v`, `name[sub]=v` and
/// `name[sub]+=v`, with the name and operator unquoted literal text -- into its
/// parts, or hand the word back when it is not one. By value, so its segments
/// move into the parts (`ast::split_word`).
fn as_assignment(allowance: &ShellAllowance, w: Word) -> Syn<Result<Assign, Word>> {
    let Some(shape) = crate::ast::assignment_shape(&w.0) else {
        return Ok(Err(w));
    };
    let oom = |_| SynErr::out_of_memory();
    let name = crate::allocation::string_in(allowance, shape.name).map_err(oom)?;
    let index_from = shape.name.len() + 1;
    let (index_end, append) = (shape.index_end, shape.append);
    let value_at = (shape.value_seg, shape.value_byte);
    let (index, value) =
        crate::ast::split_word(allowance, w, index_from, index_end, value_at).map_err(oom)?;
    Ok(Ok(Assign {
        name,
        index,
        append,
        value,
    }))
}

/// ash's own `name=` shape, which has neither bash's subscript nor its `+=`:
/// what decides, as it does in ash, that a word is no function's name.
fn is_ash_assignment(w: &Word) -> bool {
    crate::ast::assignment_shape(&w.0).is_some_and(|s| s.index_end.is_none() && !s.append)
}

/// Whether a word carries an array literal, `name=(…)`.
fn has_array(w: &Word) -> bool {
    w.0.iter().any(|s| matches!(s, Seg::Array(_)))
}

/// Whether a simple command's words so far make its operands those of a
/// declaration builtin, whose `name=(…)` operands are compound values.
fn declares(words: &[Word]) -> bool {
    matches!(
        words.first().and_then(Word::plain),
        Some("local" | "export" | "readonly")
    )
}

/// An array literal where no assignment can stand. Spelled as bash and the
/// lexer's other refusals spell the `(` it would otherwise have been.
fn array_out_of_place() -> SynErr {
    SynErr::from("syntax error: unexpected \"(\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_cmd(src: &str) -> Syn<Cmd> {
        let list = parse(src)?;
        let (and_or, _) = list
            .items
            .into_iter()
            .next()
            .ok_or_else(|| SynErr::from(format!("{src}: parsed to no commands")))?;
        and_or
            .first
            .cmds
            .into_iter()
            .next()
            .map(|s| s.cmd)
            .ok_or_else(|| SynErr::from(format!("{src}: pipeline has no command")))
    }

    /// bash's assignment forms split into name, subscript, operator and value,
    /// with expansion segments moved to whichever part holds them.
    #[test]
    fn bash_assignment_forms_split_into_their_parts() -> Syn<()> {
        let Cmd::Simple { assigns, words, .. } = one_cmd("a[$i+1]+=\"$x\"y b+=c d[k]=")? else {
            return Err("not a simple command".into());
        };
        assert!(words.is_empty());
        let shapes: Vec<(&str, Option<usize>, bool, usize)> = assigns
            .iter()
            .map(|a| {
                let index = a.index.as_ref().map(|w| w.0.len());
                (a.name.as_str(), index, a.append, a.value.0.len())
            })
            .collect();
        // `$i+1` is a Param then the literal `+1`, the empty rest of `a[`
        // dropped; `"$x"y` is a Param then `y`; `d[k]=` has no value at all.
        assert_eq!(
            shapes,
            [
                ("a", Some(2), true, 2),
                ("b", None, true, 1),
                ("d", Some(1), false, 0)
            ]
        );
        Ok(())
    }

    /// bash's `time` is a reserved word at the head of a pipeline and only in
    /// a source read as bash's.
    #[test]
    fn time_heads_a_pipeline_only_in_bash() -> Syn<()> {
        let read = |src: &str, bash: bool| -> Syn<Pipeline> {
            let policy = ShellAllowance::default();
            let list = drain(Units::at(&policy, src, 1, bash), &Aliases::new())?;
            let (and_or, _) = list
                .items
                .into_iter()
                .next()
                .ok_or_else(|| SynErr::from(format!("{src}: parsed to no commands")))?;
            Ok(and_or.first)
        };
        let words = |p: &Pipeline| match p.cmds.first().map(|s| &s.cmd) {
            Some(Cmd::Simple { words, .. }) => words.len(),
            _ => usize::MAX,
        };
        for (src, format, bang, left) in [
            ("time a b", Some(TimeFormat::Bash), false, 2),
            ("time -p a", Some(TimeFormat::Posix), false, 1),
            ("time -p -- a", Some(TimeFormat::Posix), false, 1),
            ("time -- -p a", Some(TimeFormat::Posix), false, 2),
            ("time -p time a", Some(TimeFormat::Posix), false, 1),
            ("! time a", Some(TimeFormat::Bash), true, 1),
            ("time ! a", Some(TimeFormat::Bash), true, 1),
            ("time", Some(TimeFormat::Bash), false, 0),
            ("time; a", Some(TimeFormat::Bash), false, 0),
            ("time -p\na", Some(TimeFormat::Posix), false, 0),
            ("'time' a", None, false, 2),
            ("a time", None, false, 2),
            ("time=1 a", None, false, 1),
        ] {
            let p = read(src, true)?;
            assert_eq!((p.time, p.bang, words(&p)), (format, bang, left), "{src}");
        }
        for src in ["time | a", "time && a", "time & a", "(time)", "time ! ! a"] {
            assert!(read(src, true).is_err(), "{src}");
        }
        let p = read("time -p a", false)?;
        assert_eq!((p.time, words(&p)), (None, 3));
        // The scanner takes the command after it for one: a `case` pattern's
        // paren, a regular expression's bar, a compound assignment.
        for src in ["x=$(time -p case a in a) b;; esac)", "time a=(1 2)"] {
            read(src, true)?;
            assert!(read(src, false).is_err(), "{src}");
        }
        let cond = "time [[ a =~ b|c ]]";
        assert_eq!(read(cond, true)?.cmds.len(), 1);
        assert_eq!(read(cond, false)?.cmds.len(), 2);
        Ok(())
    }

    /// The scanner takes `time` and its options exactly where the grammar
    /// does, so what follows is scanned as the grammar will read it.
    #[test]
    fn the_scanner_takes_times_words_where_the_grammar_does() -> Syn<()> {
        let policy = ShellAllowance::default();
        let read = |src: &str| drain(Units::at(&policy, src, 1, true), &Aliases::new());
        // Stages of the last pipeline: a `[[` at a command's start holds the
        // regular expression's bar, and as an argument leaves it a pipe.
        for (src, stages) in [
            ("time [[ a =~ b|c ]]", 1),
            ("time -p [[ a =~ b|c ]]", 1),
            ("time -- [[ a =~ b|c ]]", 1),
            ("time -p -- [[ a =~ b|c ]]", 1),
            ("time -p time -- ! time [[ a =~ b|c ]]", 1),
            ("a || time [[ a =~ b|c ]]", 1),
            ("if [[ a ]] then time [[ a =~ b|c ]]; fi", 1),
            // No `time` is open after a separator.
            ("time; -p [[ a =~ b|c ]]", 2),
            ("time -p; -- [[ a =~ b|c ]]", 2),
            ("time\n-p [[ a =~ b|c ]]", 2),
            ("time >-p [[ a =~ b|c ]]", 2),
            // One `-p`, then one `--`.
            ("time -p -p [[ a =~ b|c ]]", 2),
            ("time -- -p [[ a =~ b|c ]]", 2),
            ("time -- -- [[ a =~ b|c ]]", 2),
            ("time ! -p [[ a =~ b|c ]]", 2),
            // Within a pipeline `time` is a command.
            ("a | time [[ a =~ b|c ]]", 3),
            ("a |\ntime [[ a =~ b|c ]]", 3),
            ("a | time -p [[ a =~ b|c ]]", 3),
        ] {
            let list = read(src)?;
            let last = list.items.last().map(|(and_or, _)| {
                let pipe = and_or.rest.last().map_or(&and_or.first, |(_, pipe)| pipe);
                pipe.cmds.len()
            });
            assert_eq!(last, Some(stages), "{src}");
        }
        // The walk to a substitution's `)` follows the same words.
        for (head, opens) in [
            ("time", true),
            ("time -p --", true),
            ("time -- !", true),
            ("a | { time", true),
            ("time; -p", false),
            ("time\n-p", false),
            ("time -p -p", false),
            ("time -- -p", false),
            ("a | time", false),
            ("a |\ntime", false),
        ] {
            let tail = if head.contains('{') { "; }" } else { "" };
            let src = format!("x=$({head} case a in a) b;; esac{tail})");
            assert_eq!(read(&src).is_ok(), opens, "{src}");
        }
        Ok(())
    }

    /// An alias may supply `time`'s options, as bash's reader expands one
    /// after each of its words.
    #[test]
    fn an_alias_supplies_times_options() -> Syn<()> {
        let aliases: Aliases = [("t", "time "), ("p", "-p"), ("d", "--"), ("e", "echo")]
            .into_iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let policy = ShellAllowance::default();
        for (src, format, first) in [
            ("t p a b", TimeFormat::Posix, "a"),
            ("time p a b", TimeFormat::Posix, "a"),
            ("time d a b", TimeFormat::Posix, "a"),
            ("time -p d a b", TimeFormat::Posix, "a"),
            ("t p d a b", TimeFormat::Posix, "a"),
            ("t e b", TimeFormat::Bash, "echo"),
            ("time -- p b", TimeFormat::Posix, "-p"),
        ] {
            let list = drain(Units::at(&policy, src, 1, true), &aliases)?;
            let pipe = list.items.first().map(|(and_or, _)| &and_or.first);
            assert_eq!(pipe.and_then(|p| p.time), Some(format), "{src}");
            let word = match pipe.and_then(|p| p.cmds.first()).map(|s| &s.cmd) {
                Some(Cmd::Simple { words, .. }) => words.first().and_then(Word::plain),
                _ => None,
            };
            assert_eq!(word, Some(first), "{src}");
        }
        Ok(())
    }

    #[test]
    fn prompt_continuations_spend_one_parse_and_leave_the_next_command_unread() {
        let aliases = Aliases::new();
        let lines = ["if :\n", "then a=([2]=word)\n", "fi\n"];
        let whole = lines.concat();
        for attempts in 0..64 {
            let policy = || ShellAllowance(Some(Arc::new(crate::allocation::Alloc::new(attempts))));
            let mut reads = 0;
            let parsed = prompt_unit(&policy(), &aliases, 11, false, &mut || {
                let text = *lines.get(reads).expect("read beyond this prompt unit");
                reads += 1;
                More::Line(text.into())
            });
            match (parse_aliased_at(&policy(), &whole, &aliases, 11), parsed) {
                (Ok(expected), Ok(actual)) => {
                    assert_eq!(reads, 3);
                    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
                    return;
                }
                (Err(expected), Err(actual)) => {
                    assert!(expected.is_out_of_memory() && actual.is_out_of_memory());
                }
                _ => panic!("prompt and complete input differ at allowance {attempts}"),
            }
        }
        panic!("complete prompt never admitted");
    }

    /// `((` may be an expression under the name bash, and asks for no line that
    /// two subshells would not.
    #[test]
    fn a_double_paren_keeps_no_prompt_waiting() {
        let read = |text: &str, bash: bool| {
            let mut rest = text.split_inclusive('\n').chain(["echo more\n"; 3]);
            let mut reads = 0;
            let parsed = prompt_unit(
                &ShellAllowance::default(),
                &Aliases::new(),
                1,
                bash,
                &mut || {
                    reads += 1;
                    rest.next().map_or(More::Eof, |l| More::Line(l.into()))
                },
            );
            (parsed.is_ok(), reads)
        };
        for (text, lines) in [
            ("((echo a # it's\n); echo b)\n", 2),
            ("((read x <<E; echo $x\nit's ((\nE\n); echo b)\n", 4),
            ("((echo ${a:-'}'}); echo b)\n", 1),
            ("((echo ${a:-'\"'}); echo b)\n", 1),
            ("((echo $'\\''); echo b)\n", 1),
            ("((echo \"${a:-'}\"); echo b)\n", 1),
            ("((echo a \\\n); echo b)\n", 2),
            ("((echo \"${a#'}\"}))'}\"); echo b)\n", 1),
            ("(( x = 1 +\n 1 ))\n", 2),
            ("((echo a # it's\n&;\n", 2),
            ("(( x &;\n", 1),
            ("((echo 'a\nb'); echo b)\n", 2),
            ("((echo $(echo a # it's\n)); echo b)\n", 2),
            ("((echo `echo \"a\n\"`); echo b)\n", 2),
            ("((echo $(case x in x) echo \"'\";; esac)); echo b)\n", 1),
        ] {
            for bash in [false, true] {
                let good = !text.contains("&;");
                assert_eq!(read(text, bash), (good, lines), "{text} {bash}");
            }
        }
        // What is open where an expression has ended is an error in it: every
        // further line would find the same end again.
        for (text, plain) in [
            ("(( '${' ))\n}\n))\n", true),
            ("(( '$(' ))\n)\n))\n", true),
            ("(( '`' ))\n`\n))\n", true),
            ("(( $'${' ))\n}\n))\n", true),
            ("(( ${a:-'${'} ))\n}\n))\n", true),
            ("( (( '${' )) )\n}\n))\n", true),
            ("echo $(( ${ ))\n}\n))\n", false),
            ("echo ${a:$((`))}\n`\n))}\n", false),
        ] {
            assert_eq!(read(text, false), (plain, 1), "{text}");
            assert_eq!(read(text, true), (false, 1), "{text}");
        }
        // In a substitution it is found once that is read by itself.
        assert_eq!(read("echo $( (( '${' )) )\n}\n)) )\n", true), (true, 1));
        let body = parse_subst_body(
            &ShellAllowance::default(),
            " (( '${' )) ",
            &Aliases::new(),
            1,
            false,
            true,
        );
        assert!(body.is_err_and(|e| !e.is_incomplete()));
    }

    /// Neither reading of a `((` reads the ones within it both ways again.
    #[test]
    fn nested_double_parens_do_not_multiply_the_work() {
        for open in [
            "((echo $( ",
            "((echo ${a:-$( ",
            "((echo \n$( ",
            "((echo $( ((1)); ",
        ] {
            let close = if open.contains('{') {
                " )}\n); :) "
            } else {
                " )\n); :) "
            };
            let text = format!("{}:{}", open.repeat(40), close.repeat(40));
            let list = parse_subst_body(
                &ShellAllowance::default(),
                &text,
                &Aliases::new(),
                1,
                false,
                true,
            );
            assert!(list.is_ok(), "{open}");
        }
    }

    #[test]
    fn pasted_lines_keep_input_after_a_blank_and_preserve_trailing_lexer_failure() {
        let aliases = Aliases::new();
        let parse = |policy: &ShellAllowance, text: &str| {
            let mut first = Some(text);
            prompt_unit(policy, &aliases, 1, false, &mut || {
                More::Line(first.take().expect("read another prompt").into())
            })
        };
        assert_eq!(
            parse(&ShellAllowance::default(), "\n:\n")
                .unwrap()
                .items
                .len(),
            1
        );
        let empty = ShellAllowance(Some(Arc::new(crate::allocation::Alloc::new(0))));
        assert!(parse(&empty, ":\na=([2]=word)\n")
            .unwrap_err()
            .is_out_of_memory());
    }

    #[test]
    fn a_command_alias_that_disappears_ends_at_its_input_line() {
        for replacement in ["", "   ", "# comment", "\n"] {
            let aliases = Aliases::from([("nop".into(), replacement.into())]);
            for (line, count) in [("nop\n", 0), ("echo hi; nop\n", 1), ("echo hi & nop\n", 1)] {
                let mut first = Some(line);
                let list = prompt_unit(&ShellAllowance::default(), &aliases, 1, false, &mut || {
                    More::Line(first.take().expect("read past an empty alias").into())
                })
                .unwrap();
                assert_eq!(list.items.len(), count);
            }
        }
    }

    /// The text of each job a line starts, which is what was typed and not what
    /// an alias made of it.
    #[test]
    fn a_command_knows_its_own_text() {
        let aliases = Aliases::from([("ll".into(), "ls -l | cat".into())]);
        for (src, items, pipes) in [
            (
                " sleep 5 &  ( a; b ) | c && ! d x>y # end\n",
                vec!["sleep 5", "( a; b ) | c && ! d x>y"],
                vec!["sleep 5", "( a; b ) | c", "! d x>y"],
            ),
            ("ll é & ll\n", vec!["ll é", "ll"], vec!["ll é", "ll"]),
            ("a |\n b\n", vec!["a |\n b"], vec!["a |\n b"]),
            (
                "cat <<E | b\nx\nE\n",
                vec!["cat <<E | b"],
                vec!["cat <<E | b"],
            ),
        ] {
            let mut lines = src.split_inclusive('\n');
            let list = prompt_unit(&ShellAllowance::default(), &aliases, 1, false, &mut || {
                lines
                    .next()
                    .map_or(More::Eof, |line| More::Line(line.into()))
            })
            .unwrap();
            let text = |span: Span| {
                let (start, end) = (span.start as usize, span.end as usize);
                let text: String = src.chars().take(end).skip(start).collect();
                text.trim().to_string()
            };
            let got: Vec<String> = list.items.iter().map(|(item, _)| text(item.span)).collect();
            assert_eq!(got, items);
            let got: Vec<String> = (list.items.iter())
                .flat_map(|(item, _)| {
                    std::iter::once(&item.first).chain(item.rest.iter().map(|(_, pipe)| pipe))
                })
                .map(|pipe| text(pipe.span))
                .collect();
            assert_eq!(got, pipes);
        }
    }

    #[test]
    fn an_empty_prompt_returns_without_reading_a_second_line() {
        for line in ["\n", "# comment\n"] {
            let mut first = Some(line);
            let list = prompt_unit(
                &ShellAllowance::default(),
                &Aliases::new(),
                4,
                false,
                &mut || More::Line(first.take().expect("read past a blank prompt").into()),
            )
            .unwrap();
            assert!(list.items.is_empty());
        }
    }

    #[test]
    fn alias_tokenization_preserves_allocation_refusal() {
        let mut aliases = Aliases::new();
        aliases.insert("q".into(), "a=([2]=word)".into());
        let mut completed = false;
        for attempts in 0..64 {
            let allowance = ShellAllowance(Some(Arc::new(crate::allocation::Alloc::new(attempts))));
            match parse_aliased_at(&allowance, "q", &aliases, 1) {
                Ok(_) => {
                    completed = true;
                    break;
                }
                Err(e) => {
                    assert!(e.is_out_of_memory());
                    assert!(e.msg.is_empty());
                }
            }
        }
        assert!(completed);
    }

    /// Splitting an assignment word and classifying a literal's elements grow
    /// only through td-alloc, so a refused reservation is the parser's
    /// out-of-memory error, and the same source parses once it is covered.
    #[test]
    fn an_assignment_split_refuses_cleanly_when_storage_is_refused() {
        let src = "a[$i]+=x b=([2]=y z \"$q\")";
        let mut limit = 0;
        loop {
            match parse_aliased_at(
                &ShellAllowance(Some(Arc::new(crate::allocation::Alloc::new(limit)))),
                src,
                &Aliases::new(),
                1,
            ) {
                Ok(_) => break,
                Err(e) => assert_eq!(e.text(), "out of memory", "allowance {limit}"),
            }
            limit += 1;
            assert!(limit < 64, "never parsed");
        }
        assert!(limit > 0, "the split reserved nothing");
    }

    /// An array literal is a value only for an assignment or a declaration
    /// builtin's operand; as an argument, and as a command's environment, it
    /// is refused as the script is read.
    #[test]
    fn an_array_literal_out_of_place_is_a_parse_error() {
        for ok in ["a=(1)", "local a=(1)", "readonly r=(1) s=(2)"] {
            assert!(one_cmd(ok).is_ok(), "{ok:?} refused");
        }
        for bad in [
            "a=(1) true",
            "a[1]=x true",
            "a=(1) export b",
            "a+=(1) () { :; }",
        ] {
            assert!(one_cmd(bad).is_err(), "{bad:?} accepted");
        }
    }

    fn wrong(src: &str, got: &Cmd) -> SynErr {
        format!("{src}: unexpected command shape {got:?}").into()
    }

    #[test]
    fn simple_command_splits_assignments_from_words() -> Syn<()> {
        let src = "a=1 b=2 echo hi c=3";
        let cmd = one_cmd(src)?;
        let Cmd::Simple {
            assigns,
            words,
            redirs,
        } = &cmd
        else {
            return Err(wrong(src, &cmd));
        };
        assert_eq!(assigns.len(), 2);
        assert_eq!(assigns.first().map(|a| a.name.as_str()), Some("a"));
        assert_eq!(words.len(), 3);
        // `c=3` after the command word is an argument, not an assignment.
        assert_eq!(words.get(2).and_then(|w| w.plain()), Some("c=3"));
        assert!(redirs.is_empty());
        Ok(())
    }

    #[test]
    fn semicolons_and_newlines_both_separate() -> Syn<()> {
        assert_eq!(parse("echo a; echo b")?.items.len(), 2);
        assert_eq!(parse("echo a\necho b\n")?.items.len(), 2);
        assert_eq!(parse("echo a &\n")?.items.len(), 1);
        assert_eq!(parse("echo a &")?.items.first().map(|i| i.1), Some(Sep::Bg));
        Ok(())
    }

    #[test]
    fn and_or_chains_keep_their_connectors() -> Syn<()> {
        let list = parse("true && echo a || echo b")?;
        let (and_or, _) = list
            .items
            .into_iter()
            .next()
            .ok_or_else(|| "no commands".to_string())?;
        assert_eq!(and_or.rest.len(), 2);
        assert_eq!(and_or.rest.first().map(|r| r.0), Some(Conn::And));
        assert_eq!(and_or.rest.get(1).map(|r| r.0), Some(Conn::Or));
        Ok(())
    }

    #[test]
    fn pipeline_collects_every_stage() -> Syn<()> {
        let list = parse("! a | b | c")?;
        let (and_or, _) = list
            .items
            .into_iter()
            .next()
            .ok_or_else(|| "no commands".to_string())?;
        assert!(and_or.first.bang);
        assert_eq!(and_or.first.cmds.len(), 3);
        Ok(())
    }

    #[test]
    fn if_elif_else_parses() -> Syn<()> {
        let src = "if true; then echo a; elif false; then echo b; else echo c; fi";
        let cmd = one_cmd(src)?;
        let Cmd::If {
            arms, otherwise, ..
        } = &cmd
        else {
            return Err(wrong(src, &cmd));
        };
        assert_eq!(arms.len(), 2);
        assert!(otherwise.is_some());
        Ok(())
    }

    #[test]
    fn for_with_and_without_a_word_list() -> Syn<()> {
        let src = "for x in a b c; do echo $x; done";
        let cmd = one_cmd(src)?;
        let Cmd::For { var, words, .. } = &cmd else {
            return Err(wrong(src, &cmd));
        };
        assert_eq!(var, "x");
        assert_eq!(words.as_ref().map(|w| w.len()), Some(3));

        let src = "for x do echo $x; done";
        let cmd = one_cmd(src)?;
        let Cmd::For { words, .. } = &cmd else {
            return Err(wrong(src, &cmd));
        };
        assert!(words.is_none());
        Ok(())
    }

    #[test]
    fn case_collects_alternating_patterns() -> Syn<()> {
        let src = "case $x in a|b) echo ab ;; (c) echo c ;; *) echo other ;; esac";
        let cmd = one_cmd(src)?;
        let Cmd::Case { items, .. } = &cmd else {
            return Err(wrong(src, &cmd));
        };
        assert_eq!(items.len(), 3);
        assert_eq!(items.first().map(|i| i.patterns.len()), Some(2));
        Ok(())
    }

    /// A word only closes a construct if it is RESERVED at all. Nothing else
    /// ties the two lists together, and the guard is `peek_reserved`, which
    /// returns any plain literal -- so a typo here would refuse a command name.
    #[test]
    fn every_word_that_cannot_start_a_command_is_reserved() {
        for w in CANNOT_START_COMMAND {
            assert!(is_reserved(w), "{w} is not a reserved word");
        }
    }

    /// The two lists are ash's two, and they are NOT the same list. Every word
    /// that ends a list also cannot start a command, so `at_backtick_end` can
    /// only ever divert a word `parse_command` would have refused -- but the
    /// converse fails on exactly one word. `in` is refused and does not end a
    /// list (ash.c:8670 clears its `tokendlist` bit), so reusing either list
    /// for the other job would silently change one of them: an `in` in a
    /// backtick body would stop being a syntax error, or an `fi` there would
    /// start being one.
    #[test]
    fn a_word_that_ends_a_list_is_a_strict_subset_of_the_words_that_cannot_start_one() {
        for w in ENDS_A_LIST {
            assert!(
                CANNOT_START_COMMAND.contains(w),
                "{w} ends a list but may start a command"
            );
            assert!(is_reserved(w), "{w} is not a reserved word");
        }
        let extra: Vec<_> = CANNOT_START_COMMAND
            .iter()
            .filter(|w| !ENDS_A_LIST.contains(w))
            .collect();
        assert_eq!(extra, [&"in"], "the two lists differ by more than `in`");
    }

    /// `while true; do done` is refused, asserted WITHOUT running it. If the
    /// empty-body rule regresses, that script is a loop whose body holds
    /// nothing to fail, return, be interrupted, or change the condition, so
    /// executing it in a test would hang the suite rather than fail it -- the
    /// one shape here where a broken rule costs a report instead of giving
    /// one. The parser settles it with nothing executed. `exec.rs` carries the
    /// end-to-end rows in `while false` spelling, which exits either way.
    #[test]
    fn an_empty_loop_body_is_refused_before_anything_could_run() {
        for (src, want) in [
            ("while true; do done", "done"),
            ("until false; do done", "done"),
            // The CONDITION is a list too, and an empty one loops just as
            // surely: nothing in it changes the status the `while` tests, so
            // this spun as well before the rule. Review found it; the commit
            // had fixed it without knowing.
            ("while do :; done", "do"),
            ("until do :; done", "do"),
        ] {
            let e = parse(src).unwrap_err();
            assert!(
                e.msg.contains(&format!("unexpected \"{want}\"")),
                "{src:?}: {e}"
            );
            assert!(!e.is_incomplete(), "{src:?}: more input cannot fix it");
        }
        // The same shapes with one command in them parse, so the refusal is
        // the emptiness and not the loop.
        assert!(parse("while true; do :; done").is_ok());
        assert!(parse("while :; do :; done").is_ok());
    }

    fn first_prompt(src: &str, aliases: &Aliases) -> (Syn<List>, bool) {
        let mut first = Some(src);
        let mut requested_more = false;
        let parsed = prompt_unit(&ShellAllowance::default(), aliases, 1, false, &mut || {
            if let Some(line) = first.take() {
                More::Line(line.into())
            } else {
                requested_more = true;
                More::Eof
            }
        });
        (parsed, requested_more)
    }

    #[test]
    fn an_alias_that_opens_a_here_document_is_refused_rather_than_continued() {
        let (typed, requested_more) = first_prompt("cat <<EOF\n", &Aliases::new());
        assert!(typed.is_ok() && requested_more);
        let mut aliases = Aliases::new();
        aliases.insert("q".to_string(), "cat <<EOF".to_string());
        let (spliced, requested_more) = first_prompt("q\n", &aliases);
        assert!(!requested_more);
        let spliced = spliced.unwrap_err();
        assert!(!spliced.is_incomplete(), "{spliced}");
        // Named, so this is the here-document refusal and not some other one,
        // and carrying the ENDED wording without being one -- a message and a
        // flag saying different things, which is the whole point of the two
        // being separate.
        assert!(spliced.msg.starts_with("alias `q':"), "{spliced}");
        assert!(spliced.msg.contains(r#"(expecting "EOF")"#), "{spliced}");
        // A delimiter is an arbitrary WORD: one carrying the quote it is put
        // inside has to come back escaped rather than closing it early.
        let mut odd = Aliases::new();
        odd.insert("q".to_string(), "cat <<'E\"F'".to_string());
        let (error, requested_more) = first_prompt("q\n", &odd);
        assert!(!requested_more);
        let e = error.unwrap_err();
        assert!(e.msg.contains(r#"(expecting "E\"F")"#), "{e}");
        assert!(spliced.msg.contains("unexpected end of file"), "{spliced}");
    }

    #[test]
    fn a_name_that_no_line_can_repair_never_holds_the_prompt() {
        let a = Aliases::new();
        for line in ["function a=1\n", "function ;\n"] {
            let (result, requested_more) = first_prompt(line, &a);
            assert!(result.is_err() && !requested_more);
        }
        let (result, requested_more) = first_prompt("if :\n", &a);
        assert!(result.is_err() && requested_more);
    }

    #[test]
    fn only_a_name_that_never_arrived_is_incomplete() {
        let ended = parse("function").unwrap_err();
        assert!(ended.is_incomplete(), "{ended}");
        for src in [
            "function ;",
            "function |",
            "function (",
            "function <f",
            "function\n",
        ] {
            let e = parse(src).unwrap_err();
            assert!(!e.is_incomplete(), "{src:?}: {e}");
        }
    }

    #[test]
    fn function_definition_requires_a_compound_body() -> Syn<()> {
        let src = "f() { echo hi; }";
        let cmd = one_cmd(src)?;
        let Cmd::FuncDef { name, .. } = &cmd else {
            return Err(wrong(src, &cmd));
        };
        assert_eq!(name.as_deref(), Some("f"));
        assert!(parse("f() echo hi").is_err());
        Ok(())
    }

    #[test]
    fn redirections_attach_with_and_without_an_fd() -> Syn<()> {
        let src = "echo hi >out 2>&1 <in";
        let cmd = one_cmd(src)?;
        let Cmd::Simple { redirs, .. } = &cmd else {
            return Err(wrong(src, &cmd));
        };
        assert_eq!(redirs.len(), 3);
        assert_eq!(redirs.first().and_then(|r| r.fd), None);
        assert_eq!(redirs.get(1).and_then(|r| r.fd), Some(2));
        Ok(())
    }

    #[test]
    fn compound_commands_take_trailing_redirections() -> Syn<()> {
        let src = "while read a; do echo $a; done <in";
        let cmd = one_cmd(src)?;
        let Cmd::Loop { redirs, .. } = &cmd else {
            return Err(wrong(src, &cmd));
        };
        assert_eq!(redirs.len(), 1);
        Ok(())
    }

    #[test]
    fn incomplete_input_is_reported_as_such() -> Syn<()> {
        for src in ["if true; then", "while true; do", "case x in", "f() {"] {
            match parse(src) {
                Err(e) => assert!(e.is_incomplete(), "{src}: {e}"),
                Ok(_) => return Err(format!("{src}: expected an incomplete-input error").into()),
            }
        }
        Ok(())
    }

    /// The editor asks for another line while a continuation can still arrive.
    #[test]
    fn the_prompt_requests_continuation_before_accepting_real_eof() -> Syn<()> {
        let aliases = Aliases::new();
        for src in [
            "echo x \\\n",
            "echo ab\\\n",
            "true &\\\n",
            "\\\n",
            "cat <<E\n",
            "cat <<E\nbody\n",
            // A delimiter line no newline ended is the one a SNAPSHOT must not
            // take: another keystroke could make it `EX`, where the finished
            // text really does close the body there.
            "cat <<E\nE",
            "cat <<A\none\nA\ncat <<B\ntwo\n",
        ] {
            let (parsed, requested_more) = first_prompt(src, &aliases);
            assert!(requested_more, "{src:?}");
            parsed?;
            parse_aliased_at(&ShellAllowance::default(), src, &aliases, 1)
                .map_err(|e| format!("{src:?}: the real parse must take it: {e}"))?;
        }
        // Everything else answers the same to both, because more input really
        // could finish it and the text really is unfinished.
        // A `<<` whose DELIMITER never arrived is still unfinished to both: the
        // body was never opened, and ash refuses `cat <<` at end of input too.
        for src in ["if true; then", "echo 'abc", "echo x |", "cat <<"] {
            for got in [
                first_prompt(src, &aliases).0,
                parse_aliased_at(&ShellAllowance::default(), src, &aliases, 1),
            ] {
                match got {
                    Err(e) => assert!(e.is_incomplete(), "{src:?}: {e}"),
                    Ok(_) => return Err(format!("{src:?}: expected incomplete input").into()),
                }
            }
        }
        Ok(())
    }

    #[test]
    fn reserved_words_are_positional() -> Syn<()> {
        // `done` here is an argument, not the end of a loop.
        let src = "echo done";
        let cmd = one_cmd(src)?;
        let Cmd::Simple { words, .. } = &cmd else {
            return Err(wrong(src, &cmd));
        };
        assert_eq!(words.len(), 2);
        Ok(())
    }

    #[test]
    fn deeply_nested_input_errors_instead_of_overflowing() {
        // Past MAX_PARSE_DEPTH the parser returns a syntax error rather than
        // recursing into a stack overflow. It must NOT look like incomplete input
        // (which would make the REPL wait for more).
        let src = "(".repeat(2000) + "true" + &")".repeat(2000);
        match parse(&src) {
            Err(e) => assert!(!e.is_incomplete(), "should be a hard error: {e}"),
            Ok(_) => panic!("expected a nesting-depth error"),
        }
    }
}
