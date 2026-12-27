//! Oracles for the schema module (DESIGN.md §19): the section 13 example
//! and td-mta's store validate; every rule refuses its case; keys, rows
//! and limits at and one past their bounds; seeded mutations never panic
//! and do linear work; parsing allocates only at setup.

use super::*;

/// DESIGN.md §13's example, verbatim: update it with the document.
const EXAMPLE: &str = include_str!("example.tdb");

const MTA: &str = include_str!("mta.tdb");

/// Room for any schema's arenas.
fn budget() -> Budget {
    limited_budget(usize::MAX)
}

fn limited_budget(attempts: usize) -> Budget {
    Budget::with_reservation_limit(64 << 20, attempts).unwrap()
}

fn ok(src: &str) -> Schema<'_> {
    match Schema::parse(src.as_bytes(), &budget()) {
        Ok(s) => s,
        Err(e) => panic!("refused at {e} ({:?}): {:?}", e.kind, near(src, e.offset)),
    }
}

fn near(src: &str, offset: u32) -> &str {
    let at = (offset as usize).min(src.len());
    let end = (at + 40).min(src.len());
    src.get(at..end).unwrap_or("")
}

fn refused(src: &str) -> Error {
    match Schema::parse(src.as_bytes(), &budget()) {
        Ok(_) => panic!("accepted: {src}"),
        Err(e) => e,
    }
}

/// A store with one role, channel, abort and table to build cases on.
const BASE: &str = "store s version 1; role r; role q; channel c; abort a = 1;
table t { id bytes(16), v u64, w u32, s text(64)?, b bool, x blob,
          n u8?, primary key (id), }
table u { id bytes(16), t bytes(16), v u64, primary key (id, t),
          foreign key (t) references t, index by_t (t), }
";

fn with(decls: &str) -> String {
    format!("{BASE}{decls}")
}

#[test]
fn the_design_example_validates() {
    let s = ok(EXAMPLE);
    assert_eq!(s.store(), "mail");
    assert_eq!(s.version(), 47);
    assert_eq!(s.statement("changes_page"), Some(0));
    assert_eq!(s.statement("rename"), Some(1));
    assert_eq!(s.statement("nothing"), None);
    assert_eq!(s.role("relay"), Some(1));
    assert_eq!(s.channel("relay_wake"), Some(0));
    let rename = s.statements()[1];
    assert_eq!(rename.roles, 0b01);
    assert_eq!(rename.notify, 0b1);
    assert_eq!(s.statements()[0].roles, 0b01);

    // `changed = seq` reads the let; `n` is the ordinal; `box` the
    // array element; `return seq` the let's rows.
    let res_of = |text: &str| {
        s.exprs()
            .iter()
            .filter(|e| matches!(e.kind, ExprKind::Ref { name, .. } if s.text(name) == text))
            .map(|e| (e.res, e.ty))
            .collect::<Vec<_>>()
    };
    assert!(res_of("seq").iter().any(
        |(r, ty)| matches!(r, Res::Let { item: 0, .. }) && *ty == Ty::scalar(Type::U64, false)
    ));
    assert!(res_of("seq")
        .iter()
        .any(|(r, _)| matches!(r, Res::Rows { .. })));
    assert!(res_of("n")
        .iter()
        .all(|(r, ty)| matches!(r, Res::Ordinal { .. }) && *ty == Ty::scalar(Type::U32, false)));
    assert!(res_of("box")
        .iter()
        .all(|(r, ty)| matches!(r, Res::Loop { item: None, .. })
            && *ty == Ty::scalar(Type::Bytes(16), false)));
    // Every reference and parameter resolved, every expression typed.
    for e in s.exprs() {
        if matches!(e.kind, ExprKind::Ref { .. } | ExprKind::Param(_)) {
            assert_ne!(e.res, Res::None, "{:?}", near(EXAMPLE, e.at));
        }
        if !matches!(e.res, Res::Rows { .. }) {
            assert_ne!(e.ty, Ty::Unknown, "{:?}", near(EXAMPLE, e.at));
        }
    }
    let mailboxes = s.tables()[s.table("mailboxes").unwrap() as usize];
    assert_eq!(mailboxes.key_max, 32);
    let by_role = s.indexes()[mailboxes.indexes.start as usize + 1];
    // account 16, role 64 + NUL + null marker, id suffix 16.
    assert_eq!(by_role.key_max, 16 + 66 + 16);
    assert_eq!(by_role.value_max, 16);
    let fk = s.foreign_keys()[mailboxes.foreign.start as usize + 1];
    assert_eq!(fk.table, s.table("mailboxes").unwrap());
}

#[test]
fn the_mta_store_validates() {
    let s = ok(MTA);
    assert_eq!(s.tables().len(), 16);
    assert_eq!(s.statements().len(), 19);
    for (i, st) in s.statements().iter().enumerate() {
        assert_eq!(s.statement(s.text(st.name)), Some(i as u16));
    }
    let anchors = s.tables()[s.table("thread_anchors").unwrap() as usize];
    assert_eq!(anchors.key_max, 1037);
    assert_eq!(s.indexes()[anchors.indexes.start as usize].key_max, 1037);
    let imports = s.tables()[s.table("imports").unwrap() as usize];
    assert_eq!(imports.key_max, 16 + 16 + 1 + 32);
    let search = s.tables()[s.table("search").unwrap() as usize];
    let trigram = s.indexes()[search.indexes.start as usize];
    assert_eq!(trigram.kind, IndexKind::Trigram);
    assert_eq!(trigram.key_max, 16);
    let receive = s.statements()[s.statement("receive").unwrap() as usize];
    assert_eq!(receive.notify, 0b11);
    assert_eq!(
        s.statements()[s.statement("certificate").unwrap() as usize].roles,
        0b011
    );
    for e in s.exprs() {
        if matches!(e.kind, ExprKind::Ref { .. } | ExprKind::Param(_)) {
            assert_ne!(e.res, Res::None, "{:?}", near(MTA, e.at));
        }
    }
    // `using` resolves to the index named; a source without it reads
    // by the primary key.
    let page = s.statements()[s.statement("mailbox_page").unwrap() as usize];
    let Body::Query(select) = page.body else {
        panic!("a query")
    };
    let sources = s.selects()[select as usize].sources;
    let m = s.sources()[sources.start as usize];
    assert_eq!(s.text(s.indexes()[m.index as usize].name), "by_mailbox");
    assert_eq!(s.sources()[sources.start as usize + 1].index, PRIMARY_PATH);
    assert!(s
        .exprs()
        .iter()
        .any(|e| matches!(e.kind, ExprKind::Caller) && e.ty == Ty::scalar(Type::Text(64), false)));
    let mut out = [0u8; 8];
    let lit = s
        .exprs()
        .iter()
        .find_map(|e| match e.kind {
            ExprKind::Str(n) => Some(n),
            _ => None,
        })
        .unwrap();
    assert_eq!(s.string_value(lit, &mut out), Some(0));
}

/// The expressions of `kind`'s shape, with their type and resolution.
fn typed<'a>(s: &'a Schema<'_>, f: impl Fn(&ExprKind) -> bool + 'a) -> Vec<(Ty, Res)> {
    s.exprs()
        .iter()
        .filter(|e| f(&e.kind))
        .map(|e| (e.ty, e.res))
        .collect()
}

