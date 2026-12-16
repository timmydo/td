//! Early errors of the core subset, each fixture citing the static
//! semantics that names it, with the valid neighbour beside it.

use super::{err, ok, parse, parse_with, tree};
use crate::{ErrorKind, Feature, ParseErrorKind as K, ParseOptions};

fn strict(src: &str) -> K {
    match parse_with(
        src,
        ParseOptions {
            strict: true,
            hash_key: super::KEY,
        },
    ) {
        Ok(_) => panic!("{src:?} parsed as strict code"),
        Err(e) => e.kind,
    }
}

// §13.1.1: reserved words and escaped keywords.
#[test]
fn reserved_words() {
    assert_eq!(err("var if;"), K::ReservedWord);
    assert_eq!(err("var class = 1;"), K::ReservedWord);
    assert_eq!(err("const enum = 1;"), K::ReservedWord);
    assert_eq!(err("function true() {}"), K::ReservedWord);
    assert_eq!(err("function f(this) {}"), K::ReservedWord);
    assert_eq!(err("try {} catch (null) {}"), K::ReservedWord);
    assert_eq!(err("x = if;"), K::Unexpected);
    // A keyword spelled with an escape is never the keyword, and as an
    // identifier it is still reserved (§12.7.2).
    assert_eq!(err("v\\u0061r a = 1;"), K::EscapedKeyword);
    assert_eq!(err("var v\\u0061r;"), K::EscapedKeyword);
    assert_eq!(err("\\u0074his;"), K::EscapedKeyword);
    assert_eq!(err("n\\u0065w X;"), K::EscapedKeyword);
    assert_eq!(err("a = t\\u0072ue;"), K::EscapedKeyword);
    assert_eq!(err("new.t\\u0061rget;"), K::EscapedKeyword);
    assert_eq!(err("a \\u0069n b;"), K::Unexpected);
    assert_eq!(err("({g\\u0065t a() {}})"), K::Unexpected);
    assert_eq!(err("l\\u0065t a = 1;"), K::Unexpected);
    ok("l\\u0065t = 1;");
    ok("a.v\\u0061r; ({v\\u0061r: 1});");
}

// §13.1.1: the words strict code reserves, and `eval` and `arguments`.
#[test]
fn strict_reserved_words() {
    ok("var implements, interface, let, package, private, protected, public, static, yield;");
    for word in [
        "implements",
        "interface",
        "let",
        "package",
        "private",
        "protected",
        "public",
        "static",
        "yield",
    ] {
        assert_eq!(
            strict(&format!("var {word};")),
            K::StrictReservedWord,
            "{word}"
        );
        assert_eq!(
            strict(&format!("{word} = 1;")),
            K::StrictReservedWord,
            "{word}"
        );
        assert_eq!(
            err(&format!("'use strict'; function f({word}) {{}}")),
            K::StrictReservedWord
        );
    }
    assert_eq!(strict("var eval;"), K::StrictEvalOrArguments);
    assert_eq!(strict("let arguments;"), K::StrictEvalOrArguments);
    assert_eq!(strict("function eval() {}"), K::StrictEvalOrArguments);
    assert_eq!(strict("function f(arguments) {}"), K::StrictEvalOrArguments);
    assert_eq!(strict("try {} catch (eval) {}"), K::StrictEvalOrArguments);
    assert_eq!(strict("(eval) => 1"), K::StrictEvalOrArguments);
    assert_eq!(strict("eval => 1"), K::StrictEvalOrArguments);
    assert_eq!(strict("(function eval() {})"), K::StrictEvalOrArguments);
    ok("eval; arguments; eval(a); arguments[0];");
    ok("var eval, arguments; function eval() {} eval = 1; arguments++;");
    // Escapes do not hide a strict reserved word.
    assert_eq!(strict("var st\\u0061tic;"), K::StrictReservedWord);
    assert_eq!(strict("l\\u0065t = 1;"), K::StrictReservedWord);
}

// §13.15.1, §13.4.1: assignment to `eval` or `arguments` in strict code.
#[test]
fn strict_assignment_to_eval_or_arguments() {
    assert_eq!(strict("eval = 1;"), K::StrictEvalOrArguments);
    assert_eq!(strict("arguments += 1;"), K::StrictEvalOrArguments);
    assert_eq!(strict("(eval) = 1;"), K::StrictEvalOrArguments);
    assert_eq!(strict("eval++;"), K::StrictEvalOrArguments);
    assert_eq!(strict("--arguments;"), K::StrictEvalOrArguments);
    assert_eq!(strict("for (eval in a);"), K::StrictEvalOrArguments);
    ok("'use strict'; a.eval = 1; eval.a = 1;");
}

