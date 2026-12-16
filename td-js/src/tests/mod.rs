//! The parser's tests: fixtures citing the sections they hold, a printer
//! for round trips, and seeded generators.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod async_fn;
mod async_generators;
mod async_iterator;
mod bigint;
mod binary;
mod bindings;
mod builtins;
mod classes;
mod collections;
mod date;
mod early;
mod exec;
mod generate;
mod generators;
mod grammar;
mod heap;
mod interp;
mod iterator_helpers;
mod module_graph;
mod modules;
mod mutator;
mod promises;
mod proxy;
mod proxy_calls;
mod reflect;
pub(crate) mod run;
mod set_methods;
#[path = "../../../td-unicode/examples/support/unicode_inputs.rs"]
pub(crate) mod unicode_inputs;
use unicode_inputs::sha256;
mod test262;
mod tree;
mod typed;
mod value;
mod weak_collections;

use crate::{parse_script, Ast, Kind, NodeId, ParseError, ParseErrorKind, ParseOptions, Scratch};
use td_alloc::Budget;

pub(crate) struct Parsed {
    pub source: String,
    pub ast: Ast,
    pub root: NodeId,
    pub work: crate::Work,
}

/// A fixed hash key, as a host's random bits would be.
pub(crate) const KEY: [u64; 2] = [0x5EED_0000_0000_0001, 0x5EED_0000_0000_0002];

pub(crate) fn options(strict: bool) -> ParseOptions {
    ParseOptions {
        strict,
        hash_key: KEY,
    }
}

pub(crate) fn budget() -> Budget {
    Budget::new(512 << 20).unwrap()
}

pub(crate) fn parse_with(src: &str, options: ParseOptions) -> Result<Parsed, ParseError> {
    let budget = budget();
    let mut ast = Ast::new(&budget).unwrap();
    let mut scratch = Scratch::new(&budget).unwrap();
    let root = parse_script(src.as_bytes(), &options, &mut ast, &mut scratch)?;
    Ok(Parsed {
        source: src.to_string(),
        ast,
        root,
        work: scratch.work(),
    })
}

pub(crate) fn parse(src: &str) -> Result<Parsed, ParseError> {
    parse_with(src, options(false))
}

#[track_caller]
pub(crate) fn ok(src: &str) -> Parsed {
    match parse(src) {
        Ok(p) => p,
        Err(e) => panic!(
            "{src:?}: {:?} ({}) at {:?}",
            e.kind,
            e.kind.message(),
            src.get(e.span.start as usize..e.span.end as usize)
        ),
    }
}

#[track_caller]
pub(crate) fn err(src: &str) -> ParseErrorKind {
    match parse(src) {
        Ok(p) => panic!("{src:?} parsed: {}", tree::dump(&p, p.root)),
        Err(e) => e.kind,
    }
}

/// The whole script as an S-expression, statements after `(script`.
#[track_caller]
pub(crate) fn tree(src: &str) -> String {
    let p = ok(src);
    tree::dump(&p, p.root)
}

/// The expression of a script that is one ExpressionStatement.
#[track_caller]
pub(crate) fn expr(src: &str) -> String {
    let p = ok(src);
    let Kind::Script { body, .. } = p.ast.node(p.root).unwrap().kind else {
        panic!("no script");
    };
    let stmts = p.ast.list(body);
    assert_eq!(stmts.len(), 1, "{src:?}: {}", tree::dump(&p, p.root));
    let Kind::Expression(e) = p.ast.node(stmts[0]).unwrap().kind else {
        panic!("{src:?} is not an expression: {}", tree::dump(&p, p.root));
    };
    tree::dump(&p, e)
}