#[test]
fn inferred_types_and_resolutions() {
    // coalesce: the wider bound, null only when every value can be.
    let src =
        with("query k(a text(8)?, c text(64)) for r { select coalesce($a, $c) from t limit 1 }");
    let s = ok(&src);
    let co = typed(&s, |k| matches!(k, ExprKind::Coalesce(_)));
    assert_eq!(co[0].0, Ty::scalar(Type::Text(64), false));
    let src =
        with("query k(a u8?) for r { select coalesce($a, n), coalesce(n, 1) from t limit 1 }");
    let s = ok(&src);
    let co = typed(&s, |k| matches!(k, ExprKind::Coalesce(_)));
    assert_eq!(co[0].0, Ty::scalar(Type::U8, true));
    assert_eq!(co[1].0, Ty::scalar(Type::U8, false));
    // case: null without `else`, or when an arm can be.
    let src = with(
        "query k() for r { select case when b then v end, \
         case when b then v else 1 end, case when b then n else 1 end from t limit 1 }",
    );
    let s = ok(&src);
    let cases = typed(&s, |k| matches!(k, ExprKind::Case { .. }));
    assert_eq!(
        cases.iter().map(|c| c.0).collect::<Vec<_>>(),
        [
            Ty::scalar(Type::U64, true),
            Ty::scalar(Type::U64, false),
            Ty::scalar(Type::U8, true)
        ]
    );
    // and/or: null when an operand can be, in items and in `where`.
    let src = with(
        "query k() for r { select n = 1 and b, b or b, b or n = 1 from t \
         where n = 1 and b limit 1 }",
    );
    let s = ok(&src);
    let logic = typed(&s, |k| {
        matches!(
            k,
            ExprKind::Binary {
                op: BinOp::And | BinOp::Or,
                ..
            }
        )
    });
    assert_eq!(
        logic.iter().map(|c| c.0).collect::<Vec<_>>(),
        [
            Ty::scalar(Type::Bool, true),
            Ty::scalar(Type::Bool, false),
            Ty::scalar(Type::Bool, true),
            Ty::scalar(Type::Bool, true)
        ]
    );
    // A correlated exists: a bare name the inner table shares with the
    // outer is the inner's; a qualified one is the source named.
    let src = with(
        "query k() for r { select id from t as o where exists(select id from u as i \
         where v = 1 and i.t = o.id) limit 1 }",
    );
    let s = ok(&src);
    let alias = |r: Res| match r {
        Res::Column { source, .. } => s.text(s.sources()[source as usize].alias),
        _ => "",
    };
    let named = |name: &str, q: Option<&str>| {
        s.exprs()
            .iter()
            .find(|e| match e.kind {
                ExprKind::Ref { qualifier, name: n } => {
                    s.text(n) == name && qualifier.map(|q| s.text(q)) == q
                }
                _ => false,
            })
            .map(|e| alias(e.res))
            .unwrap()
    };
    assert_eq!(named("v", None), "i");
    assert_eq!(named("t", Some("i")), "i");
    assert_eq!(named("id", Some("o")), "o");
    // Only a query that lists rows has a limit to them.
    for (query, limit) in [
        ("select v from u limit 3", Some(3)),
        ("select count(*) from u limit 1", None),
    ] {
        let src = with(&format!("query k() for r {{ {query} }}"));
        let s = ok(&src);
        assert_eq!(s.limit(s.statement("k").unwrap()), limit, "{query}");
    }
    // Joins keep their own bounds, before `on`, and paths.
    let src = with(
        "query k(p bytes(16)) for r { select a.v from t as a join u as b using by_t \
         limit 4 scan 16 on b.t = a.id where a.id = $p limit 8 }",
    );
    let s = ok(&src);
    let from = s.selects()[0].sources.start as usize;
    let (a, b) = (s.sources()[from], s.sources()[from + 1]);
    assert_eq!((b.limit, b.scan), (4, 16));
    assert_eq!(s.text(s.indexes()[b.index as usize].name), "by_t");
    assert_eq!(s.selects()[0].bounds.limit, 8);
    assert_eq!((a.limit, a.index), (0, PRIMARY_PATH));
    // Bounds after the last `on` are the select's.
    let src = with(
        "query k() for r { select a.id from t as a join u as b on b.t = a.id limit 7 scan 9 }",
    );
    let s = ok(&src);
    let b = s.sources()[s.selects()[0].sources.start as usize + 1];
    assert_eq!((b.limit, b.scan), (0, 0));
    assert_eq!(
        (s.selects()[0].bounds.limit, s.selects()[0].bounds.scan),
        (7, 9)
    );
    // A let's 1,024 rows hold through a join.
    let e = refused(&with(
        "command k() for r { let z = select a.id from t as a join u as b on b.t = a.id \
         limit 2000; return z; }",
    ));
    assert_eq!(e.message, "a let holds at most 1,024 rows");
    // `using` resolves to the index named, not the first.
    let src = with(
        "table v { id u8, a u8, b u8, primary key (id), index ia (a), index ib (b) } \
         query k() for r { select id from v using ib limit 1 }",
    );
    let s = ok(&src);
    let v = s.sources()[s.selects()[0].sources.start as usize];
    assert_eq!(s.text(s.indexes()[v.index as usize].name), "ib");
}

#[test]
fn literal_values_decode() {
    let src = with(
        "query q() for r { select id from t where s = 'it''s' and id = x'000102030405060708090a0b0c0d0e0f' }",
    );
    let s = ok(&src);
    let mut out = [0u8; 16];
    let mut seen = 0;
    for e in s.exprs() {
        match e.kind {
            ExprKind::Str(n) => {
                assert_eq!(s.string_value(n, &mut out), Some(4));
                assert_eq!(&out[..4], b"it's");
                seen += 1;
            }
            ExprKind::Bytes(n) => {
                assert_eq!(s.bytes_value(n, &mut out), Some(16));
                assert_eq!(out[15], 15);
                seen += 1;
            }
            _ => {}
        }
    }
    assert_eq!(seen, 2);
}

