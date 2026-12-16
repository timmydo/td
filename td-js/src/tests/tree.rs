//! Reading a tree back: an S-expression dump for fixtures, a printer
//! whose output parses to the same tree, and that comparison.

use super::Parsed;
use crate::{Kind, List, NodeId, PropertyKind, Span};
use std::fmt::Write;

fn atom(p: &Parsed, a: crate::Atom) -> String {
    String::from_utf16_lossy(p.ast.atom(a))
}

fn text(p: &Parsed, t: crate::Text) -> String {
    String::from_utf16_lossy(p.ast.text(t))
}

fn source(p: &Parsed, span: Span) -> &str {
    &p.source[span.start as usize..span.end as usize]
}

fn kind(p: &Parsed, id: NodeId) -> Kind {
    p.ast.node(id).unwrap().kind
}

fn list(p: &Parsed, l: List) -> Vec<NodeId> {
    p.ast.list(l).to_vec()
}

fn opt(p: &Parsed, id: Option<NodeId>) -> String {
    id.map_or_else(|| "_".to_string(), |id| dump(p, id))
}

fn items(p: &Parsed, l: List) -> String {
    list(p, l)
        .into_iter()
        .map(|id| format!(" {}", dump(p, id)))
        .collect()
}

/// A node as an S-expression: operators by their spelling, statements
/// by their keyword.
pub(crate) fn dump(p: &Parsed, id: NodeId) -> String {
    let node = p.ast.node(id).unwrap();
    match node.kind {
        Kind::Script { body, strict } => {
            format!(
                "(script{}{})",
                if strict { " strict" } else { "" },
                items(p, body)
            )
        }
        Kind::Expression(e) => format!("(expr {})", dump(p, e)),
        Kind::Declaration { kind, declarators } => {
            let k = match kind {
                crate::DeclKind::Var => "var",
                crate::DeclKind::Let => "let",
                crate::DeclKind::Const => "const",
            };
            format!("({k}{})", items(p, declarators))
        }
        Kind::Declarator { name, init } => match init {
            Some(init) => format!("({} {})", dump(p, name), dump(p, init)),
            None => dump(p, name),
        },
        Kind::Empty => "(empty)".into(),
        Kind::Block(l) => format!("(block{})", items(p, l)),
        Kind::If {
            test,
            consequent,
            alternate,
        } => match alternate {
            Some(a) => format!(
                "(if {} {} {})",
                dump(p, test),
                dump(p, consequent),
                dump(p, a)
            ),
            None => format!("(if {} {})", dump(p, test), dump(p, consequent)),
        },
        Kind::For {
            init,
            test,
            update,
            body,
        } => format!(
            "(for {} {} {} {})",
            opt(p, init),
            opt(p, test),
            opt(p, update),
            dump(p, body)
        ),
        Kind::ForIn { left, right, body }
        | Kind::ForOf {
            left, right, body, ..
        } => format!(
            "(for-{} {} {} {})",
            if matches!(
                kind(p, id),
                Kind::ForOf {
                    asynchronous: true,
                    ..
                }
            ) {
                "await-of"
            } else if matches!(kind(p, id), Kind::ForOf { .. }) {
                "of"
            } else {
                "in"
            },
            dump(p, left),
            dump(p, right),
            dump(p, body)
        ),
        Kind::With { object, body } => format!("(with {} {})", dump(p, object), dump(p, body)),
        Kind::While { test, body } => format!("(while {} {})", dump(p, test), dump(p, body)),
        Kind::DoWhile { body, test } => format!("(do {} {})", dump(p, body), dump(p, test)),
        Kind::Continue(l) => l.map_or("(continue)".into(), |l| {
            format!("(continue {})", atom(p, l))
        }),
        Kind::Break(l) => l.map_or("(break)".into(), |l| format!("(break {})", atom(p, l))),
        Kind::Yield { value, delegate } => format!(
            "(yield{} {})",
            if delegate { "*" } else { "" },
            opt(p, value)
        ),
        Kind::Return(e) => e.map_or("(return)".into(), |e| format!("(return {})", dump(p, e))),
        Kind::Throw(e) => format!("(throw {})", dump(p, e)),
        Kind::Try {
            block,
            handler,
            finalizer,
        } => format!(
            "(try {} {} {})",
            dump(p, block),
            opt(p, handler),
            opt(p, finalizer)
        ),
        Kind::Catch { param, body } => format!(
            "(catch {} {})",
            param.map_or("_".into(), |a| dump(p, a)),
            dump(p, body)
        ),
        Kind::Switch {
            discriminant,
            cases,
        } => format!("(switch {}{})", dump(p, discriminant), items(p, cases)),
        Kind::Case { test, body } => match test {
            Some(t) => format!("(case {}{})", dump(p, t), items(p, body)),
            None => format!("(default{})", items(p, body)),
        },
        Kind::Labeled { label, body } => format!("(label {} {})", atom(p, label), dump(p, body)),
        Kind::Debugger => "(debugger)".into(),
        Kind::Function(f) => {
            let k = match f.kind {
                crate::FunctionKind::Declaration => "function",
                crate::FunctionKind::Expression => "function-expr",
                crate::FunctionKind::Arrow => "arrow",
                crate::FunctionKind::ArrowExpression => "arrow=",
                crate::FunctionKind::Method => "method",
                crate::FunctionKind::Getter => "getter",
                crate::FunctionKind::Setter => "setter",
                crate::FunctionKind::Constructor => "constructor",
                crate::FunctionKind::Derived => "derived",
                crate::FunctionKind::DefaultDerived => "default-derived",
                crate::FunctionKind::Field => "field",
                crate::FunctionKind::StaticBlock => "static-block",
            };
            let name = f.name.map_or(String::new(), |n| format!(" {}", atom(p, n)));
            let params: Vec<String> = list(p, f.params)
                .into_iter()
                .map(|id| dump(p, id))
                .collect();
            format!(
                "({}{k}{}{name}{} ({}){})",
                if f.is_async { "async " } else { "" },
                if f.generator { "*" } else { "" },
                if f.strict { " strict" } else { "" },
                params.join(" "),
                items(p, f.body)
            )
        }
        Kind::Identifier(a) | Kind::Name(a) => atom(p, a),
        Kind::Class { .. }
        | Kind::ClassBody { .. }
        | Kind::ClassElement { .. }
        | Kind::Private(_)
        | Kind::Super => source(p, node.span).to_string(),
        Kind::ImportMeta => "import.meta".into(),
        Kind::ImportCall {
            phase,
            argument,
            options,
        } => {
            let name = match phase {
                crate::ImportPhase::Evaluation => "import",
                crate::ImportPhase::Source => "import.source",
                crate::ImportPhase::Defer => "import.defer",
            };
            let opts = options.map_or(String::new(), |id| format!(" {}", dump(p, id)));
            format!("({name} {}{opts})", dump(p, argument))
        }
        Kind::This => "this".into(),
        Kind::Null => "null".into(),
        Kind::Boolean(b) => b.to_string(),
        Kind::Number(n) => format!("{n}"),
        Kind::String(t) => format!("{:?}", text(p, t)),
        Kind::BigInt { .. } | Kind::RegExp { .. } => source(p, node.span).to_string(),
        Kind::Template {
            quasis,
            expressions,
        } => {
            let q = list(p, quasis);
            let e = list(p, expressions);
            let mut out = "(template".to_string();
            for (i, piece) in q.iter().enumerate() {
                write!(out, " {}", dump(p, *piece)).unwrap();
                if let Some(e) = e.get(i) {
                    write!(out, " {}", dump(p, *e)).unwrap();
                }
            }
            out + ")"
        }
        Kind::TemplateElement { cooked, .. } => {
            cooked.map_or("<invalid>".into(), |c| format!("{:?}", text(p, c)))
        }
        Kind::TaggedTemplate { tag, quasi } => format!("(tag {} {})", dump(p, tag), dump(p, quasi)),
        Kind::Pattern {
            items: l, object, ..
        } => format!(
            "({}{})",
            if object {
                "object-pattern"
            } else {
                "array-pattern"
            },
            items(p, l)
        ),
        Kind::Array(l) => format!("(array{})", items(p, l)),
        Kind::Spread { argument, .. } => format!("(... {})", dump(p, argument)),
        Kind::Hole => "hole".into(),
        Kind::Object(l) => format!("(object{})", items(p, l)),
        Kind::Property {
            kind,
            key,
            value,
            computed,
        } => {
            let key = if computed {
                format!("[{}]", dump(p, key))
            } else {
                dump(p, key)
            };
            match kind {
                PropertyKind::Init => format!("(init {key} {})", dump(p, value)),
                PropertyKind::Shorthand => format!("(short {key})"),
                PropertyKind::Method => format!("(method-of {key} {})", dump(p, value)),
                PropertyKind::Get => format!("(get {key} {})", dump(p, value)),
                PropertyKind::Set => format!("(set {key} {})", dump(p, value)),
            }
        }
        Kind::Paren(e) => format!("(paren {})", dump(p, e)),
        Kind::Sequence(l) => format!("(,{})", items(p, l)),
        Kind::Await(e) => format!("(await {})", dump(p, e)),
        Kind::Unary { op, argument } => format!("({} {})", op.text(), dump(p, argument)),
        Kind::Update {
            op,
            prefix,
            argument,
        } => {
            let o = if op == crate::UpdateOp::Increment {
                "++"
            } else {
                "--"
            };
            if prefix {
                format!("({o}pre {})", dump(p, argument))
            } else {
                format!("(post{o} {})", dump(p, argument))
            }
        }
        Kind::Binary { op, left, right } => {
            format!("({} {} {})", op.text(), dump(p, left), dump(p, right))
        }
        Kind::Assign { op, target, value } => {
            format!("({} {} {})", op.text(), dump(p, target), dump(p, value))
        }
        Kind::Conditional {
            test,
            consequent,
            alternate,
        } => format!(
            "(? {} {} {})",
            dump(p, test),
            dump(p, consequent),
            dump(p, alternate)
        ),
        Kind::Call {
            callee,
            arguments,
            optional,
        } => format!(
            "({} {}{})",
            if optional { "?call" } else { "call" },
            dump(p, callee),
            items(p, arguments)
        ),
        Kind::New { callee, arguments } => {
            format!("(new {}{})", dump(p, callee), items(p, arguments))
        }
        Kind::Member {
            object,
            property,
            optional,
        } => format!(
            "({} {} {})",
            if optional { "?." } else { "." },
            dump(p, object),
            atom(p, property)
        ),
        Kind::Index {
            object,
            index,
            optional,
        } => format!(
            "({} {} {})",
            if optional { "?.[]" } else { "[]" },
            dump(p, object),
            dump(p, index)
        ),
        Kind::Chain(e) => format!("(chain {})", dump(p, e)),
        Kind::NewTarget => "new.target".into(),
        Kind::EmptyParens => "<empty-parens>".into(),
    }
}