// §11.2.1 and §12.9.3.1, §12.9.4.1: a "use strict" directive refuses
// legacy octal forms before it in its prologue, and the lexer refuses
// them after it, the token after an inserted semicolon included.
#[test]
fn use_strict_and_legacy_octal() {
    let legacy = K::Lex(ErrorKind::LegacyInStrict);
    assert_eq!(err("'\\07'; 'use strict';"), legacy);
    assert_eq!(err("'use strict'; '\\07';"), legacy);
    assert_eq!(err("'use strict'; 010;"), legacy);
    assert_eq!(err("'use strict'\n010"), legacy);
    assert_eq!(err("'use strict'\n'\\8'"), legacy);
    assert_eq!(err("'use strict'; 08;"), legacy);
    assert_eq!(err("function f() { '\\07'; 'use strict'; }"), legacy);
    assert_eq!(err("function f() { 'use strict'; 010; }"), legacy);
    assert_eq!(err("'use strict'; function f() { 010; }"), legacy);
    assert_eq!(strict("010;"), legacy);
    ok("'\\07'; 010; 08; '\\8';");
    ok("'\\07'; a; 'use strict'; 010;");
    ok("function f() { 'use strict'; } 010;");
    ok("(function () { 'use strict'; }); '\\07';");
    // The parameters and name are the function's code (§11.2.2).
    assert_eq!(
        err("function f(a, a) { 'use strict'; }"),
        K::DuplicateParameter
    );
    assert_eq!(
        err("function eval() { 'use strict'; }"),
        K::StrictEvalOrArguments
    );
    assert_eq!(
        err("function f(eval) { 'use strict'; }"),
        K::StrictEvalOrArguments
    );
    assert_eq!(
        err("function f(static) { 'use strict'; }"),
        K::StrictReservedWord
    );
    assert_eq!(
        err("function static() { 'use strict'; }"),
        K::StrictReservedWord
    );
    assert_eq!(
        err("function yield() { 'use strict'; }"),
        K::StrictReservedWord
    );
    assert_eq!(
        err("(function let() { 'use strict'; })"),
        K::StrictReservedWord
    );
    // A directive-like string in a block is no prologue.
    assert_eq!(
        err("{ 'use strict'; with (a) b; }"),
        K::NotSupported(Feature::With)
    );
    ok("{ 'use strict'; 010; }");
    assert_eq!(err("(eval) => { 'use strict'; }"), K::StrictEvalOrArguments);
    assert_eq!(
        err("(a, yield) => { 'use strict'; }"),
        K::StrictReservedWord
    );
    assert_eq!(
        err("({ m(eval) { 'use strict'; } })"),
        K::StrictEvalOrArguments
    );
    ok("function eval(eval) {} function f(a, a) {}");
}

// §13.5.1.1: `delete` of a name in strict code.
#[test]
fn strict_delete() {
    assert_eq!(strict("delete a;"), K::StrictDelete);
    assert_eq!(strict("delete (a);"), K::StrictDelete);
    assert_eq!(strict("delete ((a));"), K::StrictDelete);
    ok("delete a; delete (a);");
    let p = parse_with(
        "delete a.b; delete a[0]; delete (a, b); delete f();",
        ParseOptions {
            strict: true,
            hash_key: super::KEY,
        },
    );
    assert!(p.is_ok());
}

// §14.11.1: `with` in strict code; in sloppy code, not parsed yet.
#[test]
fn with_statements() {
    assert_eq!(strict("with (a) b;"), K::StrictWith);
    assert_eq!(err("'use strict'; with (a) b;"), K::StrictWith);
    assert_eq!(err("with (a) b;"), K::NotSupported(Feature::With));
}

// §15.1.1, §15.2.1, §15.3.1, §15.4.1: duplicate parameters.
#[test]
fn duplicate_parameters() {
    ok("function f(a, a) {} (function (b, b) {});");
    assert_eq!(strict("function f(a, a) {}"), K::DuplicateParameter);
    assert_eq!(err("(a, a) => 1"), K::DuplicateParameter);
    assert_eq!(err("(a, b, a) => {}"), K::DuplicateParameter);
    assert_eq!(err("({ m(a, a) {} })"), K::DuplicateParameter);
    ok("(a, b) => 1; ({ m(a, b) {} })");
}

// §13.15.1, §13.4.1, §14.7.5.1: what may be assigned to.
#[test]
fn assignment_targets() {
    for src in [
        "1 = 2;",
        "a + b = c;",
        "f() = 1;",
        "a?.b = 1;",
        "(a, b) = 1;",
        "this = 1;",
        "({}) = 1;",
        "([]) = 1;",
        "(a ? b : c) = d;",
        "++1;",
        "1++;",
        "++f();",
        "a?.b++;",
        "--a?.[b];",
        "`a` = 1;",
        "a++ = 1;",
        "!a = 1;",
        "new X = 1;",
        "for (f() in x);",
        "for (a?.b in x);",
        "for ((a, b) in x);",
        "a += 1 = 2;",
        "(a = 1) = 2;",
    ] {
        assert_eq!(err(src), K::InvalidAssignmentTarget, "{src}");
    }
    assert_eq!(
        err("function f() { new.target = 1; }"),
        K::InvalidAssignmentTarget
    );
    ok("[a] = b;");
    ok("({a} = b);");
    ok("for ([a] in b);");
    assert_eq!(err("({a = 1});"), K::Unexpected);
    // A compound assignment does not destructure.
    assert_eq!(err("[a] += b;"), K::InvalidAssignmentTarget);
    ok("a = 1; a.b = 1; a[b] = 1; (a) = 1; ((a)) = 1; (a.b) = 1; a.b.c++; --a[0];");
    // The alternate takes the assignment (§13.14, AssignmentExpression).
    ok("a ? b : c = d = e ? f : g;");
}