/// Every rule refuses its case: (declarations after BASE, kind, message).
const REFUSALS: &[(&str, ErrorKind, &str)] = &[
    // Syntax.
    ("table v { id u8, id2 u8, primary key (id), primary key (id2) }", ErrorKind::Syntax, "a second primary key"),
    ("table select { id u8, primary key (id) }", ErrorKind::Syntax, "a reserved word cannot be a name"),
    ("view v;", ErrorKind::Syntax, "expected a declaration"),
    ("command k() for r { }", ErrorKind::Syntax, "an empty block"),
    ("command k() for r { return 1; delete from t; }", ErrorKind::Syntax, "`return` is a command's last step"),
    ("command k(p [u8; 2]) for r { for e in $p { return e; } }", ErrorKind::Syntax, "`return` ends a command"),
    ("query k() for r { select id from t where nope(v) }", ErrorKind::Syntax, "unknown function"),
    ("command k() for r { insert t (id, v) values (x'00'); }", ErrorKind::Syntax, "fewer values than columns"),
    ("command k() for r { insert t (id) values (x'00', 1); }", ErrorKind::Syntax, "more values than columns"),
    ("query k() for r { select id from t order by v }", ErrorKind::Syntax, "the only order is `key` or `key desc`"),
    ("query k() for r { select id from t join u }", ErrorKind::Syntax, "expected `on`"),
    ("query k() for r { select id from t where exists(select count(*) from u) }", ErrorKind::Syntax, "`exists` takes no count"),
    ("query k() for r { select id from t where exists(select id from u order by key) }", ErrorKind::Syntax, "`exists` takes no order"),
    ("query k() for r { select id from t where exists(select id from u limit 1) }", ErrorKind::Syntax, "`exists` takes no limit"),
    ("query k() for r { select id from t using }", ErrorKind::Syntax, "expected an index name"),
    ("query k() for r { select id from t where coalesce(v) }", ErrorKind::Syntax, "coalesce takes two or more values"),
    ("table v { id u8 }", ErrorKind::Key, "a table needs a primary key"),
    // Names.
    ("role r;", ErrorKind::Name, "a role declared twice"),
    ("channel c;", ErrorKind::Name, "a channel declared twice"),
    ("abort a = 2;", ErrorKind::Name, "an abort declared twice"),
    ("abort z = 1;", ErrorKind::Name, "an abort code declared twice"),
    ("table t { id u8, primary key (id) }", ErrorKind::Name, "a table declared twice"),
    ("table v { id u8, id u16, primary key (id) }", ErrorKind::Name, "a column declared twice"),
    ("table v { id u8, primary key (id), index i (id), index i (id) }", ErrorKind::Name, "an index declared twice"),
    ("query k() for r { select id from t limit 1 } query k() for r { select id from t limit 1 }", ErrorKind::Name, "a statement declared twice"),
    ("query k(p u8, p u8) for r { select id from t limit 1 }", ErrorKind::Name, "a parameter declared twice"),
    ("table v { id u8, primary key (nope) }", ErrorKind::Name, "unknown column"),
    ("table v { id u8, primary key (id), foreign key (id) references nope }", ErrorKind::Name, "unknown table"),
    ("query k() for r { select id from nope limit 1 }", ErrorKind::Name, "unknown table"),
    ("query k() for nope { select id from t limit 1 }", ErrorKind::Name, "unknown role"),
    ("query k() for r, r { select id from t limit 1 }", ErrorKind::Name, "named twice"),
    ("command k() for r notify nope { delete from t; }", ErrorKind::Name, "unknown channel"),
    ("command k() for r { require one t else nope; }", ErrorKind::Name, "unknown abort code"),
    ("query k() for r { select id from t where id = $nope }", ErrorKind::Name, "unknown parameter"),
    ("query k() for r { select nope from t limit 1 }", ErrorKind::Name, "unknown name"),
    ("query k() for r { select t.nope from t limit 1 }", ErrorKind::Name, "unknown column"),
    ("query k() for r { select z.id from t limit 1 }", ErrorKind::Name, "unknown table or name"),
    ("query k() for r { select id from t join u on u.t = t.id limit 1 }", ErrorKind::Name, "an ambiguous column; qualify it"),
    ("query k() for r { select t.id from t join t on v = 1 limit 1 }", ErrorKind::Name, "two sources of one name; use `as`"),
    ("query k() for r { select a.id from t as a join u as b on b.t = a.id and c.id = a.id join t as c on c.id = a.id limit 1 }", ErrorKind::Name, "unknown table or name"),
    ("command k() for r { let v = select v from t limit 1; delete from t where v = 1; }", ErrorKind::Name, "a name both a column and bound; rename one"),
    ("command k() for r { let z = select v from t limit 1; let z = select v from t limit 1; delete from t; }", ErrorKind::Name, "a name already bound in this command"),
    ("command k(p [u8; 2]) for r { for e, e in $p { delete from t; } }", ErrorKind::Name, "a name already bound in this command"),
    ("command k(p [u8; 2]) for r { for e in $p { delete from t where id = e.id; } }", ErrorKind::Name, "a value without fields"),
    ("command k() for r { let z = select v from t limit 2; for e in z { delete from t where w = e.nope; } }", ErrorKind::Name, "no such field"),
    ("command k() for r { for e in nope { delete from t; } }", ErrorKind::Name, "unknown name"),
    ("table v { id u8, primary key (id), check (id = $p) }", ErrorKind::Name, "a parameter outside a statement"),
    ("command k() for r { update t set nope = 1; }", ErrorKind::Name, "unknown column"),
    ("command k() for r { update t set v = 1, v = 2; }", ErrorKind::Name, "a column assigned twice"),
    // Item names of a let, and names across lookups.
    ("command k() for r { let z = select v, v from t limit 1; return z.v; }", ErrorKind::Name, "two items of one name in a let"),
    ("command k() for r { let z = select v as q, w as q from t limit 1; return z.q; }", ErrorKind::Name, "two items of one name in a let"),
    ("command k() for r { let z = update t set w = 1 returning v, w as v; return z.v; }", ErrorKind::Name, "two items of one name in a let"),
    ("command k() for r { let z = select v from t limit 1; let y = select z.v from t as z limit 1; return y; }", ErrorKind::Name, "a name both a source and bound; rename one"),
    ("query k() for r { select id from t as a where exists(select id from u as a) limit 1 }", ErrorKind::Name, "an alias already in scope"),
    ("query k() for r { select id from t where exists(select id from t) limit 1 }", ErrorKind::Name, "an alias already in scope"),
    ("command k() for r { let z = select v from t limit 2; return z as q; }", ErrorKind::Name, "a returned let takes no alias"),
    ("command k(p bytes(16)) for r { insert u (id, t, v) values ($p, $p, v); }", ErrorKind::Name, "unknown name"),
    ("query k() for r { select id from t using nope limit 1 }", ErrorKind::Name, "unknown index"),
    ("table v { id u8, a u8, b u8, primary key (id), index ia (a), index ib (b) } query k() for r { select id from v using nope limit 1 }", ErrorKind::Name, "unknown index"),
    ("query k() for r { select id from t as a where exists(select id from u as b where exists(select id from u as a)) limit 1 }", ErrorKind::Name, "an alias already in scope"),
    ("query k() for r { select id from u using by_t join t using by_t on t.id = u.t limit 1 }", ErrorKind::Name, "unknown index"),
    ("command k() for r { delete from t using by_t; }", ErrorKind::Name, "unknown index"),
    // Types.
    ("table v { id bytes(0), primary key (id) }", ErrorKind::Type, "bytes(N) is 1 to 1,024"),
    ("table v { id bytes(1025), primary key (id) }", ErrorKind::Type, "bytes(N) is 1 to 1,024"),
    ("table v { id u8, s text(0), primary key (id) }", ErrorKind::Type, "a bound is 1 to 65,535"),
    ("table v { id u8, s bytes(..65536), primary key (id) }", ErrorKind::Type, "a bound is 1 to 65,535"),
    ("query k(p [u8; 0]) for r { select id from t limit 1 }", ErrorKind::Type, "an array has at least one element"),
    ("table v { id u8, primary key (id), check (id = 256) }", ErrorKind::Type, "an integer literal out of its type's range"),
    ("table v { id i64, primary key (id), check (id > -9223372036854775808) }", ErrorKind::Type, "__accepted__"),
    ("table v { id u8, primary key (id), check (id > -1) }", ErrorKind::Type, "a negative literal for an unsigned type"),
    ("query k() for r { select id from t where v = w }", ErrorKind::Type, "a comparison of two types"),
    ("query k() for r { select id from t where v = null }", ErrorKind::Type, "compare with null using `is null`"),
    ("query k() for r { select id from t where 1 = 1 }", ErrorKind::Type, "an operation on two literals"),
    ("query k() for r { select id from t where v = 'x' }", ErrorKind::Type, "a string where no text is expected"),
    ("query k() for r { select id from t where s = 'x' and id = x'00' }", ErrorKind::Type, "a bytes literal of another length"),
    ("query k() for r { select id from t where v + w = 1 }", ErrorKind::Type, "`+` and `-` take two integers of one type"),
    ("query k() for r { select id from t where s + s = s }", ErrorKind::Type, "`+` and `-` take two integers of one type"),
    ("query k() for r { select id from t where v }", ErrorKind::Type, "expected a condition"),
    ("query k() for r { select id from t where (v, w) > (1) }", ErrorKind::Type, "a row only appears in a comparison"),
    ("query k() for r { select id from t where (v, w) > (1, 2, 3) }", ErrorKind::Type, "rows of different lengths"),
    ("query k() for r { select (v, w) from t limit 1 }", ErrorKind::Type, "a row only appears in a comparison"),
    ("query k() for r { select id from t where x < x }", ErrorKind::Type, "blobs compare only for equality"),
    ("query k(p text(8)) for r { select id from t where s = 'x' and $p contains $p }", ErrorKind::Type, "`contains` searches a text or blob column"),
    ("query k(p u8) for r { select id from t where s contains $p }", ErrorKind::Type, "`contains` takes a text term, or for a blob a text or bytes term"),
    ("query k(p bytes(..8)) for r { select id from t where s contains $p }", ErrorKind::Type, "`contains` takes a text term, or for a blob a text or bytes term"),
    ("query k(p bytes(..8)) for r { select id from t where x contains $p limit 1 }", ErrorKind::Type, "__accepted__"),
    ("query k(p text(8)) for r { select count(*) from t where s contains $p limit 9 }", ErrorKind::Type, "a `count` discards the candidates `contains` returns, which the caller verifies"),
    ("query k() for r { select id from t where x contains x'00ff11' and x contains 'abc' limit 1 }", ErrorKind::Type, "__accepted__"),
    ("query k() for r { select id from t where s contains x'00ff11' limit 1 }", ErrorKind::Type, "a bytes literal where no bytes are expected"),
    ("query k(p text(8)) for r { select id from u where not exists(select id from t where s contains $p) limit 1 }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("query k(p text(8)) for r { select id from u where exists(select id from t where s contains $p) limit 1 }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("command k(p text(8)) for r { delete from u where exists(select id from t where s contains $p); }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("command k(p text(8)) for r { let z = select id from t where s contains $p limit 2; return z; }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("command k(p text(8)) for r { require one t where s contains $p else a; }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("query k(p text(8)) for r { select id from t where b and (v = 1 and s contains $p) limit 1 }", ErrorKind::Type, "__accepted__"),
    ("query k(p text(8)) for r { select id from t where not s contains $p limit 1 }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("query k(p text(8)) for r { select id from t where b or s contains $p limit 1 }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("query k(p text(8)) for r { select s contains $p from t limit 1 }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("query k(p text(8)) for r { select id from t join u on s contains $p where v = 1 limit 1 }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("command k(p text(8)) for r { update t set b = s contains $p; }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("command k(p text(8)) for r { delete from t where s contains $p; }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("table v { id u8, s text(8), primary key (id), check (s contains 'ab') }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("table v { id u8, s text(8), primary key (id), index i (id) where s contains 'ab' }", ErrorKind::Type, "`contains` is a top-level conjunct of a query's `where`"),
    ("query k() for r { select id from t where null limit 1 }", ErrorKind::Type, "null only where a nullable value is expected"),
    ("query k() for r { select id from t where v + null = v limit 1 }", ErrorKind::Type, "null only where a nullable value is expected"),
    ("query k() for r { select id from t where v in (null) limit 1 }", ErrorKind::Type, "null only where a nullable value is expected"),
    ("command k() for r { update t set v = null; }", ErrorKind::Type, "null only where a nullable value is expected"),
    ("command k() for r { update t set n = null, s = coalesce(s, null); }", ErrorKind::Type, "__accepted__"),
    ("table v { id u8, w u8 default null, primary key (id) }", ErrorKind::Type, "null only where a nullable value is expected"),
    ("table v { id u8, w u8? default null, primary key (id) }", ErrorKind::Type, "__accepted__"),
    ("table v { id u8, s text(4), primary key (id), check (s != 'it''s') }", ErrorKind::Type, "__accepted__"),
    ("table v { id u8, s text(4), primary key (id), check (s != 'it''s!') }", ErrorKind::Type, "a string longer than its column's bound"),
    ("table v { id i64, primary key (id), check (id < 9223372036854775807) }", ErrorKind::Type, "__accepted__"),
    ("table v { id i64, primary key (id), check (id < 9223372036854775808) }", ErrorKind::Type, "an integer literal out of its type's range"),
    ("table v { id time, primary key (id), check (id < 9223372036854775808) }", ErrorKind::Type, "an integer literal out of its type's range"),
    ("query k() for r { select id from t where len(v) = 1 }", ErrorKind::Type, "len() takes text, bytes or an array"),
    ("query k(p [u8; 2]) for r { select id from t where v in $p }", ErrorKind::Type, "`in $p` takes an array of the same type"),
    ("query k() for r { select id from t where 1 in (v) }", ErrorKind::Type, "the left of `in` needs a type"),
    ("query k() for r { select id from t where null is null }", ErrorKind::Type, "`null is null`"),
    ("query k() for r { select coalesce(v, w) from t limit 1 }", ErrorKind::Type, "values of two types"),
    ("query k() for r { select case when b then 1 else 2 end from t limit 1 }", ErrorKind::Type, "an integer literal needs a typed operand"),
    ("query k() for r { select 1 from t limit 1 }", ErrorKind::Type, "an integer literal needs a typed operand"),
    ("table v { id u8, primary key (id), check (now() > now()) }", ErrorKind::Type, "a row predicate sees the row alone"),
    ("table v { id u8, primary key (id), index i (id) where caller() = 'r' }", ErrorKind::Type, "a row predicate sees the row alone"),
    ("table v { id u8, primary key (id), check (exists(select id from t)) }", ErrorKind::Type, "a row predicate sees the row alone"),
    ("command k(p u64?) for r { update t set v = $p; }", ErrorKind::Type, "a nullable value for a non-null column"),
    ("command k(p bytes(16)) for r { let z = select x from t where id = $p; update t set x = z where id = $p; }", ErrorKind::Type, "a blob column takes a blob parameter or null"),
    ("command k(p bytes(16)) for r { update t set x = coalesce(x, x) where id = $p; }", ErrorKind::Type, "a blob column takes a blob parameter or null"),
    ("command k(p bytes(16), q blob) for r { update t set x = $q where id = $p; }", ErrorKind::Type, "__accepted__"),
    ("command k(p text(65)) for r { update t set s = $p; }", ErrorKind::Type, "a value of another type or a wider bound than the column"),
    ("command k(p u32) for r { update t set v = $p; }", ErrorKind::Type, "a value of another type or a wider bound than the column"),
    ("command k() for r { insert t (id) values (x'000102030405060708090a0b0c0d0e0f'); }", ErrorKind::Type, "an insert omits a non-null column without a default"),
    ("table v { id u8, w u8 default 256, primary key (id) }", ErrorKind::Type, "an integer literal out of its type's range"),
    ("command k() for r { let z = select v, w from t limit 1; update t set v = z; }", ErrorKind::Type, "a let used as a value has one column"),
    ("command k(p u8) for r { for e in $p { delete from t; } }", ErrorKind::Type, "`for` iterates an array or a let"),
    ("command k(p [u8; 2]) for r { for e, i in $p { for f in i { delete from t; } } }", ErrorKind::Type, "`for` iterates an array or a let"),
    ("command k() for r { let z = delete from t where v = 1; }", ErrorKind::Type, "a let of a write needs `returning`"),
    ("table v { id u8, n u64, primary key (id), trigram index g (id; n) }", ErrorKind::Type, "a trigram index is on text or blob"),
    ("table v { id bytes(16), t u8, primary key (id), foreign key (t) references t }", ErrorKind::Type, "a foreign key column's type differs from the referenced column's"),
    ("query k(p [text(8); 2]) for r { select id from t where $p contains s }", ErrorKind::Type, "`contains` takes one value"),
    ("query k(p [u8; 2]) for r { select id from t where $p in (n) }", ErrorKind::Type, "`in` takes one value"),
    ("query k(p [u32; 2]) for r { select id from t where w in ($p) }", ErrorKind::Type, "`in` takes values"),
    ("query k(p [u8; 2]) for r { select id from t where $p is null }", ErrorKind::Type, "`is null` takes one value"),
    ("query k(p [u8; 2]) for r { select id from t where $p = $p }", ErrorKind::Type, "an operand is one value"),
    ("query k(p [u8; 2]) for r { select $p from t limit 1 }", ErrorKind::Type, "an item is one value"),
    ("query k(p [u8; 2]) for r { select coalesce($p, $p) from t limit 1 }", ErrorKind::Type, "a value is one value"),
    ("command k(p [u32; 2]) for r { update t set w = $p; }", ErrorKind::Type, "a column holds one value"),
    ("query k() for r { select id from t where v = x'00' }", ErrorKind::Type, "a bytes literal where no bytes are expected"),
    ("query k() for r { select id from t where b = 1 }", ErrorKind::Type, "an integer literal where another type is expected"),
    ("query k() for r { select id from t where s = '12345678901234567890123456789012345678901234567890123456789012345' }", ErrorKind::Type, "a string longer than its column's bound"),
    ("query k() for r { select null from t limit 1 }", ErrorKind::Type, "null only where a nullable value is expected"),
    ("query k() for r { select coalesce(null, null) from t limit 1 }", ErrorKind::Type, "null needs a typed context"),
    ("command k() for r { let z = select count(*) from t limit 1; update t set w = z.n; }", ErrorKind::Name, "a count has no fields"),
    ("table v { primary key (id) }", ErrorKind::Key, "a table needs a column"),
    ("query k() for r { delete from t }", ErrorKind::Syntax, "a query is one `select`"),
    ("query k() for r { select id from t where v = -v }", ErrorKind::Syntax, "`-` applies to a number"),
    ("table v { id i64, primary key (id), check (id > -9223372036854775809) }", ErrorKind::Limit, "number too large"),
    ("command k() for r { let z = 1; }", ErrorKind::Syntax, "a let takes a select, insert, update or delete"),
    // Keys.
    ("table v { id u8?, primary key (id) }", ErrorKind::Key, "a primary key column cannot be null"),
    ("table v { id u8, primary key (id, id) }", ErrorKind::Key, "a column named twice in one key"),
    ("command k(p bytes(16)) for r { update t set id = $p; }", ErrorKind::Key, "`set` cannot change a primary key column"),
    ("command k(p bytes(16), q blob) for r { insert t (id, v, w, b, x) values ($p, 1, 1, true, $q) on conflict update set id = $p; }", ErrorKind::Key, "`set` cannot change a primary key column"),
    ("table v { id u8, s text(8), primary key (id), trigram index g (id; s) } query k() for r { select id from v using g limit 1 }", ErrorKind::Key, "a trigram index is not an access path"),
    ("table v { id u8, s text(8), primary key (id), trigram index g (s; s) }", ErrorKind::Key, "the indexed column is in the scope"),
    ("table v { id u8, f u8, b blob, primary key (id), trigram index g (f; b) }", ErrorKind::Key, "a blob's trigram scope is primary key columns"),
    ("table v { id u8, f u8, b blob, primary key (id), trigram index g (id, f; b) }", ErrorKind::Key, "a blob's trigram scope is primary key columns"),
    ("table v { id u8, f u8, b blob, primary key (f, id), trigram index g (f; b) } command k(p u8, q blob) for r { update v set b = $q where id = $p; insert v (id, f, b) values ($p, 1, $q) on conflict update set b = $q; }", ErrorKind::Key, "__accepted__"),
    ("table v { id u8, f u8, s text(8), primary key (id), trigram index g (f; s) } command k(p u8) for r { update v set f = 1 where id = $p; }", ErrorKind::Key, "__accepted__"),
    ("table v { id u8, a bytes(16), b bytes(16), primary key (id), foreign key (a, b) references t }", ErrorKind::Key, "a foreign key names as many columns as the referenced primary key"),
    ("table v { id u8, a bytes(16), primary key (id), foreign key (a) references t }", ErrorKind::Key, "a foreign key's columns must lead the primary key or an index"),
    ("table v { id u8, a bytes(16), primary key (id), index i (a) where id > 1, foreign key (a) references t }", ErrorKind::Key, "a foreign key's columns must lead the primary key or an index"),
    ("table v { id u8, a bytes(16), primary key (id), index i (id, a), foreign key (a) references t }", ErrorKind::Key, "a foreign key's columns must lead the primary key or an index"),
];

#[test]
fn every_rule_refuses_its_case() {
    for &(decls, kind, message) in REFUSALS {
        let src = with(decls);
        if message == "__accepted__" {
            ok(&src);
            continue;
        }
        let e = refused(&src);
        assert_eq!((e.kind, e.message), (kind, message), "{decls}");
        assert!(e.offset as usize <= src.len());
    }
    // The base itself is valid, so each refusal is its declaration's.
    ok(BASE);
    let e = refused("table t { id u8, primary key (id) }");
    assert_eq!(e.message, "a schema starts with `store NAME version N;`");
    let e = refused("store s version 0;");
    assert_eq!(e.message, "the version is at least 1");
}

#[test]
fn errors_carry_line_and_column() {
    let src = "store s version 1;\n  -- é\n  table t { id u8, primary key (nope) }";
    let e = refused(src);
    assert_eq!(e.kind, ErrorKind::Name);
    assert_eq!((e.line, e.column), (3, 33));
    assert_eq!(&src[e.offset as usize..][..4], "nope");
    assert_eq!(e.to_string(), "3:33: unknown column");
    // Columns count characters, not bytes; tokens are checked first.
    let e = refused("store s version 1;\n-- é\n'é' @");
    assert_eq!(
        (e.message, e.line, e.column),
        ("unexpected character", 3, 5)
    );
    let e = refused("store s version 1; é");
    assert_eq!((e.kind, e.line, e.column), (ErrorKind::Syntax, 1, 20));
    let e = Schema::parse(b"store s version 1; \xff", &budget())
        .err()
        .unwrap();
    assert_eq!((e.message, e.offset), ("not UTF-8", 19));
    let e = Schema::parse(b"store s version 1;\x01", &budget())
        .err()
        .unwrap();
    assert_eq!((e.message, e.offset), ("a control character", 18));
    let e = Schema::parse(b"store s version 1;\r\n", &budget())
        .err()
        .unwrap();
    assert_eq!(
        (e.message, e.offset, e.column),
        ("a control character", 18, 19)
    );
}

fn pk_table(columns: &str, key: &str) -> String {
    format!("store s version 1; table k {{ {columns}, primary key ({key}) }}")
}

#[test]
fn keys_at_and_one_past_1120_bytes() {
    // text(N) encodes N + 1; bytes(..N) 2N + 2; a nullable column one more.
    ok(&pk_table("a text(1119)", "a"));
    let e = refused(&pk_table("a text(1120)", "a"));
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Key, "a primary key over 1,120 bytes")
    );
    ok(&pk_table("a bytes(..559)", "a"));
    refused(&pk_table("a bytes(..560)", "a"));
    ok(&pk_table("a bytes(1024), b bytes(96)", "a, b"));
    refused(&pk_table("a bytes(1024), b bytes(97)", "a, b"));
    // A secondary index carries the primary key suffix.
    let index = |n: u32, nullable: &str, kind: &str| {
        format!(
            "store s version 1; table k {{ id bytes(16), s text({n}){nullable}, \
             primary key (id), {kind} i (s) }}"
        )
    };
    ok(&index(1103, "", "index"));
    let e = refused(&index(1104, "", "index"));
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Key, "an index key over 1,120 bytes")
    );
    ok(&index(1102, "?", "index"));
    refused(&index(1103, "?", "index"));
    // A unique index over non-null columns has no suffix in its key...
    ok(&index(1119, "", "unique index"));
    refused(&index(1120, "", "unique index"));
    // ...but carries it when a column can be null.
    ok(&index(1102, "?", "unique index"));
    refused(&index(1103, "?", "unique index"));
    // The suffix is only the key columns the index lacks.
    ok("store s version 1; table k { a text(1103), b bytes(16), \
        primary key (a, b), index i (b, a) }");
    // Descending columns are the same length.
    ok(&pk_table("a text(1119)", "a desc"));
    let src = index(1103, "", "index");
    let s = ok(&src);
    assert_eq!(s.indexes()[0].key_max, 1120);
    assert_eq!(s.indexes()[0].value_max, 0);
    let src = index(1119, "", "unique index");
    let s = ok(&src);
    assert_eq!(
        (s.indexes()[0].key_max, s.indexes()[0].value_max),
        (1120, 16)
    );
}

#[test]
fn rows_and_trigram_scopes_at_and_one_past_their_bounds() {
    // A row: format u16, a bitmap byte, then text(N) as N + 2.
    ok(&pk_table("id u8, s text(65531)", "id"));
    let e = refused(&pk_table("id u8, s text(65532)", "id"));
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Key, "a row value over 64 KiB")
    );
    let src = pk_table("id u8, s text(65531)", "id");
    let s = ok(&src);
    assert_eq!(s.tables()[0].row_max, 65_536);
    let trigram = |scope: &str| {
        format!(
            "store s version 1; table k {{ id u8, a {scope}, d text(64), \
             primary key (id), trigram index g (a; d) }}"
        )
    };
    ok(&trigram("bytes(128)"));
    ok(&trigram("text(127)"));
    let e = refused(&trigram("text(128)"));
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Key, "a trigram scope over 128 bytes")
    );
    refused(&trigram("bytes(128)?"));
}