/// Source text that parses to the same tree: the tree keeps every
/// parenthesis the source had, so no precedence is decided here.
pub(crate) fn print(p: &Parsed) -> String {
    let mut out = String::new();
    let Kind::Script { body, .. } = kind(p, p.root) else {
        panic!("not a script");
    };
    for s in list(p, body) {
        stmt(p, s, &mut out);
        out.push('\n');
    }
    out
}

fn body(p: &Parsed, l: List, out: &mut String) {
    out.push_str("{\n");
    for s in list(p, l) {
        stmt(p, s, out);
        out.push('\n');
    }
    out.push('}');
}

fn declaration(p: &Parsed, id: NodeId, out: &mut String) {
    let Kind::Declaration {
        kind: k,
        declarators,
    } = kind(p, id)
    else {
        panic!("not a declaration");
    };
    out.push_str(match k {
        crate::DeclKind::Var => "var ",
        crate::DeclKind::Let => "let ",
        crate::DeclKind::Const => "const ",
    });
    for (i, d) in list(p, declarators).into_iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let Kind::Declarator { name, init } = kind(p, d) else {
            panic!("not a declarator");
        };
        expr(p, name, out);
        if let Some(init) = init {
            out.push_str(" = ");
            expr(p, init, out);
        }
    }
}