// §15.3.1 and §13.2.1: what an arrow's parameters may be.
#[test]
fn arrow_parameters() {
    assert_eq!(err("(a + b) => 1"), K::InvalidArrowParameters);
    assert_eq!(err("(a, 1) => 1"), K::InvalidArrowParameters);
    assert_eq!(err("((a)) => 1"), K::InvalidArrowParameters);
    assert_eq!(err("((a, b)) => 1"), K::InvalidArrowParameters);
    assert_eq!(err("(a.b) => 1"), K::InvalidArrowParameters);
    assert_eq!(err("a + b => 1"), K::InvalidArrowParameters);
    assert_eq!(err("-a => 1"), K::InvalidArrowParameters);
    assert_eq!(err("f(a) => 1"), K::InvalidArrowParameters);
    assert_eq!(err("a.b => 1"), K::InvalidArrowParameters);
    assert_eq!(err("(a)(b) => 1"), K::InvalidArrowParameters);
    assert_eq!(err("new () => 1"), K::InvalidArrowParameters);
    ok("(a = 1) => 1");
    ok("({a}) => 1");
    ok("([a]) => 1");
    ok("({a} = b) => 1");
    ok("async (a) => 1");
    ok("async a => 1");
    ok("async () => 1");
    ok("async /* a */ (a) => 1");
    // AsyncArrowHead is `async` unescaped (§5.1.5) with no line
    // terminator before its parameters (§15.9); any other call before
    // `=>` is no arrow's parameters.
    for src in [
        "a\\u0073ync () => 1",
        "\\u0061sync (a) => 1",
        "async\n() => 1",
        "async /*\n*/ (a) => 1",
        "async // c\n(a, b) => 1",
    ] {
        assert_eq!(err(src), K::InvalidArrowParameters, "{src:?}");
    }
    // In sloppy code an arrow parameter may be any identifier, and an
    // arrow's body is a function's for the early errors.
    ok("(yield, let, static) => 1;");
    assert_eq!(err("() => { return; }; return;"), K::ReturnOutside);
    ok("() => { return 1; };");
}

#[test]
fn async_for_in_target() {
    ok("for (async in obj) {}");
    ok("for (async\nin obj) {}");
    ok("async function f() { for (async in {}) {} }");
}

// §15.6. A declaration binds its name in the enclosing grammar. An
// expression binds its own name with both Yield and Await enabled.
#[test]
fn async_generator_contexts() {
    for src in [
        "async function* yield(){} async function* await(){}",
        "async function* f(a,a){yield await a}",
        "async function* f(x = async function*(){yield await 1}){}",
        "async function* f(){(function(await,yield){return await + yield})}",
        "async function* f(){(function* await(){yield 1}); (async function yield(){await 1})}",
        "async function* f(){({async *[yield await x](){yield* this}})}",
        "async function* f(){for await (const item of items) yield await item}",
    ] {
        ok(src);
    }
    for src in [
        "(async function* yield(){})",
        "(async function* await(){})",
        "(async function* yi\\u0065ld(){})",
        "async function* f(yield){}",
        "async function* f({await}){}",
        "async function* f(x = yield 1){}",
        "async function* f([x = await 0]){}",
        "async function* f(){let yield}",
        "async function* f(){let await}",
        "async function* f(){function await(){}}",
        "async function* f(){await yield 1}",
        "async function* f(){yield*;}",
        "({async *m({[yield 1]: x}){}})",
        "class C{async *m(x = await value){}}",
    ] {
        assert_eq!(err(src), K::Unexpected, "{src}");
    }
    for src in [
        "async function* f(){(x = yield 1) => x}",
        "async function* f(){(x = await 1) => x}",
        "async function* f(){async (x = yield 1) => x}",
    ] {
        assert_eq!(err(src), K::InvalidArrowParameters, "{src}");
    }
    assert_eq!(err("({async *m(a,a){}})"), K::DuplicateParameter);
}

// Async parameters reserve await, including in defaults and computed
// bindings. Nested functions have their own grammar (§15.8 and §15.9).
#[test]
fn await_contexts() {
    for src in [
        "async function await(awaited){return await awaited}",
        "async function f(a,a){}",
        "async function f(){await 1; (x)=>x; (function await(await){return await});}",
        "async function f(){class C{async [await x](){return await y}}}",
        "async (x = function(await){return await}) => await x",
        "async (x = class { m(){return await} }) => x",
        "async (x = class { x = function(await){return await} }) => x",
        "(x = class { x = await }) => x",
        "async (x = async () => await 1) => await x()",
        "async ({await:x}, ...xs) => await x",
        "async function f(x = {async m(){await x}}) {}",
        "async function f(){return (await x) ** 2}",
        "function f(x=await){return await(x)}",
        "async(await, ...xs,)",
    ] {
        ok(src);
    }
    for src in [
        "(async function await(){})",
        "async function f(await){}",
        "async function f(a = await foo()){}",
        "async function f(){var await}",
        "async function f(){aw\\u0061it}",
        "async function f(){await:;}",
        "async function f(){function await(){}}",
        "async function f(){(a = await x) => 1}",
        "async function f(){async (a = await x) => 1}",
        "async function f(){new await x}",
        "async function f(){await x ** 2}",
        "async await => {}",
        "async (aw\\u0061it) => {}",
        "async ({await}) => {}",
        "async (x = await(1)) => {}",
        "async (x = class { x = await }) => x",
        "async (x = class { static x = await }) => x",
        "async (x = class { x = (b = await) => 1 }) => x",
        "async (x = (...await) => 1) => {}",
        "async (x = await => 1) => {}",
        "async ({[await]: x}) => x",
        "async (...xs,) => {}",
        "async (...xs, y) => {}",
        "async x\n=> {}",
        "async (x)\n=> {}",
        "async?.(x) => 1",
        "x + async y => 1",
        "({async x: 1})",
        "({async\nx(){}})",
        "({async x(p = await 1){}})",
        "class C{async #f(await){}}",
        "class C{async f}",
        "async (a,a) => 1",
        "async function f(){let\nawait 0}",
    ] {
        assert!(
            matches!(
                err(src),
                K::Unexpected
                    | K::InvalidArrowParameters
                    | K::InvalidAssignmentTarget
                    | K::UnaryBeforeExponent
                    | K::LineBreakBeforeArrow
                    | K::DuplicateParameter
            ),
            "{src}"
        );
    }
}