/// `n` repetitions of `f(i)`.
fn repeat(n: usize, f: impl Fn(usize) -> String) -> String {
    (0..n).map(f).collect::<Vec<_>>().join("")
}

fn limit(at: &str, over: &str, message: &str) {
    ok(at);
    let e = refused(over);
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Limit, message),
        "{}",
        &over[..over.len().min(200)]
    );
}

#[test]
fn limits_at_and_one_past() {
    let tables = |n| {
        format!(
            "store s version 1;{}",
            repeat(n, |i| format!("table t{i} {{ id u8, primary key (id) }}"))
        )
    };
    limit(&tables(256), &tables(257), "at most 256 tables");
    let columns = |n| {
        pk_table(
            repeat(n, |i| format!("c{i} u8, ")).trim_end_matches(", "),
            "c0",
        )
    };
    limit(&columns(64), &columns(65), "a table has at most 64 columns");
    let indexes = |n| {
        pk_table(
            &format!("id u8{}", repeat(n, |i| format!(", index i{i} (id)"))),
            "id",
        )
    };
    limit(&indexes(16), &indexes(17), "a table has at most 16 indexes");
    let wide = |n, key: &dyn Fn(usize) -> String| {
        pk_table(
            repeat(9, |i| format!("c{i} u8, ")).trim_end_matches(", "),
            &key(n),
        )
    };
    let names = |n: usize| {
        (0..n)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    limit(
        &wide(8, &names),
        &wide(9, &names),
        "a primary key has at most 8 columns",
    );
    let index_cols = |n: usize| {
        format!(
            "store s version 1; table k {{ {}, primary key (c0), index i ({}) }}",
            repeat(9, |i| format!("c{i} u8, ")).trim_end_matches(", "),
            names(n)
        )
    };
    limit(
        &index_cols(8),
        &index_cols(9),
        "an index has at most 8 columns",
    );
    let nine = repeat(9, |i| format!("c{i} u8, "));
    let nine = nine.trim_end_matches(", ");
    let fk = |key: &str, n: usize| {
        format!(
            "store s version 1; table k {{ {nine}, primary key ({key}) }} \
             table f {{ {nine}, primary key ({key}), foreign key ({}) references k }}",
            names(n)
        )
    };
    ok(&fk(&names(8), 8));
    let e = refused(&fk("c0", 9));
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Limit, "a foreign key has at most 8 columns")
    );
    let scope = |n: usize| {
        format!(
            "store s version 1; table k {{ {nine}, d text(8), primary key (c0), \
             trigram index g ({}; d) }}",
            names(n)
        )
    };
    limit(
        &scope(8),
        &scope(9),
        "a trigram scope has at most 8 columns",
    );
    let statements = |n| {
        with(&repeat(n, |i| {
            format!("query q{i}() for r {{ select id from t limit 1 }}\n")
        }))
    };
    limit(
        &statements(2048),
        &statements(2049),
        "at most 2,048 statements",
    );
    let roles = |n| format!("store s version 1;{}", repeat(n, |i| format!("role r{i};")));
    limit(&roles(16), &roles(17), "at most 16 roles");
    let channels = |n| {
        format!(
            "store s version 1;{}",
            repeat(n, |i| format!("channel c{i};"))
        )
    };
    limit(&channels(64), &channels(65), "at most 64 channels");
    let aborts = |n| {
        format!(
            "store s version 1;{}",
            repeat(n, |i| format!("abort a{i} = {};", i + 1))
        )
    };
    limit(&aborts(256), &aborts(257), "at most 256 abort codes");
    limit(
        "store s version 1; abort a = 65535;",
        "store s version 1; abort a = 65536;",
        "an abort code is 1 to 65,535",
    );
    let params = |n| {
        with(&format!(
            "query q({}) for r {{ select id from t limit 1 }}",
            repeat(n, |i| format!("p{i} u8, ")).trim_end_matches(", ")
        ))
    };
    limit(
        &params(32),
        &params(33),
        "a statement has at most 32 parameters",
    );
    let array = |n| {
        with(&format!(
            "query q(p [u8; {n}]) for r {{ select id from t where w in $p limit 1 }}"
        ))
    };
    let e = refused(&array(1));
    assert_eq!(e.message, "`in $p` takes an array of the same type");
    let array = |n| {
        with(&format!(
            "query q(p [u32; {n}]) for r {{ select id from t where w in $p limit 1 }}"
        ))
    };
    limit(
        &array(1024),
        &array(1025),
        "an array has at most 1,024 elements",
    );
    let clause = |c: &str| with(&format!("query q() for r {{ select id from t {c} }}"));
    limit(
        &clause("limit 4096"),
        &clause("limit 4097"),
        "limit N is 1 to 4,096",
    );
    limit(
        &clause("limit 1 scan 65536"),
        &clause("limit 1 scan 65537"),
        "scan M is 1 to 65,536",
    );
    let e = refused(&clause("limit 0"));
    assert_eq!(e.kind, ErrorKind::Limit);
    let cascade = |n| {
        with(&format!(
            "table v {{ id bytes(16), primary key (id), foreign key (id) references t on delete cascade({n}) }}"
        ))
    };
    limit(&cascade(4096), &cascade(4097), "cascade(N) is 1 to 4,096");
    let count = |n| {
        with(&format!(
            "command q() for r {{ let z = select count(*) from t limit {n}; return z; }}"
        ))
    };
    limit(&count(4096), &count(4097), "limit N is 1 to 4,096");
    let let_rows = |n| {
        with(&format!(
            "command q() for r {{ let z = select v from t limit {n}; return z; }}"
        ))
    };
    limit(
        &let_rows(1024),
        &let_rows(1025),
        "a let holds at most 1,024 rows",
    );
    let joins = |n| {
        with(&format!(
            "query q() for r {{ select t0.id from t as t0{} limit 1 }}",
            repeat(n, |i| format!(
                " join t as t{} on t{}.id = t{i}.id",
                i + 1,
                i + 1
            ))
        ))
    };
    limit(&joins(4), &joins(5), "lookups nest at most 4 deep");
    // `exists` is a lookup too.
    let nested = |n| {
        let mut e = String::from("b");
        for _ in 0..n {
            e = format!("exists(select id from t as e{n} where {e})", n = e.len());
        }
        with(&format!(
            "query q() for r {{ select id from t where {e} limit 1 }}"
        ))
    };
    limit(&nested(4), &nested(5), "lookups nest at most 4 deep");
    let binds = |n| {
        with(&format!(
            "command q() for r {{ {} delete from t; }}",
            repeat(n, |i| format!("let l{i} = select v from t limit 1; "))
        ))
    };
    limit(&binds(64), &binds(65), "at most 64 names in scope at once");
    let row = |n| {
        with(&format!(
            "query q() for r {{ select id from t where ({}) = ({}) limit 1 }}",
            repeat(n, |_| "v, ".into()).trim_end_matches(", "),
            repeat(n, |_| "v, ".into()).trim_end_matches(", ")
        ))
    };
    limit(&row(16), &row(17), "a row has at most 16 values");
    let items = |n| {
        with(&format!(
            "command q() for r {{ let z = select {} from t limit 1; return z.v; }}",
            repeat(n, |i| format!("v as v{i}, ")).trim_end_matches(", ")
        ))
    };
    let e = refused(&items(64));
    assert_eq!(e.message, "no such field");
    let items = |n| {
        with(&format!(
            "command q() for r {{ let z = select {} from t limit 1; return z.v0; }}",
            repeat(n, |i| format!("v as v{i}, ")).trim_end_matches(", ")
        ))
    };
    limit(&items(64), &items(65), "at most 64 items");
    // Syntactic nesting: the predicate and each `not` is one level.
    let nots = |n| {
        pk_table(
            "id u8, b bool",
            &format!("id), check ({}b", "not ".repeat(n)),
        )
    };
    limit(&nots(63), &nots(64), "nesting deeper than 64");
    let parens = |n| {
        pk_table(
            "id u8, b bool",
            &format!("id), check ({}b{}", "(".repeat(n), ")".repeat(n)),
        )
    };
    limit(&parens(63), &parens(64), "nesting deeper than 64");
    // Height: a flat chain builds a tall tree without nesting.
    let chain = |n| {
        pk_table(
            "id u8, v u64",
            &format!(
                "id), check ({} = v",
                repeat(n, |_| "v + ".into()).trim_end_matches(" + ")
            ),
        )
    };
    limit(&chain(63), &chain(64), "an expression taller than 64");
    // A flat chain at the top has its own bound, before its height.
    for op in [" and ", " or ", " + "] {
        let chain = |n| {
            let (unit, tail) = if op == " + " {
                ("v", " = v")
            } else {
                ("b", "")
            };
            pk_table(
                "id u8, v u64, b bool",
                &format!("id), check ({}{tail}", vec![unit; n].join(op)),
            )
        };
        let at = if op == " + " { 63 } else { 64 };
        limit(&chain(at), &chain(65), "at most 64 operands in a chain");
    }
    // Trees: a table one, each plain or unique index one, each trigram
    // index five; 255 tables of 16 trees leave 13.
    let trees = |last: &str| {
        let full = repeat(15, |i| format!(", index i{i} (id)"));
        format!(
            "store s version 1;{} table z {{ id u8, s text(8), primary key (id){last} }}",
            repeat(255, |i| format!(
                "table t{i} {{ id u8{full}, primary key (id) }}"
            ))
        )
    };
    let trigrams = ", trigram index g0 (id; s), trigram index g1 (id; s)";
    limit(
        &trees(&format!("{trigrams}, index a (s), index b (s)")),
        &trees(&format!(
            "{trigrams}, index a (s), index b (s), index c (s)"
        )),
        "a schema creates at most 4,093 trees",
    );
    limit(
        &trees(&repeat(12, |i| format!(", index a{i} (s)"))),
        &trees(&repeat(13, |i| format!(", index a{i} (s)"))),
        "a schema creates at most 4,093 trees",
    );
    let fors = |n| {
        let mut body = String::from("delete from t;");
        for i in 0..n {
            body = format!("for e{i} in $p {{ {body} }}");
        }
        with(&format!("command q(p [u8; 2]) for r {{ {body} }}"))
    };
    limit(&fors(63), &fors(64), "nesting deeper than 64");
    // Nodes: the expressions of one `in` list fill their arena.
    let list = |n: usize| {
        with(&format!(
            "query q() for r {{ select id from t where w in ({}) limit 1 }}",
            repeat(n, |_| "1,".into()).trim_end_matches(',')
        ))
    };
    let src = list(1000);
    let others = ok(&src).exprs().len() - 1000;
    limit(
        &list(NODES - others),
        &list(NODES - others + 1),
        "a schema has at most 65,536 nodes of each kind",
    );
    let ident = |n| format!("store {} version 1;", "a".repeat(n));
    limit(&ident(64), &ident(65), "a name is at most 64 bytes");
    let pad = |n: usize| {
        let head = "store s version 1;\n";
        format!("{head}--{}", "x".repeat(n - head.len() - 2))
    };
    limit(
        &pad(SOURCE_MAX),
        &pad(SOURCE_MAX + 1),
        "a schema is at most 1 MiB",
    );
    let e = refused("store s version 1; table t { id u8, primary key (id) } query q() for t { select id from t limit 1 }");
    assert_eq!(e.message, "unknown role");
}