fn for_part(p: &Parsed, id: NodeId, out: &mut String) {
    if matches!(kind(p, id), Kind::Declaration { .. }) {
        declaration(p, id, out);
    } else {
        expr(p, id, out);
    }
}

fn stmt(p: &Parsed, id: NodeId, out: &mut String) {
    match kind(p, id) {
        Kind::Expression(e) => {
            expr(p, e, out);
            out.push(';');
        }
        Kind::Declaration { .. } => {
            declaration(p, id, out);
            out.push(';');
        }
        Kind::Function(_) => expr(p, id, out),
        Kind::Empty => out.push(';'),
        Kind::Block(l) => body(p, l, out),
        Kind::If {
            test,
            consequent,
            alternate,
        } => {
            out.push_str("if (");
            expr(p, test, out);
            out.push_str(") ");
            stmt(p, consequent, out);
            if let Some(a) = alternate {
                out.push_str("\nelse ");
                stmt(p, a, out);
            }
        }
        Kind::For {
            init,
            test,
            update,
            body: b,
        } => {
            out.push_str("for (");
            if let Some(i) = init {
                for_part(p, i, out);
            }
            out.push_str("; ");
            if let Some(t) = test {
                expr(p, t, out);
            }
            out.push_str("; ");
            if let Some(u) = update {
                expr(p, u, out);
            }
            out.push_str(") ");
            stmt(p, b, out);
        }
        Kind::ForIn { left, right, body }
        | Kind::ForOf {
            left, right, body, ..
        } => {
            out.push_str(
                if matches!(
                    kind(p, id),
                    Kind::ForOf {
                        asynchronous: true,
                        ..
                    }
                ) {
                    "for await ("
                } else {
                    "for ("
                },
            );
            for_part(p, left, out);
            out.push_str(if matches!(kind(p, id), Kind::ForOf { .. }) {
                " of "
            } else {
                " in "
            });
            expr(p, right, out);
            out.push_str(") ");
            stmt(p, body, out);
        }
        Kind::While { test, body } => {
            out.push_str("while (");
            expr(p, test, out);
            out.push_str(") ");
            stmt(p, body, out);
        }
        Kind::With { object: test, body } => {
            out.push_str("with (");
            expr(p, test, out);
            out.push_str(") ");
            stmt(p, body, out);
        }
        Kind::DoWhile { body, test } => {
            out.push_str("do ");
            stmt(p, body, out);
            out.push_str("\nwhile (");
            expr(p, test, out);
            out.push_str(");");
        }
        Kind::Continue(l) => {
            out.push_str("continue");
            if let Some(l) = l {
                write!(out, " {}", atom(p, l)).unwrap();
            }
            out.push(';');
        }
        Kind::Break(l) => {
            out.push_str("break");
            if let Some(l) = l {
                write!(out, " {}", atom(p, l)).unwrap();
            }
            out.push(';');
        }
        Kind::Return(e) => {
            out.push_str("return");
            if let Some(e) = e {
                out.push(' ');
                expr(p, e, out);
            }
            out.push(';');
        }
        Kind::Throw(e) => {
            out.push_str("throw ");
            expr(p, e, out);
            out.push(';');
        }
        Kind::Try {
            block,
            handler,
            finalizer,
        } => {
            out.push_str("try ");
            stmt(p, block, out);
            if let Some(h) = handler {
                let Kind::Catch { param, body } = kind(p, h) else {
                    panic!("not a catch");
                };
                out.push_str(" catch ");
                if let Some(param) = param {
                    out.push('(');
                    expr(p, param, out);
                    out.push_str(") ");
                }
                stmt(p, body, out);
            }
            if let Some(f) = finalizer {
                out.push_str(" finally ");
                stmt(p, f, out);
            }
        }
        Kind::Switch {
            discriminant,
            cases,
        } => {
            out.push_str("switch (");
            expr(p, discriminant, out);
            out.push_str(") {\n");
            for c in list(p, cases) {
                let Kind::Case { test, body } = kind(p, c) else {
                    panic!("not a case");
                };
                match test {
                    Some(t) => {
                        out.push_str("case ");
                        expr(p, t, out);
                        out.push_str(":\n");
                    }
                    None => out.push_str("default:\n"),
                }
                for s in list(p, body) {
                    stmt(p, s, out);
                    out.push('\n');
                }
            }
            out.push('}');
        }
        Kind::Labeled { label, body } => {
            write!(out, "{}: ", atom(p, label)).unwrap();
            stmt(p, body, out);
        }
        Kind::Debugger => out.push_str("debugger;"),
        other => panic!("not a statement: {other:?}"),
    }
}