// §13.6.1 and §13.13.1: `**` after a unary operator, `??` beside `||`
// or `&&`.
#[test]
fn operator_mixing() {
    assert_eq!(err("-a ** b"), K::UnaryBeforeExponent);
    assert_eq!(err("typeof a ** b"), K::UnaryBeforeExponent);
    assert_eq!(err("delete a.b ** c"), K::UnaryBeforeExponent);
    assert_eq!(err("!a ** b"), K::UnaryBeforeExponent);
    assert_eq!(err("a * -b ** c"), K::UnaryBeforeExponent);
    assert_eq!(err("a ** -b ** c"), K::UnaryBeforeExponent);
    ok("(-a) ** b; a ** -b; -(a ** b); a++ ** b; ++a ** b;");
    assert_eq!(err("a ?? b || c"), K::MixedCoalesce);
    assert_eq!(err("a || b ?? c"), K::MixedCoalesce);
    assert_eq!(err("a && b ?? c"), K::MixedCoalesce);
    assert_eq!(err("a ?? b && c"), K::MixedCoalesce);
    assert_eq!(err("a ?? b ?? c || d"), K::MixedCoalesce);
    ok("(a ?? b) || c; a ?? (b && c); (a || b) ?? c; a ?? b ?? c;");
}

// §13.2.8.1, §13.3.1.1, §13.3: templates and optional chains.
#[test]
fn template_and_chain_errors() {
    assert_eq!(err("`\\unicode`"), K::InvalidTemplateEscape);
    assert_eq!(err("`a${b}\\x`"), K::InvalidTemplateEscape);
    assert_eq!(err("`\\01`"), K::InvalidTemplateEscape);
    ok("tag`\\unicode`; tag`a${b}\\x`; tag`\\01`;");
    assert_eq!(err("a?.b`c`"), K::TemplateInOptionalChain);
    assert_eq!(err("a?.`c`"), K::TemplateInOptionalChain);
    assert_eq!(err("a?.b\n`c`"), K::TemplateInOptionalChain);
    assert_eq!(err("new a?.b()"), K::OptionalChainInNew);
    assert_eq!(err("new a?.()"), K::OptionalChainInNew);
    ok("(a?.b)`c`; new (a?.b)();");
}

// §13.2.5.1: `__proto__` twice, and accessor parameter counts (§15.4.1).
#[test]
fn object_literal_errors() {
    assert_eq!(err("({__proto__: 1, __proto__: 2})"), K::DuplicateProto);
    assert_eq!(err("({__proto__: 1, '__proto__': 2})"), K::DuplicateProto);
    assert_eq!(
        err("({'__proto__': 1, \"__proto__\": 2})"),
        K::DuplicateProto
    );
    ok("({__proto__: 1, __proto__})");
    // CoverInitializedName is an IdentifierReference and an Initializer
    // (§13.2.5): a reserved word is refused as one, before the
    // destructuring a valid one waits for.
    assert_eq!(err("({ if = 1 })"), K::Unexpected);
    assert_eq!(err("({ this = 1 })"), K::Unexpected);
    assert_eq!(err("({ v\\u0061r = 1 })"), K::EscapedKeyword);
    assert_eq!(strict("({ let = 1 })"), K::StrictReservedWord);
    assert_eq!(err("({ let = 1 })"), K::Unexpected);
    assert_eq!(err("({ a = 1 })"), K::Unexpected);
    ok("({__proto__: 1, ['__proto__']: 2})");
    ok("({__proto__: 1, __proto__() {}})");
    ok("({__proto__: 1, get __proto__() {}})");
    ok("({__proto__: 1}); ({__proto__: 2})");
    ok("({__proto__: {__proto__: 1}})");
    // A literal that covers a pattern is exempt.
    ok("({__proto__: a, __proto__: b} = c)");
    ok("({__proto__: a, __proto__: b}) => 0");
    ok("[{__proto__: a, __proto__: b}] = c");
    ok("[{__proto__: a, __proto__: b} = function () { x; }] = y");
    ok("for ({__proto__: a, __proto__: b} in c);");
    // A function body inside the pattern ends statements of its own,
    // which do not settle the outer literal.
    ok("({__proto__: a, __proto__: b, c: function () { x; }.d} = y)");
    // Where no pattern can follow, the duplicate is refused.
    assert_eq!(
        err("x => ({__proto__: 1, __proto__: 2})"),
        K::DuplicateProto
    );
    assert_eq!(err("x = {__proto__: 1, __proto__: 2}"), K::DuplicateProto);
    assert_eq!(
        err("function f() { return {__proto__: 1, __proto__: 2}; }"),
        K::DuplicateProto
    );
    assert_eq!(
        err("if (a) ({__proto__: 1, __proto__: 2});"),
        K::DuplicateProto
    );
    // A function inside the literal does not settle the outer duplicate.
    assert_eq!(
        err("({__proto__: 1, __proto__: 2, f: function () { a; }});"),
        K::DuplicateProto
    );
    assert_eq!(
        err("({__proto__: 1, __proto__: 2, f: () => 0});"),
        K::DuplicateProto
    );
    assert_eq!(
        err("for ({__proto__: 1, __proto__: 2}.a in b);"),
        K::DuplicateProto
    );
    assert_eq!(err("({get a(x) {}})"), K::AccessorParameters);
    assert_eq!(err("({set a() {}})"), K::AccessorParameters);
    assert_eq!(err("({set a(x, y) {}})"), K::AccessorParameters);
    assert_eq!(err("({set a(x,) {}})"), K::AccessorParameters);
    // A getter's parameter and a setter's second or rest one are refused
    // as such, not as syntax still to come.
    for src in [
        "({get a(...x) {}})",
        "({get a(x = 1) {}})",
        "({get a({x}) {}})",
        "({set a(...x) {}})",
        "({set a(x, ...y) {}})",
        "({set a(x, {y}) {}})",
    ] {
        assert_eq!(err(src), K::AccessorParameters, "{src}");
    }
    ok("({set a(x = 1) {}})");
    ok("({get a() {}, set a(x) {}})");
}