/// xorshift64*: a deterministic generator for the mutation fuzz.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const FRAGMENTS: &[&str] = &[
    "(",
    ")",
    "{",
    "}",
    "[",
    "]",
    ",",
    ";",
    ".",
    "..",
    "?",
    "=",
    "!=",
    "<",
    ">=",
    "+",
    "-",
    "*",
    "$p",
    "'s'",
    "x'00'",
    "18446744073709551616",
    "99999999999999999999",
    "0",
    "-9223372036854775808",
    "select",
    "from",
    "where",
    "and",
    "or",
    "not",
    "in",
    "is null",
    "exists(",
    "case when",
    "then",
    "else",
    "end",
    "len(",
    "coalesce(",
    "now()",
    "caller()",
    "contains",
    "join",
    "on",
    "as",
    "limit 1",
    "scan 1",
    "order by key desc",
    "returning",
    "let",
    "for",
    "insert",
    "update",
    "delete",
    "require one",
    "return",
    "table",
    "query",
    "command",
    "role",
    "index",
    "unique",
    "primary key",
    "foreign key",
    "references",
    "trigram index",
    "check",
    "default",
    "bytes(",
    "text(",
    "u64",
    "blob",
    "bool",
    "time",
    "?",
    "--",
    "\n",
    "é",
    "\u{1}",
    "\u{FFFF}",
];

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut v = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(v.len() + 1);
        match rng.below(6) {
            0 => v.truncate(at),
            1 => {
                if let Some(b) = v.get_mut(at) {
                    *b = rng.next() as u8;
                }
            }
            2 => {
                let f = FRAGMENTS[rng.below(FRAGMENTS.len())].as_bytes();
                v.splice(at..at, f.iter().copied());
            }
            3 => {
                let end = (at + rng.below(64)).min(v.len());
                v.drain(at..end);
            }
            4 => {
                let end = (at + rng.below(256)).min(v.len());
                let copy = v[at..end].to_vec();
                let to = rng.below(v.len() + 1);
                v.splice(to..to, copy);
            }
            _ => {
                let f = FRAGMENTS[rng.below(FRAGMENTS.len())].as_bytes();
                let n = 1 + rng.below(200);
                let fill: Vec<u8> = f.iter().copied().cycle().take(f.len() * n).collect();
                v.splice(at..at, fill);
            }
        }
    }
    v
}

