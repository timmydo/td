//! Recursive descent over the grammar of DESIGN.md §13. Recursion goes
//! through [`Parser::enter`], so it is at most [`HEIGHT_MAX`] deep, and
//! every node a recursive or iterative rule builds records its height,
//! refused past the same bound, so the validator's recursion over the
//! tree is bounded too.

use super::ast::*;
use super::lex::{Lexer, Tok, Token, RESERVED};
use super::{
    Arenas, Error, ErrorKind, Pending, ABORTS, ARRAY_MAX, CASCADE_MAX, CHAIN_MAX, CHANNELS,
    COLUMNS, HEIGHT_MAX, INDEXES, INDEX_COLUMNS, ITEMS, LIMIT_MAX, NODES, PARAMS, PRIMARY_COLUMNS,
    ROLES, ROW_VALUES, SCAN_MAX, STATEMENTS, TABLES,
};
use td_alloc::BudgetVec;

/// What `store NAME version N;` declares.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Header {
    pub store: Name,
    pub version: u64,
}

pub(crate) struct Parser<'s, 'a> {
    src: &'s [u8],
    lex: Lexer<'s>,
    tok: Token,
    a: &'a mut Arenas,
    pending: &'a mut Pending,
    depth: u32,
    /// The tallest node built since the innermost enclosing select began.
    max_height: u8,
    /// Tokens consumed and nodes built: the parse's work.
    pub(crate) work: u64,
    /// The end of the last token consumed.
    end: u32,
}

/// Append to an arena within the capacity it was given at setup: a full
/// arena is a limit, never growth.
pub(crate) fn put<T>(v: &mut BudgetVec<T>, value: T, at: u32) -> Result<u32, Error> {
    let full = Error::new(
        ErrorKind::Limit,
        at,
        "a schema has at most 65,536 nodes of each kind",
    );
    if v.len() >= NODES {
        return Err(full);
    }
    let id = u32::try_from(v.len()).map_err(|_| Error::new(ErrorKind::Limit, at, "too large"))?;
    v.push_within_capacity(value).map_err(|_| full)?;
    Ok(id)
}

/// Move `pending[from..]` to the end of `arena` as one run.
fn flush<T: Copy>(
    pending: &mut BudgetVec<T>,
    from: usize,
    arena: &mut BudgetVec<T>,
    at: u32,
) -> Result<Run, Error> {
    let start =
        u32::try_from(arena.len()).map_err(|_| Error::new(ErrorKind::Limit, at, "too large"))?;
    let items = pending.get(from..).unwrap_or_default();
    for &item in items {
        put(arena, item, at)?;
    }
    let len =
        u32::try_from(items.len()).map_err(|_| Error::new(ErrorKind::Limit, at, "too large"))?;
    pending.truncate(from);
    Ok(Run { start, len })
}

/// The word a migration's program commands name in place of roles.
pub(crate) const MIGRATION: &str = "migration";

fn count(run_start: usize, now: usize) -> usize {
    now.saturating_sub(run_start)
}

impl<'s, 'a> Parser<'s, 'a> {
    pub(crate) fn new(
        src: &'s [u8],
        a: &'a mut Arenas,
        pending: &'a mut Pending,
    ) -> Result<Self, Error> {
        let mut lex = Lexer::new(src);
        let tok = lex.next()?;
        Ok(Self {
            src,
            lex,
            tok,
            a,
            pending,
            depth: 0,
            max_height: 0,
            work: 1,
            end: 0,
        })
    }

    fn bump(&mut self) -> Result<Token, Error> {
        let t = self.tok;
        self.tok = self.lex.next()?;
        self.work += 1;
        self.end = t.at.saturating_add(t.len);
        Ok(t)
    }

    fn peek(&self) -> Result<Token, Error> {
        let mut lex = self.lex;
        lex.next()
    }

    fn err(&self, kind: ErrorKind, message: &'static str) -> Error {
        Error::new(kind, self.tok.at, message)
    }