// §14.12.1 and §14.13.1: switch defaults and labels; §14.8.1, §14.9.1:
// break and continue targets.
#[test]
fn labels_and_jumps() {
    assert_eq!(err("switch (a) { default: default: }"), K::DuplicateDefault);
    assert_eq!(err("a: a: ;"), K::DuplicateLabel);
    assert_eq!(err("a: { a: ; }"), K::DuplicateLabel);
    assert_eq!(err("a: while (1) { b: { a: ; } }"), K::DuplicateLabel);
    ok("a: ; a: ;");
    ok("a: { (function () { a: ; }); }");
    ok("a: { b: ; } b: ;");
    assert_eq!(err("while (1) break a;"), K::UndefinedLabel);
    assert_eq!(err("a: ; while (1) break a;"), K::UndefinedLabel);
    assert_eq!(
        err("a: while (1) { (function () { break a; }); }"),
        K::UndefinedLabel
    );
    assert_eq!(
        err("a: while (1) { () => { continue a; }; }"),
        K::UndefinedLabel
    );
    ok("a: { break a; }");
    ok("a: if (1) break a;");
    assert_eq!(err("a: { continue a; }"), K::ContinueToNonLoop);
    assert_eq!(err("a: if (1) while (1) continue a;"), K::ContinueToNonLoop);
    assert_eq!(err("a: { while (1) continue a; }"), K::ContinueToNonLoop);
    ok("a: while (1) continue a;");
    ok("a: b: while (1) continue a;");
    ok("a: b: for (;;) { continue b; }");
    ok("a: do continue a; while (0)");
    ok("a: for (x in y) { continue a; }");
    assert_eq!(err("break;"), K::BreakOutside);
    assert_eq!(err("continue;"), K::ContinueOutside);
    assert_eq!(err("{ break; }"), K::BreakOutside);
    assert_eq!(err("if (a) continue;"), K::ContinueOutside);
    assert_eq!(err("switch (a) { case 1: continue; }"), K::ContinueOutside);
    assert_eq!(
        err("while (1) { function f() { break; } }"),
        K::BreakOutside
    );
    assert_eq!(err("while (1) { x => { continue; }; }"), K::ContinueOutside);
    ok("switch (a) { case 1: break; }");
    ok("while (1) { switch (a) { case 1: continue; } }");
    ok("do break; while (1)");
    ok("for (;;) { if (a) break; else continue; }");
    // A loop's body ends the loop's reach.
    assert_eq!(err("while (1) ; break;"), K::BreakOutside);
}

// §16.1.1 and §15.2.1: `return` and `new.target` outside functions.
#[test]
fn return_and_new_target() {
    assert_eq!(err("return;"), K::ReturnOutside);
    assert_eq!(err("{ return 1; }"), K::ReturnOutside);
    ok("function f() { return; } (function () { return 1; }); () => { return; };");
    assert_eq!(err("new.target"), K::NewTargetOutside);
    assert_eq!(err("() => new.target"), K::NewTargetOutside);
    ok("function f() { new.target; () => new.target; }");
    ok("({ m() { return new.target; } })");
    assert_eq!(
        tree("function f() { return new new.target; }"),
        "(script (function f () (return (new new.target))))"
    );
}