/// Parse, asserting no panic, a well-formed refusal and linear work.
fn probe(input: &[u8]) -> bool {
    probe_in(input, &budget())
}

/// [`probe`] with the arenas from `budget`.
fn probe_in(input: &[u8], budget: &Budget) -> bool {
    let (r, work) = Schema::parse_counting(input, budget);
    assert!(
        work <= 512 * (input.len() as u64 + 1),
        "work {work} for {} bytes",
        input.len()
    );
    match r {
        Ok(s) => {
            for st in s.statements() {
                assert!(s.statement(s.text(st.name)).is_some());
            }
            true
        }
        Err(e) => {
            assert!(e.offset as usize <= input.len().max(SOURCE_MAX), "{e:?}");
            assert!(e.line >= 1 && e.column >= 1, "{e:?}");
            assert!(!e.message.is_empty());
            false
        }
    }
}

#[test]
fn seeded_mutations_never_panic_and_work_is_linear() {
    let mut rng = Rng(0x5eed_0d0b_c11e_4701);
    let mut accepted = 0;
    for round in 0..3000 {
        let base = if round % 2 == 0 { EXAMPLE } else { MTA };
        let input = mutate(&mut rng, base.as_bytes());
        accepted += usize::from(probe(&input));
    }
    // Some mutations (inside comments, whitespace) still validate.
    assert!(accepted > 0);
    for n in [0usize, 1, 64, 1000, 100_000] {
        for unit in [
            "(",
            "not ",
            "v + ",
            "exists(select id from t where ",
            "case when ",
            "{",
            "for e in $p { ",
            "-",
            "'",
            "x'",
        ] {
            probe(
                format!(
                    "{BASE}query q() for r {{ select id from t where {} }}",
                    unit.repeat(n)
                )
                .as_bytes(),
            );
            probe(format!("{BASE}command q(p [u8; 2]) for r {{ {} }}", unit.repeat(n)).as_bytes());
        }
    }
    // Under reservation limits, mutations refuse with a located `Alloc`.
    let mut refused_alloc = 0;
    for _ in 0..200 {
        let input = mutate(&mut rng, MTA.as_bytes());
        let admitted = rng.below(40);
        let b = limited_budget(admitted);
        let alloc = {
            probe_in(&input, &b);
            Schema::parse(&input, &b).err().map(|e| e.kind)
        };
        assert_eq!(b.used(), Budget::metadata_bytes());
        refused_alloc += usize::from(alloc == Some(ErrorKind::Alloc));
    }
    assert!(refused_alloc > 0);
    probe(&[]);
    probe(&vec![b'('; SOURCE_MAX + 1]);
    probe(format!("store s version {};", "9".repeat(10_000)).as_bytes());
    probe(format!("store {} version 1;", "a".repeat(100_000)).as_bytes());
    let mut arbitrary = Rng(7);
    for _ in 0..500 {
        let len = arbitrary.below(512);
        let bytes: Vec<u8> = (0..len).map(|_| arbitrary.next() as u8).collect();
        probe(&bytes);
    }
}