fn params(p: &Parsed, l: List, out: &mut String) {
    out.push('(');
    for (i, id) in list(p, l).into_iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        expr(p, id, out);
    }
    out.push(')');
}

fn args(p: &Parsed, l: List, out: &mut String) {
    out.push('(');
    for (i, id) in list(p, l).into_iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        expr(p, id, out);
    }
    out.push(')');
}

fn key(p: &Parsed, k: NodeId, computed: bool, out: &mut String) {
    if computed {
        out.push('[');
        expr(p, k, out);
        out.push(']');
    } else {
        expr(p, k, out);
    }
}

fn expr(p: &Parsed, id: NodeId, out: &mut String) {
    let node = p.ast.node(id).unwrap();
    match node.kind {
        Kind::Identifier(a) | Kind::Name(a) => out.push_str(&atom(p, a)),
        Kind::Spread { argument, .. } => {
            out.push_str("...");
            expr(p, argument, out);
        }
        Kind::ImportMeta => out.push_str("import.meta"),
        Kind::ImportCall {
            phase,
            argument,
            options,
        } => {
            out.push_str(match phase {
                crate::ImportPhase::Evaluation => "import(",
                crate::ImportPhase::Source => "import.source(",
                crate::ImportPhase::Defer => "import.defer(",
            });
            expr(p, argument, out);
            if let Some(id) = options {
                out.push(',');
                expr(p, id, out);
            }
            out.push(')');
        }
        Kind::This => out.push_str("this"),
        Kind::Null => out.push_str("null"),
        Kind::Boolean(b) => out.push_str(if b { "true" } else { "false" }),
        Kind::Number(_) | Kind::String(_) | Kind::BigInt { .. } | Kind::RegExp { .. } => {
            out.push_str(source(p, node.span));
        }
        Kind::NewTarget => out.push_str("new.target"),
        Kind::Template {
            quasis,
            expressions,
        } => {
            let q = list(p, quasis);
            let e = list(p, expressions);
            out.push('`');
            for (i, piece) in q.iter().enumerate() {
                let Kind::TemplateElement { raw, .. } = kind(p, *piece) else {
                    panic!("not a template piece");
                };
                out.push_str(&text(p, raw));
                if let Some(e) = e.get(i) {
                    out.push_str("${");
                    expr(p, *e, out);
                    out.push('}');
                }
            }
            out.push('`');
        }
        Kind::TaggedTemplate { tag, quasi } => {
            expr(p, tag, out);
            expr(p, quasi, out);
        }
        Kind::Pattern {
            items: l,
            object: false,
            ..
        }
        | Kind::Array(l) => {
            out.push('[');
            let elements = list(p, l);
            for &e in &elements {
                if !matches!(kind(p, e), Kind::Hole) {
                    expr(p, e, out);
                }
                if !matches!(kind(p, e), Kind::Spread { comma: false, .. })
                    || elements.last() != Some(&e)
                {
                    out.push(',');
                }
            }
            out.push(']');
        }
        Kind::Pattern {
            items: l,
            object: true,
            ..
        }
        | Kind::Object(l) => {
            out.push('{');
            for (i, prop) in list(p, l).into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                if matches!(kind(p, prop), Kind::Spread { .. }) {
                    expr(p, prop, out);
                    continue;
                }
                let Kind::Property {
                    kind: pk,
                    key: k,
                    value,
                    computed,
                } = kind(p, prop)
                else {
                    panic!("not a property");
                };
                match pk {
                    PropertyKind::Init => {
                        key(p, k, computed, out);
                        out.push_str(": ");
                        expr(p, value, out);
                    }
                    PropertyKind::Shorthand => key(p, k, computed, out),
                    PropertyKind::Method | PropertyKind::Get | PropertyKind::Set => {
                        out.push_str(match pk {
                            PropertyKind::Get => "get ",
                            PropertyKind::Set => "set ",
                            _ => "",
                        });
                        let Kind::Function(f) = kind(p, value) else {
                            panic!("not a method");
                        };
                        if f.is_async {
                            out.push_str("async ");
                        }
                        if f.generator {
                            out.push('*');
                        }
                        key(p, k, computed, out);
                        params(p, f.params, out);
                        out.push(' ');
                        body(p, f.body, out);
                    }
                }
            }
            out.push('}');
        }
        Kind::Yield { value, delegate } => {
            out.push_str(if delegate { "yield* " } else { "yield " });
            if let Some(e) = value {
                expr(p, e, out);
            }
        }
        Kind::Await(e) => {
            out.push_str("await ");
            expr(p, e, out);
        }
        Kind::Function(f) => {
            if f.is_async {
                out.push_str("async ");
            }
            match f.kind {
                crate::FunctionKind::Arrow | crate::FunctionKind::ArrowExpression => {
                    params(p, f.params, out);
                    out.push_str(" => ");
                    if f.kind == crate::FunctionKind::Arrow {
                        body(p, f.body, out);
                    } else {
                        expr(p, list(p, f.body)[0], out);
                    }
                }
                _ => {
                    out.push_str(if f.generator { "function*" } else { "function" });
                    if let Some(n) = f.name {
                        write!(out, " {}", atom(p, n)).unwrap();
                    }
                    params(p, f.params, out);
                    out.push(' ');
                    body(p, f.body, out);
                }
            }
        }
        Kind::Paren(e) => {
            out.push('(');
            expr(p, e, out);
            out.push(')');
        }
        Kind::Sequence(l) => {
            for (i, e) in list(p, l).into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                expr(p, e, out);
            }
        }
        Kind::Unary { op, argument } => {
            write!(out, "{} ", op.text()).unwrap();
            expr(p, argument, out);
        }
        Kind::Update {
            op,
            prefix,
            argument,
        } => {
            let o = if op == crate::UpdateOp::Increment {
                "++"
            } else {
                "--"
            };
            if prefix {
                write!(out, "{o} ").unwrap();
                expr(p, argument, out);
            } else {
                expr(p, argument, out);
                out.push_str(o);
            }
        }
        Kind::Binary { op, left, right } => {
            expr(p, left, out);
            write!(out, " {} ", op.text()).unwrap();
            expr(p, right, out);
        }
        Kind::Assign { op, target, value } => {
            expr(p, target, out);
            write!(out, " {} ", op.text()).unwrap();
            expr(p, value, out);
        }
        Kind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr(p, test, out);
            out.push_str(" ? ");
            expr(p, consequent, out);
            out.push_str(" : ");
            expr(p, alternate, out);
        }
        Kind::Call {
            callee,
            arguments,
            optional,
        } => {
            expr(p, callee, out);
            if optional {
                out.push_str("?.");
            }
            args(p, arguments, out);
        }
        Kind::New { callee, arguments } => {
            out.push_str("new ");
            expr(p, callee, out);
            args(p, arguments, out);
        }
        Kind::Member {
            object,
            property,
            optional,
        } => {
            expr(p, object, out);
            out.push_str(if optional { " ?. " } else { " . " });
            out.push_str(&atom(p, property));
        }
        Kind::Index {
            object,
            index,
            optional,
        } => {
            expr(p, object, out);
            out.push_str(if optional { "?.[" } else { "[" });
            expr(p, index, out);
            out.push(']');
        }
        Kind::Chain(e) => expr(p, e, out),
        other => panic!("not an expression: {other:?}"),
    }
}