// §14.2.1, §14.3.1.1, §14.12.1, §14.15.1, §15.2.1, §16.1.1: names
// declared twice.
#[test]
fn redeclarations() {
    for src in [
        "let a; let a;",
        "let a; var a;",
        "var a; let a;",
        "const a = 1; let a;",
        "let a; const a = 1;",
        "let a; { var a; }",
        "{ var a; } let a;",
        "{ { var a; } } let a;",
        "function f(a) { let a; }",
        "function f() { let a; function a() {} }",
        "let a; function a() {}",
        "function a() {} let a;",
        "{ function a() {} var a; }",
        "{ var a; function a() {} }",
        "{ function a() {} let a; }",
        "try {} catch (e) { let e; }",
        "switch (a) { case 1: let b; case 2: let b; }",
        "switch (a) { case 1: let b; default: var b; }",
        "for (let i;;) var i;",
        "for (let i in x) { var i; }",
        "for (const i in x) { { var i; } }",
        "(a) => { let a; }",
        "a => { const a = 1; }",
    ] {
        assert_eq!(err(src), K::Redeclaration, "{src}");
    }
    for src in [
        "var a; var a;",
        "var a; function a() {}",
        "function a() {} function a() {}",
        "function a() {} var a;",
        "{ let a; } var a;",
        "{ let a; } { let a; }",
        "let a; { let a; }",
        "let a; { { let a; } }",
        "function f(a) { var a; }",
        "function f(a) { function a() {} }",
        "function f() { var a; } let a;",
        "var a; (function () { let a; });",
        "(function () { var a; }); let a;",
        "let a; (function () { var a; });",
        "let a; (function a() { var a; });",
        "try {} catch (e) { { let e; } }",
        "try {} catch (e) {} let e;",
        "for (let i;;) { let i; }",
        "for (let i;;) {} for (let i;;) {}",
        "for (var i;;) {} let j;",
        "(a) => { var a; }",
        "let f; (function f() { let f; });",
        "switch (a) { case 1: { let b; } case 2: { let b; } }",
    ] {
        ok(src);
    }
    // Duplicate block functions are Annex B's in sloppy code (B.3.2.4),
    // as is a `var` redeclaring a catch parameter (B.3.4).
    assert_eq!(
        err("{ function a() {} function a() {} }"),
        K::NotSupported(Feature::AnnexB)
    );
    assert_eq!(
        strict("{ function a() {} function a() {} }"),
        K::Redeclaration
    );
    assert_eq!(
        err("try {} catch (e) { var e; }"),
        K::NotSupported(Feature::AnnexB)
    );
    assert_eq!(
        err("try {} catch (e) { { var e; } }"),
        K::NotSupported(Feature::AnnexB)
    );
    // B.3.4 relaxes only the Catch rule (§14.15.1): a `var` through a
    // catch parameter still conflicts with a `let`, `const` or block
    // function around it in its function (§14.2.1, §14.7.4.1, §16.1.1).
    for src in [
        "{ let e; try {} catch (e) { var e; } }",
        "{ const e = 1; try {} catch (e) { { var e; } } }",
        "{ function e() {} try {} catch (e) { var e; } }",
        "for (let e;;) { try {} catch (e) { var e; } }",
        "let e; try {} catch (e) { var e; }",
        "{ let e; try {} catch (e) { try {} catch (e) { var e; } } }",
    ] {
        assert_eq!(err(src), K::Redeclaration, "{src}");
    }
    // A parameter, a closed scope or another function's declaration
    // around it leaves only the catch parameter's Annex B case.
    for src in [
        "function f(e) { try {} catch (e) { var e; } }",
        "{ let e; } try {} catch (e) { var e; }",
        "let e; (function () { try {} catch (e) { var e; } });",
        "try {} catch (e) { { let e; } var e; }",
    ] {
        assert_eq!(err(src), K::NotSupported(Feature::AnnexB), "{src}");
    }
    assert_eq!(err("let let = 1;"), K::LetBinding);
    assert_eq!(err("const let = 1;"), K::LetBinding);
    assert_eq!(err("for (let let in x);"), K::LetBinding);
    assert_eq!(err("const a;"), K::MissingInitializer);
    assert_eq!(err("const a = 1, b;"), K::MissingInitializer);
    assert_eq!(err("for (const a;;);"), K::MissingInitializer);
    ok("for (const a in x);");
}

// §14.7.5.1: what a `for`-`in` head may declare.
#[test]
fn for_in_heads() {
    assert_eq!(err("for (let a = 1 in b);"), K::ForInInitializer);
    assert_eq!(err("for (const a = 1 in b);"), K::ForInInitializer);
    assert_eq!(strict("for (var a = 1 in b);"), K::ForInInitializer);
    assert_eq!(
        err("for (var a = 1 in b);"),
        K::NotSupported(Feature::AnnexB)
    );
    assert_eq!(err("for (var a, b in c);"), K::ForInMultiple);
    assert_eq!(err("for (let a, b in c);"), K::ForInMultiple);
    assert_eq!(err("for (var a, b of c);"), K::ForInMultiple);
    assert_eq!(err("for (var a = 1 of c);"), K::ForInInitializer);
    assert_eq!(err("for (let a = 1 of c);"), K::ForInInitializer);
    assert_eq!(err("for (a of b, c);"), K::Unexpected);
    assert_eq!(err("for (async of c);"), K::InvalidAssignmentTarget);
    assert_eq!(err("for (async\nof c);"), K::InvalidAssignmentTarget);
    ok("for (async of => {}; ; ) {}");
    ok(r"for (\u0061sync of c); for (\u006cet of c);");
    assert_eq!(err("for (let.p of c);"), K::InvalidAssignmentTarget);
    assert_eq!(err("for (a() of b);"), K::InvalidAssignmentTarget);
    assert_eq!(strict("for (eval of c);"), K::StrictEvalOrArguments);
    ok("for ((async) of c); for (var async of c); for (let of of c);");
}