    fn text(&self, t: Token) -> &'s [u8] {
        let start = t.at as usize;
        self.src
            .get(start..start.saturating_add(t.len as usize))
            .unwrap_or_default()
    }

    fn is(&self, word: &str) -> bool {
        self.tok.tok == Tok::Ident && self.text(self.tok) == word.as_bytes()
    }

    fn eat(&mut self, word: &str) -> Result<bool, Error> {
        if self.is(word) {
            self.bump()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn expect(&mut self, word: &str, message: &'static str) -> Result<Token, Error> {
        if self.is(word) {
            return self.bump();
        }
        Err(self.err(ErrorKind::Syntax, message))
    }

    fn eat_tok(&mut self, tok: Tok) -> Result<bool, Error> {
        if self.tok.tok == tok {
            self.bump()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn expect_tok(&mut self, tok: Tok, message: &'static str) -> Result<Token, Error> {
        if self.tok.tok == tok {
            return self.bump();
        }
        Err(self.err(ErrorKind::Syntax, message))
    }

    fn ident(&mut self, message: &'static str) -> Result<Name, Error> {
        if self.tok.tok != Tok::Ident {
            return Err(self.err(ErrorKind::Syntax, message));
        }
        let word = self.text(self.tok);
        if RESERVED.iter().any(|r| r.as_bytes() == word) {
            return Err(self.err(ErrorKind::Syntax, "a reserved word cannot be a name"));
        }
        let t = self.bump()?;
        Ok(Name {
            at: t.at,
            len: t.len,
        })
    }

    /// An integer in `min..=max`; out of range is `kind`, with `message`.
    fn int(
        &mut self,
        min: u64,
        max: u64,
        kind: ErrorKind,
        message: &'static str,
    ) -> Result<u64, Error> {
        if self.tok.tok != Tok::Int {
            return Err(self.err(ErrorKind::Syntax, "expected a number"));
        }
        let t = self.tok;
        if t.value < min || t.value > max {
            return Err(Error::new(kind, t.at, message));
        }
        self.bump()?;
        Ok(t.value)
    }

    fn enter(&mut self) -> Result<(), Error> {
        if self.depth >= HEIGHT_MAX as u32 {
            return Err(self.err(ErrorKind::Limit, "nesting deeper than 64"));
        }
        self.depth += 1;
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    pub(crate) fn schema(&mut self) -> Result<Header, Error> {
        self.expect("store", "a schema starts with `store NAME version N;`")?;
        let store = self.ident("expected the store's name")?;
        self.expect("version", "expected `version`")?;
        let version = self.int(1, u64::MAX, ErrorKind::Syntax, "the version is at least 1")?;
        self.expect_tok(Tok::Semi, "expected `;`")?;
        while self.tok.tok != Tok::Eof {
            let at = self.tok.at;
            if self.eat("role")? {
                if self.a.roles.len() >= ROLES {
                    return Err(Error::new(ErrorKind::Limit, at, "at most 16 roles"));
                }
                if self.is(MIGRATION) {
                    return Err(self.err(
                        ErrorKind::Name,
                        "`migration` marks a migration's commands, not a role",
                    ));
                }
                let name = self.ident("expected a role name")?;
                put(&mut self.a.roles, name, at)?;
            } else if self.eat("channel")? {
                if self.a.channels.len() >= CHANNELS {
                    return Err(Error::new(ErrorKind::Limit, at, "at most 64 channels"));
                }
                let name = self.ident("expected a channel name")?;
                put(&mut self.a.channels, name, at)?;
            } else if self.eat("abort")? {
                if self.a.aborts.len() >= ABORTS {
                    return Err(Error::new(ErrorKind::Limit, at, "at most 256 abort codes"));
                }
                let name = self.ident("expected an abort name")?;
                self.expect_tok(Tok::Eq, "expected `=`")?;
                let code = self.int(1, 65_535, ErrorKind::Limit, "an abort code is 1 to 65,535")?;
                let code = u16::try_from(code).unwrap_or(0);
                put(&mut self.a.aborts, Abort { name, code }, at)?;
            } else if self.eat("table")? {
                self.table(at)?;
                continue;
            } else if self.eat("query")? {
                self.statement(at, false)?;
                continue;
            } else if self.eat("command")? {
                self.statement(at, true)?;
                continue;
            } else {
                return Err(self.err(ErrorKind::Syntax, "expected a declaration"));
            }
            self.expect_tok(Tok::Semi, "expected `;`")?;
        }
        Ok(Header { store, version })
    }

    fn table(&mut self, at: u32) -> Result<(), Error> {
        if self.a.tables.len() >= TABLES {
            return Err(Error::new(ErrorKind::Limit, at, "at most 256 tables"));
        }
        let name = self.ident("expected a table name")?;
        let table = u32::try_from(self.a.tables.len()).unwrap_or(u32::MAX);
        let source = put(&mut self.a.sources, source(name, name, None, table), at)?;
        self.expect_tok(Tok::LBrace, "expected `{`")?;
        let columns = self.a.columns.len();
        let indexes = self.a.indexes.len();
        let foreign = self.a.foreign.len();
        let checks = self.a.checks.len();
        let mut primary: Option<Run> = None;
        while self.tok.tok != Tok::RBrace {
            let item = self.tok.at;
            if self.eat("primary")? {
                self.expect("key", "expected `key`")?;
                if primary.is_some() {
                    return Err(Error::new(ErrorKind::Syntax, item, "a second primary key"));
                }
                primary = Some(self.key_parts(
                    PRIMARY_COLUMNS,
                    true,
                    "a primary key has at most 8 columns",
                )?);
            } else if self.eat("foreign")? {
                self.foreign_key(item)?;
            } else if self.is("unique") || self.is("index") || self.is("trigram") {
                if count(indexes, self.a.indexes.len()) >= INDEXES {
                    return Err(self.err(ErrorKind::Limit, "a table has at most 16 indexes"));
                }
                if self.eat("unique")? {
                    self.expect("index", "expected `index`")?;
                    self.index(item, IndexKind::Unique)?;
                } else if self.eat("index")? {
                    self.index(item, IndexKind::Plain)?;
                } else {
                    self.bump()?;
                    self.expect("index", "expected `index`")?;
                    self.trigram(item)?;
                }
            } else if self.eat("check")? {
                self.expect_tok(Tok::LParen, "expected `(`")?;
                let expr = self.expr()?;
                self.expect_tok(Tok::RParen, "expected `)`")?;
                put(&mut self.a.checks, Check { at: item, expr }, item)?;
            } else {
                if count(columns, self.a.columns.len()) >= COLUMNS {
                    return Err(self.err(ErrorKind::Limit, "a table has at most 64 columns"));
                }
                let column = self.column()?;
                put(&mut self.a.columns, column, item)?;
            }
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        self.expect_tok(Tok::RBrace, "expected `,` or `}`")?;
        let primary = primary
            .ok_or_else(|| Error::new(ErrorKind::Key, name.at, "a table needs a primary key"))?;
        let run = |start: usize, now: usize| Run {
            start: start as u32,
            len: count(start, now) as u32,
        };
        let t = Table {
            name,
            at,
            columns: run(columns, self.a.columns.len()),
            primary,
            indexes: run(indexes, self.a.indexes.len()),
            foreign: run(foreign, self.a.foreign.len()),
            checks: run(checks, self.a.checks.len()),
            source,
            key_max: 0,
            row_max: 0,
        };
        put(&mut self.a.tables, t, at)?;
        Ok(())
    }

    fn column(&mut self) -> Result<Column, Error> {
        let name = self.ident("expected a column or a constraint")?;
        let ty = self.column_type()?;
        let nullable = self.eat_tok(Tok::Question)?;
        let default = if self.eat("default")? {
            Some(self.literal()?)
        } else {
            None
        };
        Ok(Column {
            name,
            ty,
            nullable,
            default,
        })
    }

    fn column_type(&mut self) -> Result<Type, Error> {
        let ty = match self.text(self.tok) {
            b"bool" => Type::Bool,
            b"u8" => Type::U8,
            b"u16" => Type::U16,
            b"u32" => Type::U32,
            b"u64" => Type::U64,
            b"i64" => Type::I64,
            b"time" => Type::Time,
            b"blob" => Type::Blob,
            b"bytes" | b"text" if self.tok.tok == Tok::Ident => {
                let text = self.is("text");
                self.bump()?;
                self.expect_tok(Tok::LParen, "expected `(`")?;
                let var = !text && self.eat_tok(Tok::DotDot)?;
                let at = self.tok.at;
                let n = self.int(0, 65_535, ErrorKind::Type, "a bound is 1 to 65,535")?;
                let n = u16::try_from(n).unwrap_or(0);
                let ty = if text {
                    Type::Text(n)
                } else if var {
                    Type::VarBytes(n)
                } else {
                    Type::Bytes(n)
                };
                ty.validate()
                    .map_err(|message| Error::new(ErrorKind::Type, at, message))?;
                self.expect_tok(Tok::RParen, "expected `)`")?;
                return Ok(ty);
            }
            _ => return Err(self.err(ErrorKind::Syntax, "expected a type")),
        };
        if self.tok.tok != Tok::Ident {
            return Err(self.err(ErrorKind::Syntax, "expected a type"));
        }
        self.bump()?;
        Ok(ty)
    }

    fn param_type(&mut self) -> Result<Ty, Error> {
        if self.eat_tok(Tok::LBracket)? {
            let ty = self.column_type()?;
            self.expect_tok(Tok::Semi, "expected `;`")?;
            if self.tok.tok == Tok::Int && self.tok.value == 0 {
                return Err(self.err(ErrorKind::Type, "an array has at least one element"));
            }
            let len = self.int(
                1,
                ARRAY_MAX as u64,
                ErrorKind::Limit,
                "an array has at most 1,024 elements",
            )?;
            self.expect_tok(Tok::RBracket, "expected `]`")?;
            return Ok(Ty::Array {
                ty,
                len: u16::try_from(len).unwrap_or(0),
            });
        }
        let ty = self.column_type()?;
        let nullable = self.eat_tok(Tok::Question)?;
        Ok(Ty::scalar(ty, nullable))
    }

    /// `( name [desc], .. )` into the parts arena.
    fn key_parts(&mut self, max: usize, desc: bool, message: &'static str) -> Result<Run, Error> {
        self.expect_tok(Tok::LParen, "expected `(`")?;
        let start = self.a.parts.len();
        loop {
            if count(start, self.a.parts.len()) >= max {
                return Err(self.err(ErrorKind::Limit, message));
            }
            let at = self.tok.at;
            let name = self.ident("expected a column name")?;
            let desc = desc && self.eat("desc")?;
            put(
                &mut self.a.parts,
                KeyPart {
                    name,
                    column: u32::MAX,
                    desc,
                },
                at,
            )?;
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        self.expect_tok(Tok::RParen, "expected `,` or `)`")?;
        Ok(Run {
            start: start as u32,
            len: count(start, self.a.parts.len()) as u32,
        })
    }

    fn foreign_key(&mut self, at: u32) -> Result<(), Error> {
        self.expect("key", "expected `key`")?;
        let columns = self.key_parts(
            PRIMARY_COLUMNS,
            false,
            "a foreign key has at most 8 columns",
        )?;
        self.expect("references", "expected `references`")?;
        let table_name = self.ident("expected a table name")?;
        let mut cascade = 0;
        if self.eat("on")? {
            self.expect("delete", "expected `delete`")?;
            self.expect("cascade", "expected `cascade`")?;
            self.expect_tok(Tok::LParen, "expected `(`")?;
            cascade = self.int(1, CASCADE_MAX, ErrorKind::Limit, "cascade(N) is 1 to 4,096")?;
            self.expect_tok(Tok::RParen, "expected `)`")?;
        }
        let fk = ForeignKey {
            at,
            columns,
            table_name,
            table: u32::MAX,
            cascade: u32::try_from(cascade).unwrap_or(0),
        };
        put(&mut self.a.foreign, fk, at)?;
        Ok(())
    }

    fn index(&mut self, at: u32, kind: IndexKind) -> Result<(), Error> {
        let name = self.ident("expected an index name")?;
        let parts = self.key_parts(INDEX_COLUMNS, true, "an index has at most 8 columns")?;
        let filter = if self.eat("where")? {
            Some(self.expr()?)
        } else {
            None
        };
        let index = Index {
            name,
            at,
            kind,
            parts,
            filter,
            indexed: KeyPart {
                name: Name::default(),
                column: u32::MAX,
                desc: false,
            },
            key_max: 0,
            value_max: 0,
        };
        put(&mut self.a.indexes, index, at)?;
        Ok(())
    }

    fn trigram(&mut self, at: u32) -> Result<(), Error> {
        let name = self.ident("expected an index name")?;
        self.expect_tok(Tok::LParen, "expected `(`")?;
        let start = self.a.parts.len();
        loop {
            if count(start, self.a.parts.len()) >= INDEX_COLUMNS {
                return Err(self.err(ErrorKind::Limit, "a trigram scope has at most 8 columns"));
            }
            let part = self.tok.at;
            let name = self.ident("expected a scope column")?;
            put(
                &mut self.a.parts,
                KeyPart {
                    name,
                    column: u32::MAX,
                    desc: false,
                },
                part,
            )?;
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        self.expect_tok(Tok::Semi, "expected `;` before the indexed column")?;
        let indexed = self.ident("expected the indexed column")?;
        self.expect_tok(Tok::RParen, "expected `)`")?;
        let index = Index {
            name,
            at,
            kind: IndexKind::Trigram,
            parts: Run {
                start: start as u32,
                len: count(start, self.a.parts.len()) as u32,
            },
            filter: None,
            indexed: KeyPart {
                name: indexed,
                column: u32::MAX,
                desc: false,
            },
            key_max: 0,
            value_max: 0,
        };
        put(&mut self.a.indexes, index, at)?;
        Ok(())
    }

    /// `name, ..` into the names arena; at least one.
    fn name_list(&mut self, message: &'static str) -> Result<Run, Error> {
        let start = self.a.names.len();
        loop {
            let at = self.tok.at;
            let name = self.ident(message)?;
            put(&mut self.a.names, name, at)?;
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        Ok(Run {
            start: start as u32,
            len: count(start, self.a.names.len()) as u32,
        })
    }

    fn statement(&mut self, at: u32, command: bool) -> Result<(), Error> {
        if self.a.statements.len() >= STATEMENTS {
            return Err(Error::new(ErrorKind::Limit, at, "at most 2,048 statements"));
        }
        let name = self.ident("expected a statement name")?;
        self.expect_tok(Tok::LParen, "expected `(`")?;
        let params = self.a.params.len();
        while self.tok.tok != Tok::RParen {
            if count(params, self.a.params.len()) >= PARAMS {
                return Err(self.err(ErrorKind::Limit, "a statement has at most 32 parameters"));
            }
            let p = self.tok.at;
            let name = self.ident("expected a parameter name")?;
            let ty = self.param_type()?;
            put(&mut self.a.params, Param { name, ty }, p)?;
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        self.expect_tok(Tok::RParen, "expected `,` or `)`")?;
        let params = Run {
            start: params as u32,
            len: count(params, self.a.params.len()) as u32,
        };
        self.expect("for", "expected `for` and the roles that may call it")?;
        // `for migration`: a command of a migration's program
        // (DESIGN.md §15), which no role calls.
        let migration = command && self.eat(MIGRATION)?;
        if migration && params.len > 0 {
            return Err(Error::new(
                ErrorKind::Syntax,
                at,
                "a migration command takes no parameters",
            ));
        }
        let role_names = if migration {
            Run::default()
        } else {
            self.name_list("expected a role name")?
        };
        let notify_names = if command && self.eat("notify")? {
            self.name_list("expected a channel name")?
        } else {
            Run::default()
        };
        let body = if command {
            Body::Command(self.block(true)?)
        } else {
            self.expect_tok(Tok::LBrace, "expected `{`")?;
            self.expect("select", "a query is one `select`")?;
            let select = self.select()?;
            self.eat_tok(Tok::Semi)?;
            self.expect_tok(Tok::RBrace, "expected `}`")?;
            Body::Query(select)
        };
        let s = Statement {
            name,
            at,
            params,
            role_names,
            notify_names,
            roles: 0,
            notify: 0,
            body,
            migration,
            end: self.end,
        };
        put(&mut self.a.statements, s, at)?;
        Ok(())
    }

    fn block(&mut self, top: bool) -> Result<Run, Error> {
        self.enter()?;
        self.expect_tok(Tok::LBrace, "expected `{`")?;
        let start = self.a.steps.len();
        loop {
            if self.eat_tok(Tok::RBrace)? {
                break;
            }
            if self.tok.tok == Tok::Eof {
                return Err(self.err(ErrorKind::Syntax, "expected `}`"));
            }
            if self.is("return") {
                if !top {
                    return Err(self.err(ErrorKind::Syntax, "`return` ends a command"));
                }
                let at = self.bump()?.at;
                let items = self.items()?;
                self.expect_tok(Tok::Semi, "expected `;`")?;
                self.step_put(at, StepKind::Return { items, rows: false })?;
                self.expect_tok(Tok::RBrace, "`return` is a command's last step")?;
                break;
            }
            self.step()?;
        }
        if self.a.steps.len() == start {
            return Err(self.err(ErrorKind::Syntax, "an empty block"));
        }
        self.leave();
        Ok(Run {
            start: start as u32,
            len: count(start, self.a.steps.len()) as u32,
        })
    }

    /// Put a step with no children.
    fn step_put(&mut self, at: u32, kind: StepKind) -> Result<u32, Error> {
        let end = u32::try_from(self.a.steps.len() + 1).unwrap_or(u32::MAX);
        put(&mut self.a.steps, Step { kind, at, end }, at)
    }

    /// Close a step whose children were put after it.
    fn step_close(&mut self, id: u32) {
        let end = u32::try_from(self.a.steps.len()).unwrap_or(u32::MAX);
        if let Some(step) = self.a.steps.get_mut(id as usize) {
            step.end = end;
        }
    }

    fn step(&mut self) -> Result<(), Error> {
        let at = self.tok.at;
        if self.eat("require")? {
            let one = if self.eat("one")? {
                true
            } else if self.eat("none")? {
                false
            } else {
                return Err(self.err(ErrorKind::Syntax, "expected `one` or `none`"));
            };
            let source = self.single_source(true)?;
            let filter = if self.eat("where")? {
                Some(self.expr()?)
            } else {
                None
            };
            let scan = self.scan()?;
            self.expect("else", "expected `else` and an abort code")?;
            let code_name = self.ident("expected an abort code")?;
            self.expect_tok(Tok::Semi, "expected `;`")?;
            let kind = StepKind::Require {
                one,
                source,
                filter,
                scan,
                code_name,
                code: 0,
            };
            self.step_put(at, kind)?;
        } else if self.eat("let")? {
            let name = self.ident("expected a name")?;
            self.expect_tok(Tok::Eq, "expected `=`")?;
            let id = self.step_put(at, StepKind::Let { name, select: None })?;
            if self.eat("select")? {
                let select = self.select()?;
                if let Some(step) = self.a.steps.get_mut(id as usize) {
                    step.kind = StepKind::Let {
                        name,
                        select: Some(select),
                    };
                }
            } else if self.is("insert") || self.is("update") || self.is("delete") {
                self.dml()?;
            } else {
                return Err(self.err(
                    ErrorKind::Syntax,
                    "a let takes a select, insert, update or delete",
                ));
            }
            self.expect_tok(Tok::Semi, "expected `;`")?;
            self.step_close(id);
        } else if self.eat("for")? {
            let var = self.ident("expected a loop variable")?;
            let ordinal = if self.eat_tok(Tok::Comma)? {
                Some(self.ident("expected an ordinal name")?)
            } else {
                None
            };
            self.expect("in", "expected `in`")?;
            let (over_name, over_param) = if self.tok.tok == Tok::Param {
                let t = self.bump()?;
                (param_name(t), true)
            } else {
                (self.ident("expected an array parameter or a let")?, false)
            };
            let kind = StepKind::For {
                var,
                ordinal,
                over_name,
                over_param,
                over: Over::Unresolved,
            };
            let id = self.step_put(at, kind)?;
            self.block(false)?;
            self.step_close(id);
        } else if self.is("insert") || self.is("update") || self.is("delete") {
            self.dml()?;
            self.expect_tok(Tok::Semi, "expected `;`")?;
        } else {
            return Err(self.err(ErrorKind::Syntax, "expected a step"));
        }
        Ok(())
    }

    /// A statement's one table, with its access path when `path` allows
    /// one.
    fn single_source(&mut self, path: bool) -> Result<u32, Error> {
        let at = self.tok.at;
        let name = self.ident("expected a table name")?;
        let path = if path { self.using()? } else { None };
        put(&mut self.a.sources, source(name, name, path, u32::MAX), at)
    }

    /// `using INDEX`.
    fn using(&mut self) -> Result<Option<Name>, Error> {
        if self.eat("using")? {
            return Ok(Some(self.ident("expected an index name")?));
        }
        Ok(None)
    }

    fn dml(&mut self) -> Result<(), Error> {
        let at = self.tok.at;
        if self.eat("insert")? {
            let source = self.single_source(false)?;
            self.expect_tok(Tok::LParen, "expected `(` and the columns")?;
            let mut names = [Name::default(); COLUMNS];
            let mut n = 0;
            loop {
                let name = self.ident("expected a column name")?;
                let slot = names
                    .get_mut(n)
                    .ok_or_else(|| self.err(ErrorKind::Limit, "a table has at most 64 columns"))?;
                *slot = name;
                n += 1;
                if !self.eat_tok(Tok::Comma)? {
                    break;
                }
            }
            self.expect_tok(Tok::RParen, "expected `,` or `)`")?;
            self.expect("values", "expected `values`")?;
            self.expect_tok(Tok::LParen, "expected `(`")?;
            let start = self.a.assigns.len();
            for (i, &name) in names.iter().take(n).enumerate() {
                if i > 0 {
                    self.expect_tok(Tok::Comma, "fewer values than columns")?;
                }
                let value = self.expr()?;
                put(
                    &mut self.a.assigns,
                    Assign {
                        name,
                        column: u32::MAX,
                        value,
                    },
                    name.at,
                )?;
            }
            self.expect_tok(Tok::RParen, "more values than columns")?;
            let values = Run {
                start: start as u32,
                len: count(start, self.a.assigns.len()) as u32,
            };
            let conflict = if self.eat("on")? {
                self.expect("conflict", "expected `conflict`")?;
                if self.eat("ignore")? {
                    Conflict::Ignore
                } else if self.eat("update")? {
                    self.expect("set", "expected `set`")?;
                    Conflict::Update(self.assigns()?)
                } else {
                    return Err(self.err(ErrorKind::Syntax, "expected `ignore` or `update`"));
                }
            } else {
                Conflict::Abort
            };
            let returning = self.returning()?;
            self.step_put(
                at,
                StepKind::Insert {
                    source,
                    values,
                    conflict,
                    returning,
                },
            )?;
        } else if self.eat("update")? {
            let source = self.single_source(true)?;
            self.expect("set", "expected `set`")?;
            let set = self.assigns()?;
            let bounds = self.bounds()?;
            let returning = self.returning()?;
            self.step_put(
                at,
                StepKind::Update {
                    source,
                    set,
                    bounds,
                    returning,
                },
            )?;
        } else {
            self.expect("delete", "expected a step")?;
            self.expect("from", "expected `from`")?;
            let source = self.single_source(true)?;
            let bounds = self.bounds()?;
            let returning = self.returning()?;
            self.step_put(
                at,
                StepKind::Delete {
                    source,
                    bounds,
                    returning,
                },
            )?;
        }
        Ok(())
    }

    fn assigns(&mut self) -> Result<Run, Error> {
        let start = self.a.assigns.len();
        loop {
            let name = self.ident("expected a column name")?;
            self.expect_tok(Tok::Eq, "expected `=`")?;
            let value = self.expr()?;
            put(
                &mut self.a.assigns,
                Assign {
                    name,
                    column: u32::MAX,
                    value,
                },
                name.at,
            )?;
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        Ok(Run {
            start: start as u32,
            len: count(start, self.a.assigns.len()) as u32,
        })
    }

    fn returning(&mut self) -> Result<Run, Error> {
        if self.eat("returning")? {
            return self.items();
        }
        Ok(Run::default())
    }

    fn scan(&mut self) -> Result<u32, Error> {
        if self.eat("scan")? {
            let m = self.int(1, SCAN_MAX, ErrorKind::Limit, "scan M is 1 to 65,536")?;
            return Ok(u32::try_from(m).unwrap_or(0));
        }
        Ok(0)
    }

    fn limit(&mut self) -> Result<u32, Error> {
        if self.eat("limit")? {
            let n = self.int(1, LIMIT_MAX, ErrorKind::Limit, "limit N is 1 to 4,096")?;
            return Ok(u32::try_from(n).unwrap_or(0));
        }
        Ok(0)
    }

    fn bounds(&mut self) -> Result<Bounds, Error> {
        let filter = if self.eat("where")? {
            Some(self.expr()?)
        } else {
            None
        };
        let mut order = Order::None;
        if self.eat("order")? {
            self.expect("by", "expected `by`")?;
            self.expect("key", "the only order is `key` or `key desc`")?;
            order = if self.eat("desc")? {
                Order::KeyDesc
            } else {
                Order::Key
            };
        }
        let limit = self.limit()?;
        let scan = self.scan()?;
        Ok(Bounds {
            filter,
            order,
            limit,
            scan,
        })
    }

    /// `expr [as name], ..` through the pending stack, since an item's
    /// subselect puts items of its own.
    fn items(&mut self) -> Result<Run, Error> {
        let from = self.pending.items.len();
        let at = self.tok.at;
        loop {
            if count(from, self.pending.items.len()) >= ITEMS {
                return Err(self.err(ErrorKind::Limit, "at most 64 items"));
            }
            let expr = self.expr()?;
            let name = if self.eat("as")? {
                Some(self.ident("expected a name")?)
            } else {
                None
            };
            put(&mut self.pending.items, Item { expr, name }, at)?;
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        flush(&mut self.pending.items, from, &mut self.a.items, at)
    }

    /// The rest of a select, after `select`.
    fn select(&mut self) -> Result<u32, Error> {
        let at = self.tok.at;
        let mut count = false;
        let mut items = Run::default();
        if self.is("count") && self.peek()?.tok == Tok::LParen {
            self.bump()?;
            self.bump()?;
            self.expect_tok(Tok::Star, "expected `count(*)`")?;
            self.expect_tok(Tok::RParen, "expected `)`")?;
            count = true;
        } else {
            items = self.items()?;
        }
        self.expect("from", "expected `from`")?;
        let from = self.pending.sources.len();
        loop {
            let s = self.tok.at;
            let table_name = self.ident("expected a table name")?;
            let alias = if self.eat("as")? {
                self.ident("expected an alias")?
            } else {
                table_name
            };
            let path = self.using()?;
            let mut source = source(table_name, alias, path, u32::MAX);
            if count_sources(from, self.pending.sources.len()) > 0 {
                // A join's own bounds precede its `on`, so bounds after
                // the last `on` are the select's.
                source.limit = self.limit()?;
                source.scan = self.scan()?;
                self.expect("on", "expected `on`")?;
                source.on = Some(self.expr()?);
            }
            put(&mut self.pending.sources, source, s)?;
            if !self.eat("join")? {
                break;
            }
        }
        let sources = flush(&mut self.pending.sources, from, &mut self.a.sources, at)?;
        let bounds = self.bounds()?;
        let select = Select {
            at,
            count,
            items,
            sources,
            bounds,
        };
        put(&mut self.a.selects, select, at)
    }

    fn literal(&mut self) -> Result<u32, Error> {
        let at = self.tok.at;
        let kind = match self.tok.tok {
            Tok::Int => ExprKind::Int(self.tok.value),
            Tok::Str => ExprKind::Str(Name {
                at,
                len: self.tok.len,
            }),
            Tok::Bytes => ExprKind::Bytes(Name {
                at,
                len: self.tok.len,
            }),
            Tok::Minus => {
                self.bump()?;
                return self.negative(at);
            }
            Tok::Ident if self.is("true") => ExprKind::Bool(true),
            Tok::Ident if self.is("false") => ExprKind::Bool(false),
            Tok::Ident if self.is("null") => ExprKind::Null,
            _ => return Err(self.err(ErrorKind::Syntax, "expected a literal")),
        };
        self.bump()?;
        self.node(kind, at, 1)
    }

    fn negative(&mut self, at: u32) -> Result<u32, Error> {
        if self.tok.tok != Tok::Int {
            return Err(self.err(ErrorKind::Syntax, "`-` applies to a number"));
        }
        let magnitude = self.tok.value;
        if magnitude > 1 << 63 {
            return Err(self.err(ErrorKind::Limit, "number too large"));
        }
        self.bump()?;
        self.node(ExprKind::NegInt(magnitude), at, 1)
    }

    fn height(&self, id: u32) -> u8 {
        self.a.exprs.get(id as usize).map_or(0, |e| e.height)
    }

    fn node(&mut self, kind: ExprKind, at: u32, height: u8) -> Result<u32, Error> {
        if height > HEIGHT_MAX {
            return Err(Error::new(
                ErrorKind::Limit,
                at,
                "an expression taller than 64",
            ));
        }
        self.max_height = self.max_height.max(height);
        self.work += 1;
        let e = Expr {
            kind,
            at,
            height,
            ty: Ty::Unknown,
            res: Res::None,
        };
        put(&mut self.a.exprs, e, at)
    }

    fn binary(&mut self, op: BinOp, left: u32, right: u32, at: u32) -> Result<u32, Error> {
        let height = self.height(left).max(self.height(right)).saturating_add(1);
        self.node(ExprKind::Binary { op, left, right }, at, height)
    }

    pub(crate) fn expr(&mut self) -> Result<u32, Error> {
        self.enter()?;
        let e = self.or();
        self.leave();
        e
    }

    /// Count one more operand of a flat chain.
    fn operand(&self, n: &mut usize) -> Result<(), Error> {
        *n += 1;
        if *n > CHAIN_MAX {
            return Err(self.err(ErrorKind::Limit, "at most 64 operands in a chain"));
        }
        Ok(())
    }

    fn or(&mut self) -> Result<u32, Error> {
        let mut left = self.and()?;
        let mut n = 1;
        while self.is("or") {
            self.operand(&mut n)?;
            let at = self.bump()?.at;
            let right = self.and()?;
            left = self.binary(BinOp::Or, left, right, at)?;
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<u32, Error> {
        let mut left = self.not()?;
        let mut n = 1;
        while self.is("and") {
            self.operand(&mut n)?;
            let at = self.bump()?.at;
            let right = self.not()?;
            left = self.binary(BinOp::And, left, right, at)?;
        }
        Ok(left)
    }

    fn not(&mut self) -> Result<u32, Error> {
        if self.is("not") {
            let at = self.bump()?.at;
            self.enter()?;
            let inner = self.not();
            self.leave();
            let inner = inner?;
            let height = self.height(inner).saturating_add(1);
            return self.node(ExprKind::Not(inner), at, height);
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<u32, Error> {
        let left = self.sum()?;
        let at = self.tok.at;
        let op = match self.tok.tok {
            Tok::Eq => Some(BinOp::Eq),
            Tok::Ne => Some(BinOp::Ne),
            Tok::Lt => Some(BinOp::Lt),
            Tok::Le => Some(BinOp::Le),
            Tok::Gt => Some(BinOp::Gt),
            Tok::Ge => Some(BinOp::Ge),
            _ if self.is("contains") => Some(BinOp::Contains),
            _ => None,
        };
        if let Some(op) = op {
            self.bump()?;
            let right = self.sum()?;
            return self.binary(op, left, right, at);
        }
        let height = self.height(left).saturating_add(1);
        if self.eat("is")? {
            let negated = self.eat("not")?;
            self.expect("null", "expected `null`")?;
            return self.node(
                ExprKind::IsNull {
                    operand: left,
                    negated,
                },
                at,
                height,
            );
        }
        if self.is("not") || self.is("in") {
            let negated = self.eat("not")?;
            self.expect("in", "expected `in`")?;
            if self.tok.tok == Tok::Param {
                let t = self.bump()?;
                let array = self.node(ExprKind::Param(param_name(t)), t.at, 1)?;
                let kind = ExprKind::InParam {
                    operand: left,
                    array,
                    negated,
                };
                return self.node(kind, at, height);
            }
            self.expect_tok(Tok::LParen, "expected `(` or an array parameter")?;
            let (list, tallest) = self.expr_list(Tok::RParen)?;
            let kind = ExprKind::InList {
                operand: left,
                list,
                negated,
            };
            return self.node(kind, at, height.max(tallest.saturating_add(1)));
        }
        Ok(left)
    }

    fn sum(&mut self) -> Result<u32, Error> {
        let mut left = self.primary()?;
        let mut n = 1;
        loop {
            let op = match self.tok.tok {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => return Ok(left),
            };
            self.operand(&mut n)?;
            let at = self.bump()?.at;
            let right = self.primary()?;
            left = self.binary(op, left, right, at)?;
        }
    }

    /// Expressions separated by commas up to `close`, consumed, through
    /// the pending stack; returns the run and the tallest member.
    fn expr_list(&mut self, close: Tok) -> Result<(Run, u8), Error> {
        let from = self.pending.exprs.len();
        let at = self.tok.at;
        let mut tallest = 0;
        loop {
            let e = self.expr()?;
            tallest = tallest.max(self.height(e));
            put(&mut self.pending.exprs, e, at)?;
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        self.expect_tok(close, "expected `,` or `)`")?;
        let run = flush(&mut self.pending.exprs, from, &mut self.a.lists, at)?;
        Ok((run, tallest))
    }

    fn primary(&mut self) -> Result<u32, Error> {
        let at = self.tok.at;
        match self.tok.tok {
            Tok::Int | Tok::Str | Tok::Bytes | Tok::Minus => self.literal(),
            Tok::Param => {
                let t = self.bump()?;
                self.node(ExprKind::Param(param_name(t)), at, 1)
            }
            Tok::LParen => {
                self.bump()?;
                self.paren(at)
            }
            Tok::Ident if self.is("true") || self.is("false") || self.is("null") => self.literal(),
            Tok::Ident if self.is("case") => {
                self.bump()?;
                self.case(at)
            }
            Tok::Ident if self.is("exists") => {
                self.bump()?;
                self.expect_tok(Tok::LParen, "expected `(`")?;
                self.expect("select", "expected `select`")?;
                let saved = self.max_height;
                self.max_height = 0;
                let select = self.select()?;
                let inner = self.max_height;
                self.max_height = saved;
                self.exists_select(select)?;
                self.expect_tok(Tok::RParen, "expected `)`")?;
                self.node(ExprKind::Exists(select), at, inner.saturating_add(1))
            }
            Tok::Ident => {
                let name = self.ident("expected an expression")?;
                if self.tok.tok == Tok::LParen {
                    return self.function(name);
                }
                if self.eat_tok(Tok::Dot)? {
                    let field = self.ident("expected a column name")?;
                    let kind = ExprKind::Ref {
                        qualifier: Some(name),
                        name: field,
                    };
                    return self.node(kind, at, 1);
                }
                self.node(
                    ExprKind::Ref {
                        qualifier: None,
                        name,
                    },
                    at,
                    1,
                )
            }
            _ => Err(self.err(ErrorKind::Syntax, "expected an expression")),
        }
    }

    /// `exists` is a lookup with limit 1: no count, order or limit.
    fn exists_select(&self, id: u32) -> Result<(), Error> {
        let Some(s) = self.a.selects.get(id as usize) else {
            return Ok(());
        };
        let refusal = if s.count {
            "`exists` takes no count"
        } else if s.bounds.order != Order::None {
            "`exists` takes no order"
        } else if s.bounds.limit != 0 {
            "`exists` takes no limit"
        } else {
            return Ok(());
        };
        Err(Error::new(ErrorKind::Syntax, s.at, refusal))
    }

    /// After `(`: a parenthesized expression, or a row of several.
    fn paren(&mut self, at: u32) -> Result<u32, Error> {
        let first = self.expr()?;
        if self.eat_tok(Tok::RParen)? {
            return Ok(first);
        }
        if self.tok.tok != Tok::Comma {
            return Err(self.err(ErrorKind::Syntax, "expected `,` or `)`"));
        }
        self.bump()?;
        let from = self.pending.exprs.len();
        put(&mut self.pending.exprs, first, at)?;
        let mut tallest = self.height(first);
        loop {
            if count(from, self.pending.exprs.len()) >= ROW_VALUES {
                return Err(self.err(ErrorKind::Limit, "a row has at most 16 values"));
            }
            let e = self.expr()?;
            tallest = tallest.max(self.height(e));
            put(&mut self.pending.exprs, e, at)?;
            if !self.eat_tok(Tok::Comma)? {
                break;
            }
        }
        self.expect_tok(Tok::RParen, "expected `,` or `)`")?;
        let run = flush(&mut self.pending.exprs, from, &mut self.a.lists, at)?;
        self.node(ExprKind::Row(run), at, tallest.saturating_add(1))
    }

    fn case(&mut self, at: u32) -> Result<u32, Error> {
        let from = self.pending.exprs.len();
        let mut tallest = 0;
        while self.eat("when")? {
            let cond = self.expr()?;
            self.expect("then", "expected `then`")?;
            let value = self.expr()?;
            tallest = tallest.max(self.height(cond)).max(self.height(value));
            put(&mut self.pending.exprs, cond, at)?;
            put(&mut self.pending.exprs, value, at)?;
        }
        if count(from, self.pending.exprs.len()) == 0 {
            return Err(self.err(ErrorKind::Syntax, "expected `when`"));
        }
        let otherwise = if self.eat("else")? {
            let e = self.expr()?;
            tallest = tallest.max(self.height(e));
            Some(e)
        } else {
            None
        };
        self.expect("end", "expected `end`")?;
        let arms = flush(&mut self.pending.exprs, from, &mut self.a.lists, at)?;
        self.node(
            ExprKind::Case { arms, otherwise },
            at,
            tallest.saturating_add(1),
        )
    }

    fn function(&mut self, name: Name) -> Result<u32, Error> {
        let at = name.at;
        let word = self.src.get(name.range()).unwrap_or_default();
        self.bump()?;
        match word {
            b"len" => {
                let inner = self.expr()?;
                self.expect_tok(Tok::RParen, "expected `)`")?;
                let height = self.height(inner).saturating_add(1);
                self.node(ExprKind::Len(inner), at, height)
            }
            b"coalesce" => {
                let (list, tallest) = self.expr_list(Tok::RParen)?;
                if list.len < 2 {
                    return Err(Error::new(
                        ErrorKind::Syntax,
                        at,
                        "coalesce takes two or more values",
                    ));
                }
                self.node(ExprKind::Coalesce(list), at, tallest.saturating_add(1))
            }
            b"now" | b"caller" => {
                self.expect_tok(Tok::RParen, "expected `)`")?;
                let kind = if word == b"now" {
                    ExprKind::Now
                } else {
                    ExprKind::Caller
                };
                self.node(kind, at, 1)
            }
            _ => Err(Error::new(ErrorKind::Syntax, at, "unknown function")),
        }
    }
}

fn source(table_name: Name, alias: Name, path: Option<Name>, table: u32) -> Source {
    Source {
        table_name,
        alias,
        table,
        path,
        index: PRIMARY_PATH,
        on: None,
        limit: 0,
        scan: 0,
    }
}

fn count_sources(from: usize, now: usize) -> usize {
    now.saturating_sub(from)
}

/// A `$name` token's name, without the `$`.
fn param_name(t: Token) -> Name {
    Name {
        at: t.at.saturating_add(1),
        len: t.len.saturating_sub(1),
    }
}