#[test]
fn work_stays_linear_at_the_statement_limit() {
    let src = with(&repeat(STATEMENTS, |i| {
        format!("query q{i}(p bytes(16)) for r {{ select id from t where id = $p }}\n")
    }));
    let (r, work) = Schema::parse_counting(src.as_bytes(), &budget());
    assert!(r.is_ok());
    assert!(work <= 512 * src.len() as u64, "{work} for {}", src.len());
}

#[test]
fn parsing_allocates_only_at_setup() {
    for src in [EXAMPLE, MTA] {
        let tokens = prepare(src.as_bytes()).unwrap();
        let mut admitted = 0;
        loop {
            let b = limited_budget(admitted);
            match Schema::parse(src.as_bytes(), &b) {
                Ok(_) => break,
                Err(e) => {
                    assert_eq!(e.kind, ErrorKind::Alloc);
                    assert_eq!((e.offset, e.line, e.column), (0, 1, 1));
                }
            }
            assert_eq!(b.used(), Budget::metadata_bytes());
            admitted += 1;
            assert!(admitted < 64);
        }
        assert!(admitted > 0);
        let b = limited_budget(admitted);
        let mut a = Arenas::new(tokens, &b).unwrap();
        let mut pending = Pending::new(tokens, &b).unwrap();
        assert_eq!(
            td_alloc::Reservations::admit_allocation(&b),
            Err(td_alloc::Error)
        );
        let (r, _) = parse_into(src.as_bytes(), &mut a, &mut pending);
        assert!(r.is_ok());
        drop((a, pending));
        assert_eq!(b.used(), Budget::metadata_bytes());
        assert!(Schema::parse(src.as_bytes(), &budget()).is_ok());
    }
}