// §14.6.1, §14.7.1.1, §14.13.1: declarations where only a statement may
// stand.
#[test]
fn declarations_in_statement_positions() {
    assert_eq!(
        err("if (a) function f() {}"),
        K::NotSupported(Feature::AnnexB)
    );
    assert_eq!(strict("if (a) function f() {}"), K::FunctionInStatement);
    assert_eq!(
        err("if (a) ; else function f() {}"),
        K::NotSupported(Feature::AnnexB)
    );
    assert_eq!(err("while (a) function f() {}"), K::FunctionInStatement);
    assert_eq!(err("for (;;) function f() {}"), K::FunctionInStatement);
    assert_eq!(err("do function f() {} while (0)"), K::FunctionInStatement);
    assert_eq!(err("a: function f() {}"), K::NotSupported(Feature::AnnexB));
    assert_eq!(strict("a: function f() {}"), K::FunctionInStatement);
    assert_eq!(err("if (a) b: function f() {}"), K::FunctionInStatement);
    assert_eq!(err("while (a) b: function f() {}"), K::FunctionInStatement);
    // Annex B admits a plain function there, never a generator or an
    // async function, so those are refused as such whatever the stage.
    for src in [
        "if (a) function* f() {}",
        "if (a) ; else function* f() {}",
        "a: function* f() {}",
        "if (a) async function f() {}",
        "while (a) async function f() {}",
        "a: async function f() {}",
        "if (a) b: async function f() {}",
    ] {
        assert_eq!(err(src), K::FunctionInStatement, "{src}");
    }
    ok("async function f() {}");
    ok("if (a) async\nfunction f() {}");
    assert_eq!(err("if (a) const b = 1;"), K::LexicalInStatement);
    assert_eq!(err("while (a) const b = 1;"), K::LexicalInStatement);
    assert_eq!(err("if (a) let [b] = c;"), K::LexicalInStatement);
    assert_eq!(err("a: let [b] = c;"), K::LexicalInStatement);
    // A ClassDeclaration is a Declaration (§14), never a Statement or a
    // LabelledItem (§14.13), whatever the stage that parses classes.
    for src in [
        "if (a) class A {}",
        "if (a) ; else class A {}",
        "while (a) class A {}",
        "do class A {} while (0)",
        "for (;;) class A {}",
        "a: class A {}",
        "if (a) b: class A {}",
    ] {
        assert_eq!(err(src), K::LexicalInStatement, "{src}");
        assert_eq!(strict(src), K::LexicalInStatement, "{src}");
    }
    ok("{ class A {} }");
    ok("if (a) { function f() {} } while (a) { let b; }");
}

#[test]
fn try_needs_a_handler() {
    assert_eq!(err("try {}"), K::TryWithoutHandler);
    assert_eq!(err("try {} a;"), K::TryWithoutHandler);
}

#[test]
fn for_await_heads() {
    ok("async function f(){for\nawait (async of x);for await (const [a] of y);}");
    ok("let f=async()=>{for await (var a of x);}");
    for src in [
        "function f(){for await (a of b);}",
        "async function f(){function g(){for await (a of b);}}",
        "async function f(){for await (;;);}",
        "async function f(){for await (a in b);}",
        "async function f(){for await (a;b;c);}",
        "async function f(){for await (var a in b);}",
    ] {
        assert_eq!(err(src), K::Unexpected, "{src}");
    }
}

// The syntax a later stage parses is refused by name.
#[test]
fn refusals_name_their_feature() {
    for (src, feature) in [
        ("import('a')", Feature::Modules),
        ("with (a) b;", Feature::With),
        ("if (a) function f() {}", Feature::AnnexB),
    ] {
        let e = parse(src).err().unwrap();
        assert_eq!(e.kind, K::NotSupported(feature), "{src}");
        assert!(e.kind.message().ends_with("not supported yet"), "{src}");
    }
}

// Every error kind has its own message.
#[test]
fn every_error_has_a_message() {
    use K::*;
    let all = [
        Lex(ErrorKind::InvalidCharacter),
        Unexpected,
        UnexpectedEnd,
        NotSupported(Feature::Modules),
        TooDeep,
        OutOfMemory,
        TooLarge,
        Internal,
        ReservedWord,
        EscapedKeyword,
        StrictReservedWord,
        StrictEvalOrArguments,
        StrictDelete,
        StrictWith,
        FunctionInStatement,
        LexicalInStatement,
        DuplicateParameter,
        Redeclaration,
        LetBinding,
        MissingInitializer,
        ForInInitializer,
        ForInMultiple,
        InvalidAssignmentTarget,
        InvalidArrowParameters,
        LineBreakBeforeArrow,
        LineBreakAfterThrow,
        UnaryBeforeExponent,
        MixedCoalesce,
        InvalidTemplateEscape,
        TemplateInOptionalChain,
        OptionalChainInNew,
        DuplicateProto,
        AccessorParameters,
        DuplicateDefault,
        DuplicateLabel,
        UndefinedLabel,
        ContinueToNonLoop,
        BreakOutside,
        ContinueOutside,
        ReturnOutside,
        NewTargetOutside,
        InvalidRegExp,
        TryWithoutHandler,
    ];
    for (i, kind) in all.iter().enumerate() {
        // No wildcard: a new kind fails to compile until listed.
        match kind {
            Lex(_)
            | Unexpected
            | Internal
            | UnexpectedEnd
            | NotSupported(_)
            | TooDeep
            | OutOfMemory
            | TooLarge
            | ReservedWord
            | EscapedKeyword
            | StrictReservedWord
            | StrictEvalOrArguments
            | StrictDelete
            | StrictWith
            | FunctionInStatement
            | LexicalInStatement
            | DuplicateParameter
            | Redeclaration
            | LetBinding
            | MissingInitializer
            | ForInInitializer
            | ForInMultiple
            | InvalidAssignmentTarget
            | InvalidArrowParameters
            | LineBreakBeforeArrow
            | LineBreakAfterThrow
            | UnaryBeforeExponent
            | MixedCoalesce
            | InvalidTemplateEscape
            | TemplateInOptionalChain
            | OptionalChainInNew
            | DuplicateProto
            | AccessorParameters
            | DuplicateDefault
            | DuplicateLabel
            | UndefinedLabel
            | ContinueToNonLoop
            | BreakOutside
            | ContinueOutside
            | ReturnOutside
            | NewTargetOutside
            | InvalidRegExp
            | TryWithoutHandler => {}
        }
        assert!(!kind.message().is_empty());
        for other in all.iter().skip(i + 1) {
            assert_ne!(kind.message(), other.message(), "{kind:?} {other:?}");
        }
    }
    const FEATURES: &[Feature] = &[Feature::Modules, Feature::With, Feature::AnnexB];
    for (i, f) in FEATURES.iter().enumerate() {
        for g in FEATURES.iter().skip(i + 1) {
            assert_ne!(f.message(), g.message());
        }
    }
}