/// Whether two trees are the same, spans aside: names and values
/// compared by content, literals by their source text.
pub(crate) fn same(a: &Parsed, x: NodeId, b: &Parsed, y: NodeId) -> bool {
    let (nx, ny) = (a.ast.node(x).unwrap(), b.ast.node(y).unwrap());
    let lists = |l: List, m: List| {
        let (l, m) = (list(a, l), list(b, m));
        l.len() == m.len() && l.iter().zip(&m).all(|(x, y)| same(a, *x, b, *y))
    };
    let opts = |x: Option<NodeId>, y: Option<NodeId>| match (x, y) {
        (None, None) => true,
        (Some(x), Some(y)) => same(a, x, b, y),
        _ => false,
    };
    let atoms = |x: crate::Atom, y: crate::Atom| a.ast.atom(x) == b.ast.atom(y);
    let opt_atoms = |x: Option<crate::Atom>, y: Option<crate::Atom>| match (x, y) {
        (None, None) => true,
        (Some(x), Some(y)) => atoms(x, y),
        _ => false,
    };
    let texts = |x: crate::Text, y: crate::Text| a.ast.text(x) == b.ast.text(y);
    let src = || source(a, nx.span) == source(b, ny.span);
    use Kind as K;
    match (nx.kind, ny.kind) {
        (K::Script { body: l, strict: s }, K::Script { body: m, strict: t }) => {
            s == t && lists(l, m)
        }
        (K::Expression(x), K::Expression(y)) | (K::Throw(x), K::Throw(y)) => same(a, x, b, y),
        (K::Spread { argument: x, .. }, K::Spread { argument: y, .. })
        | (K::Paren(x), K::Paren(y))
        | (K::Chain(x), K::Chain(y)) => same(a, x, b, y),
        (
            K::Declaration {
                kind: k,
                declarators: l,
            },
            K::Declaration {
                kind: j,
                declarators: m,
            },
        ) => k == j && lists(l, m),
        (K::Declarator { name: n, init: i }, K::Declarator { name: m, init: j }) => {
            same(a, n, b, m) && opts(i, j)
        }
        (K::Empty, K::Empty)
        | (K::Debugger, K::Debugger)
        | (K::This, K::This)
        | (K::Null, K::Null)
        | (K::Hole, K::Hole)
        | (K::ImportMeta, K::ImportMeta)
        | (K::NewTarget, K::NewTarget) => true,
        (
            K::Pattern {
                items: l,
                object: o,
                ..
            },
            K::Pattern {
                items: m,
                object: p,
                ..
            },
        ) => o == p && lists(l, m),
        (K::Block(l), K::Block(m))
        | (K::Array(l), K::Array(m))
        | (K::Object(l), K::Object(m))
        | (K::Sequence(l), K::Sequence(m)) => lists(l, m),
        (
            K::If {
                test: t,
                consequent: c,
                alternate: e,
            },
            K::If {
                test: u,
                consequent: d,
                alternate: f,
            },
        ) => same(a, t, b, u) && same(a, c, b, d) && opts(e, f),
        (
            K::For {
                init: i,
                test: t,
                update: u,
                body: s,
            },
            K::For {
                init: j,
                test: v,
                update: w,
                body: r,
            },
        ) => opts(i, j) && opts(t, v) && opts(u, w) && same(a, s, b, r),
        (
            K::ForOf {
                asynchronous: x,
                left: l,
                right: r,
                body: s,
            },
            K::ForOf {
                asynchronous: y,
                left: m,
                right: q,
                body: t,
            },
        ) => x == y && same(a, l, b, m) && same(a, r, b, q) && same(a, s, b, t),
        (
            K::ForIn {
                left: l,
                right: r,
                body: s,
            },
            K::ForIn {
                left: m,
                right: q,
                body: t,
            },
        ) => same(a, l, b, m) && same(a, r, b, q) && same(a, s, b, t),
        (K::While { test: t, body: s }, K::While { test: u, body: r })
        | (K::DoWhile { body: s, test: t }, K::DoWhile { body: r, test: u }) => {
            same(a, t, b, u) && same(a, s, b, r)
        }
        (K::Continue(l), K::Continue(m)) | (K::Break(l), K::Break(m)) => opt_atoms(l, m),
        (
            K::Yield {
                value: x,
                delegate: d,
            },
            K::Yield {
                value: y,
                delegate: e,
            },
        ) => d == e && opts(x, y),
        (
            K::ImportCall {
                phase: p,
                argument: x,
                options: s,
            },
            K::ImportCall {
                phase: q,
                argument: y,
                options: t,
            },
        ) => p == q && same(a, x, b, y) && opts(s, t),
        (K::Await(x), K::Await(y)) => same(a, x, b, y),
        (K::Return(x), K::Return(y)) => opts(x, y),
        (
            K::Try {
                block: x,
                handler: h,
                finalizer: f,
            },
            K::Try {
                block: y,
                handler: i,
                finalizer: g,
            },
        ) => same(a, x, b, y) && opts(h, i) && opts(f, g),
        (K::Catch { param: p, body: x }, K::Catch { param: q, body: y }) => {
            opts(p, q) && same(a, x, b, y)
        }
        (
            K::Switch {
                discriminant: d,
                cases: l,
            },
            K::Switch {
                discriminant: e,
                cases: m,
            },
        ) => same(a, d, b, e) && lists(l, m),
        (K::Case { test: t, body: l }, K::Case { test: u, body: m }) => opts(t, u) && lists(l, m),
        (K::Labeled { label: l, body: x }, K::Labeled { label: m, body: y }) => {
            atoms(l, m) && same(a, x, b, y)
        }
        (K::Function(f), K::Function(g)) => {
            f.kind == g.kind
                && f.strict == g.strict
                && f.generator == g.generator
                && f.is_async == g.is_async
                && opt_atoms(f.name, g.name)
                && lists(f.params, g.params)
                && lists(f.body, g.body)
        }
        (K::Identifier(x), K::Identifier(y)) | (K::Name(x), K::Name(y)) => atoms(x, y),
        (K::Boolean(x), K::Boolean(y)) => x == y,
        (K::Number(x), K::Number(y)) => x.to_bits() == y.to_bits(),
        (K::String(x), K::String(y)) => texts(x, y),
        (K::BigInt { .. }, K::BigInt { .. }) | (K::RegExp { .. }, K::RegExp { .. }) => src(),
        (
            K::Template {
                quasis: q,
                expressions: e,
            },
            K::Template {
                quasis: r,
                expressions: f,
            },
        ) => lists(q, r) && lists(e, f),
        (K::TemplateElement { cooked: c, raw: r }, K::TemplateElement { cooked: d, raw: s }) => {
            texts(r, s)
                && match (c, d) {
                    (None, None) => true,
                    (Some(c), Some(d)) => texts(c, d),
                    _ => false,
                }
        }
        (K::TaggedTemplate { tag: t, quasi: q }, K::TaggedTemplate { tag: u, quasi: r }) => {
            same(a, t, b, u) && same(a, q, b, r)
        }
        (
            K::Property {
                kind: k,
                key: x,
                value: v,
                computed: c,
            },
            K::Property {
                kind: j,
                key: y,
                value: w,
                computed: d,
            },
        ) => k == j && c == d && same(a, x, b, y) && same(a, v, b, w),
        (K::Unary { op: o, argument: x }, K::Unary { op: p, argument: y }) => {
            o == p && same(a, x, b, y)
        }
        (
            K::Update {
                op: o,
                prefix: f,
                argument: x,
            },
            K::Update {
                op: p,
                prefix: g,
                argument: y,
            },
        ) => o == p && f == g && same(a, x, b, y),
        (
            K::Binary {
                op: o,
                left: l,
                right: r,
            },
            K::Binary {
                op: p,
                left: m,
                right: s,
            },
        ) => o == p && same(a, l, b, m) && same(a, r, b, s),
        (
            K::Assign {
                op: o,
                target: t,
                value: v,
            },
            K::Assign {
                op: p,
                target: u,
                value: w,
            },
        ) => o == p && same(a, t, b, u) && same(a, v, b, w),
        (
            K::Conditional {
                test: t,
                consequent: c,
                alternate: e,
            },
            K::Conditional {
                test: u,
                consequent: d,
                alternate: f,
            },
        ) => same(a, t, b, u) && same(a, c, b, d) && same(a, e, b, f),
        (
            K::Call {
                callee: c,
                arguments: l,
                optional: o,
            },
            K::Call {
                callee: d,
                arguments: m,
                optional: p,
            },
        ) => o == p && same(a, c, b, d) && lists(l, m),
        (
            K::New {
                callee: c,
                arguments: l,
            },
            K::New {
                callee: d,
                arguments: m,
            },
        ) => same(a, c, b, d) && lists(l, m),
        (
            K::Member {
                object: x,
                property: p,
                optional: o,
            },
            K::Member {
                object: y,
                property: q,
                optional: r,
            },
        ) => o == r && atoms(p, q) && same(a, x, b, y),
        (
            K::Index {
                object: x,
                index: i,
                optional: o,
            },
            K::Index {
                object: y,
                index: j,
                optional: r,
            },
        ) => o == r && same(a, x, b, y) && same(a, i, b, j),
        _ => false,
    }
}