/// The bytes the arenas and the parser's scratch take for `tokens`,
/// counted from their caps apart from the code that reserves them, so
/// an arena taken off the budget leaves the charge short.
fn arena_bytes(tokens: usize) -> (usize, usize) {
    use std::mem::size_of;
    let n = tokens.min(NODES);
    let kept = n.min(ROLES) * size_of::<Name>()
        + n.min(CHANNELS) * size_of::<Name>()
        + n.min(ABORTS) * size_of::<Abort>()
        + n.min(TABLES) * size_of::<Table>()
        + n.min(TABLES * COLUMNS) * size_of::<Column>()
        + n.min(TABLES * INDEXES) * size_of::<Index>()
        + n.min(STATEMENTS) * size_of::<Statement>()
        + n * (size_of::<KeyPart>()
            + size_of::<ForeignKey>()
            + size_of::<Check>()
            + size_of::<Param>()
            + size_of::<Name>()
            + size_of::<Step>()
            + size_of::<Select>()
            + size_of::<Source>()
            + size_of::<Item>()
            + size_of::<Assign>()
            + size_of::<Expr>()
            + size_of::<u32>());
    let scratch = n * (size_of::<u32>() + size_of::<Item>() + size_of::<Source>());
    (kept, scratch)
}

#[test]
fn the_arenas_are_charged_to_the_callers_budget() {
    let tokens = prepare(MTA.as_bytes()).unwrap();
    let (kept, scratch) = arena_bytes(tokens);
    let b = budget();
    let before = b.used();
    let s = Schema::parse(MTA.as_bytes(), &b).unwrap();
    assert_eq!(b.used() - before, kept, "the arenas, the scratch returned");
    drop(s);
    assert_eq!(b.used(), before, "dropping the schema returns its charge");
    // The parse holds the arenas and the scratch at once: a budget of
    // exactly that suffices, and one a byte short refuses as an
    // allocation does, with nothing left charged.
    let meta = Budget::metadata_bytes();
    let short = Budget::new(meta + kept + scratch - 1).unwrap();
    let e = Schema::parse(MTA.as_bytes(), &short).err().unwrap();
    assert_eq!(
        (e.kind, e.offset, e.line, e.column),
        (ErrorKind::Alloc, 0, 1, 1)
    );
    assert_eq!(short.used(), meta);
    let exact = Budget::new(meta + kept + scratch).unwrap();
    let s = Schema::parse(MTA.as_bytes(), &exact).unwrap();
    assert_eq!(exact.used(), meta + kept);
    drop(s);
    assert_eq!(exact.used(), meta);
    // A source refused before setup takes nothing from it.
    let e = Schema::parse(b"store", &short).err().unwrap();
    assert_eq!(e.kind, ErrorKind::Syntax);
    // At the cap, every arena full, the same count holds.
    let b = budget();
    let before = b.used();
    let a = Arenas::new(usize::MAX, &b).unwrap();
    let p = Pending::new(usize::MAX, &b).unwrap();
    assert_eq!(
        b.used() - before,
        arena_bytes(usize::MAX).0 + arena_bytes(usize::MAX).1
    );
    drop((a, p));
}