// Errors carry the span of what they refuse.
#[test]
fn error_spans() {
    let span = |src: &str| {
        let e = parse(src).err().unwrap();
        src[e.span.start as usize..e.span.end as usize].to_string()
    };
    assert_eq!(span("var if;"), "if");
    assert_eq!(span("a b"), "b");
    assert_eq!(span("let a; let a;"), "a");
    assert_eq!(span("1 = 2"), "1");
    assert_eq!(span("a: a: ;"), "a");
    assert_eq!(span("while (1) break nope;"), "nope");
    assert_eq!(span("x\n=> 1"), "=>");
    assert_eq!(span("'\\07'; 'use strict'"), "\\07");
    assert_eq!(span("`\\u{`"), "\\u{");
    assert_eq!(span("class A { #constructor }"), "#constructor");
    assert_eq!(span("-a ** b"), "-a");
    // `import` begins ImportCall and ImportMeta in a Script (§13.3.10,
    // §13.3.12), so what follows it is the first token no production
    // takes, at a statement's start or inside an expression alike.
    assert_eq!(span("import a from 'b';"), "a");
    assert_eq!(span("x = import a;"), "a");
    assert_eq!(err("x = import a;"), K::Unexpected);
    assert_eq!(span("x = import('a');"), "import");
    assert_eq!(err("x = import.meta;"), K::NotSupported(Feature::Modules));
    assert_eq!(err("import"), K::UnexpectedEnd);
    assert_eq!(span("export var a;"), "export");
    let e = parse("a +").err().unwrap();
    assert_eq!(e.kind, K::UnexpectedEnd);
    assert_eq!(e.span.start, 3);
}

// §15.1, §15.2, §15.3. Only simple lists permit duplicates or strict directives.
#[test]
fn formal_parameter_errors() {
    for src in [
        "function f(x,x=1){}",
        "function f(x=1,x){}",
        "function f(x,...x){}",
    ] {
        assert_eq!(err(src), K::DuplicateParameter, "{src}");
    }
    for src in [
        "(x,...a)",
        "function f(...x, y){}",
        "function f(...x,){}",
        "function f(x=1){'use strict'}",
        "'use strict'; (a=1)=>{'use strict'}",
        "function f(...a=1){}",
        "function f(async x){}",
        "function f(async ()=>1){}",
        "function f((class {})){}",
        "function f(a+=class {}){}",
        "function f(...[a]=1){}",
        "function f({...a},...[b],){}",
        "function f(x=>{let a;let a;}){}",
    ] {
        assert_eq!(err(src), K::Unexpected, "{src}");
    }
    for src in [
        "(...class {})=>0",
        "(...super.x)=>0",
        "(...import('x'))=>0",
        "function f(...class {}){}",
        "function f(...super.x){}",
        "function f(...import('x')){}",
    ] {
        assert_eq!(err(src), K::ReservedWord, "{src}");
    }
    for src in ["(...a,)=>0", "(...a=b)=>0", "(...async ()=>1)=>0"] {
        assert_eq!(err(src), K::InvalidArrowParameters, "{src}");
    }
}

// §13.15.5.1, §14.3.3, §14.15.1 and §15.1.1. Check the cover's
// interpretation at the target, keeping nested expressions separate.
#[test]
fn pattern_errors() {
    for src in ["for(var [a]=[] in o);", "for(var {a}={} in o);"] {
        assert_eq!(err(src), K::ForInInitializer, "{src}");
    }
    assert_eq!(err("({a=1});function* g(){}"), K::Unexpected);
    assert_eq!(err("a=>({b=2});function* g(){}"), K::Unexpected);
    assert_eq!(
        err("({__proto__:1,__proto__:2});function* g(){}"),
        K::DuplicateProto
    );
    assert_eq!(err("function f([a.b]){}"), K::InvalidAssignmentTarget);
    ok("({a=1,b=function(){return 3}}=o)");
    ok("({a=1,b=()=>({x:3})}=o)");
    for src in [
        "let [x];",
        "const {a:b};",
        "var [o.x]=[];",
        "let {x:y,y}=o",
        "let {let}=o",
        "([a,...b,]=a)",
        "({...x,y}=o)",
        "({...{x}}=o)",
        "let {a(){}}=o",
        "try{}catch([a]){var a}",
        "a=>({a=1})",
        "let {a={b=1}}=o",
        "function f([a],a){}",
        "([a,b=3],{a})=>0",
        "function f([a]){'use strict'}",
        "({[x]: (a+b)}=o)",
        "let [...x=y]=[]",
        "let [a+=1]=[]",
        "([x?.y]=z)",
        "'use strict'; let {x:arguments}=o",
    ] {
        assert!(parse(src).is_err(), "{src}");
    }
}
