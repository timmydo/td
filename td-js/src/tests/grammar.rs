//! The productions the core subset parses, automatic semicolon insertion
//! and the goal symbols, each fixture citing its section of ECMA-262.

use super::{err, expr, tree};
use crate::ParseErrorKind as K;

// §13.2 PrimaryExpression.
#[test]
fn primary_expressions() {
    assert_eq!(expr("this"), "this");
    assert_eq!(expr("null"), "null");
    assert_eq!(expr("true"), "true");
    assert_eq!(expr("false"), "false");
    assert_eq!(expr("abc"), "abc");
    assert_eq!(expr("$_a1"), "$_a1");
    assert_eq!(expr("\\u0061b"), "ab");
    assert_eq!(expr("42"), "42");
    assert_eq!(expr("0x1f"), "31");
    assert_eq!(expr("'a\\nb'"), "\"a\\nb\"");
    assert_eq!(expr("12n"), "12n");
    assert_eq!(expr("/a+/gi"), "/a+/gi");
    assert_eq!(expr("(a)"), "(paren a)");
    assert_eq!(expr("((a))"), "(paren (paren a))");
    assert_eq!(expr("(a, b)"), "(paren (, a b))");
    // Sloppy script code: these words are identifiers (§13.1).
    assert_eq!(expr("yield"), "yield");
    assert_eq!(expr("await"), "await");
    assert_eq!(expr("let"), "let");
    assert_eq!(expr("async"), "async");
    assert_eq!(expr("static"), "static");
}

// §13.2.4 ArrayLiteral: elisions are holes; a trailing comma adds none.
#[test]
fn array_literals() {
    assert_eq!(expr("[]"), "(array)");
    assert_eq!(expr("[a]"), "(array a)");
    assert_eq!(expr("[a,]"), "(array a)");
    assert_eq!(expr("[,]"), "(array hole)");
    assert_eq!(expr("[a,,b]"), "(array a hole b)");
    assert_eq!(expr("[a,,]"), "(array a hole)");
    assert_eq!(expr("[,,a]"), "(array hole hole a)");
    assert_eq!(
        expr("[[a], [b, [c]]]"),
        "(array (array a) (array b (array c)))"
    );
    assert_eq!(expr("[...a]"), "(array (... a))");
    assert_eq!(err("[...]"), K::Unexpected);
    assert_eq!(err("[a"), K::UnexpectedEnd);
    assert_eq!(err("[a b]"), K::Unexpected);
}

// §13.2.5 ObjectLiteral: every PropertyDefinition the subset takes.
#[test]
fn object_literals() {
    assert_eq!(expr("({})"), "(paren (object))");
    assert_eq!(expr("({a: 1, b})"), "(paren (object (init a 1) (short b)))");
    assert_eq!(expr("({a: 1,})"), "(paren (object (init a 1)))");
    assert_eq!(
        expr("({'s': 1, 2: 3, 4n: 5, [k]: 6})"),
        "(paren (object (init \"s\" 1) (init 2 3) (init 4n 5) (init [k] 6)))"
    );
    // A reserved word is a PropertyName (§13.2.5, IdentifierName).
    assert_eq!(
        expr("({if: 1, class: 2, v\\u0061r: 3})"),
        "(paren (object (init if 1) (init class 2) (init var 3)))"
    );
    assert_eq!(
        expr("({m(a) { return a; }})"),
        "(paren (object (method-of m (method (a) (return a)))))"
    );
    assert_eq!(
        expr("({get g() {}, set s(v) {}})"),
        "(paren (object (get g (getter ())) (set s (setter (v)))))"
    );
    assert_eq!(
        expr("({get [k]() {}, set 'q'(v) {}, get 1() {}})"),
        "(paren (object (get [k] (getter ())) (set \"q\" (setter (v))) (get 1 (getter ()))))"
    );
    // `get`, `set` and `async` are names where no key follows.
    assert_eq!(
        expr("({get: 1, set: 2, async: 3})"),
        "(paren (object (init get 1) (init set 2) (init async 3)))"
    );
    assert_eq!(
        expr("({get, set, async})"),
        "(paren (object (short get) (short set) (short async)))"
    );
    assert_eq!(
        expr("({get() {}, set() {}, async() {}})"),
        "(paren (object (method-of get (method ())) (method-of set (method ())) (method-of async (method ()))))"
    );
    assert_eq!(err("({if})"), K::Unexpected);
    assert_eq!(err("({'a'})"), K::Unexpected);
    assert_eq!(err("({a b})"), K::Unexpected);
    assert_eq!(err("({,})"), K::Unexpected);
    assert_eq!(expr("({...a})"), "(paren (object (... a)))");
    assert_eq!(err("({...})"), K::Unexpected);
    assert_eq!(err("({...a:1})"), K::Unexpected);
    assert_eq!(
        err("({__proto__:null,...a,__proto__:null})"),
        K::DuplicateProto
    );
    assert_eq!(
        expr("({async m() {}})"),
        "(paren (object (method-of m (async method ()))))"
    );
    assert_eq!(err("({#a: 1})"), K::Unexpected);
}

// §13.2.8 Template literals, and the TemplateTail goal re-lexed after a
// substitution (§12, InputElementTemplateTail).
#[test]
fn templates() {
    assert_eq!(expr("``"), "(template \"\")");
    assert_eq!(expr("`a\\tb`"), "(template \"a\\tb\")");
    assert_eq!(expr("`a${b}c`"), "(template \"a\" b \"c\")");
    assert_eq!(expr("`${a}${b}`"), "(template \"\" a \"\" b \"\")");
    assert_eq!(
        expr("`a${`b${c}d`}e`"),
        "(template \"a\" (template \"b\" c \"d\") \"e\")"
    );
    // A `}` inside a substitution that closes something else is not the
    // template's.
    assert_eq!(
        expr("`${ {a: 1}.a }`"),
        "(template \"\" (. (object (init a 1)) a) \"\")"
    );
    assert_eq!(
        expr("`${ function () { return 1 } }`"),
        "(template \"\" (function-expr () (return 1)) \"\")"
    );
    assert_eq!(
        expr("`${ x => { y } }z`"),
        "(template \"\" (arrow (x) (expr y)) \"z\")"
    );
    assert_eq!(expr("`${a, b}`"), "(template \"\" (, a b) \"\")");
    assert_eq!(err("`${a b}`"), K::Unexpected);
    assert_eq!(err("`${a}"), K::Lex(crate::ErrorKind::UnterminatedTemplate));
    assert_eq!(err("`${}`"), K::Unexpected);
}

// §13.3 Left-hand-side expressions: members, calls, `new` with and
// without arguments, tagged templates.
#[test]
fn member_call_and_new() {
    assert_eq!(expr("a.b.c"), "(. (. a b) c)");
    assert_eq!(expr("a[b][c]"), "([] ([] a b) c)");
    assert_eq!(expr("a.if.class"), "(. (. a if) class)");
    assert_eq!(expr("a.v\\u0061r"), "(. a var)");
    assert_eq!(expr("f()"), "(call f)");
    assert_eq!(expr("f(a, b,)"), "(call f a b)");
    assert_eq!(expr("f(a)(b)"), "(call (call f a) b)");
    assert_eq!(expr("a.b(c)[d]"), "([] (call (. a b) c) d)");
    assert_eq!(expr("new X"), "(new X)");
    assert_eq!(expr("new X(a)"), "(new X a)");
    assert_eq!(expr("new X.y(z)"), "(new (. X y) z)");
    assert_eq!(expr("new X().y"), "(. (new X) y)");
    assert_eq!(expr("new X()()"), "(call (new X))");
    assert_eq!(expr("new new X()()"), "(new (new X))");
    assert_eq!(expr("new new X"), "(new (new X))");
    assert_eq!(expr("new X[a](b)"), "(new ([] X a) b)");
    assert_eq!(expr("new (f())()"), "(new (paren (call f)))");
    assert_eq!(expr("tag`a`"), "(tag tag (template \"a\"))");
    assert_eq!(expr("a.b`x${y}`"), "(tag (. a b) (template \"x\" y \"\"))");
    assert_eq!(expr("new tag`a`"), "(new (tag tag (template \"a\")))");
    // A tagged template keeps an escape with no template value
    // (§13.2.8.6).
    assert_eq!(expr("tag`\\unicode`"), "(tag tag (template <invalid>))");
    assert_eq!(expr("f(...a)"), "(call f (... a))");
    assert_eq!(err("f(...a,,)"), K::Unexpected);
    assert_eq!(err("f(a,,)"), K::Unexpected);
    assert_eq!(err("a.#b"), K::Unexpected);
    assert_eq!(err("a.1"), K::Unexpected);
    assert_eq!(err("a."), K::UnexpectedEnd);
    assert_eq!(err("super.a"), K::Unexpected);
    assert_eq!(expr("import(a)"), "(import a)");
    assert_eq!(expr("import(a,)"), "(import a)");
    for src in ["import()", "import(...xs)", "new import(x)", "import?.(x)"] {
        assert_eq!(err(src), K::Unexpected, "{src}");
    }
    assert_eq!(expr("import(a,b,)"), "(import a b)");
    assert_eq!(expr("import.source(a)"), "(import.source a)");
    assert_eq!(expr("import.defer(a,b)"), "(import.defer a b)");
    for src in ["import(a,b,c)", "import.defer()", "new import.defer(a)"] {
        assert_eq!(err(src), K::Unexpected, "{src}");
    }
    assert_eq!(err("import.source"), K::UnexpectedEnd);
    assert_eq!(err("import.meta"), K::Unexpected);
}

// §13.3.9 Optional chains: the whole chain is one `Chain`.
#[test]
fn optional_chains() {
    assert_eq!(expr("a?.b"), "(chain (?. a b))");
    assert_eq!(expr("a?.b.c"), "(chain (. (?. a b) c))");
    assert_eq!(expr("a?.[b]"), "(chain (?.[] a b))");
    assert_eq!(expr("a?.(b)"), "(chain (?call a b))");
    assert_eq!(expr("a?.b(c)?.d"), "(chain (?. (call (?. a b) c) d))");
    assert_eq!(expr("(a?.b).c"), "(. (paren (chain (?. a b))) c)");
    assert_eq!(expr("a?.if"), "(chain (?. a if))");
    // `?.` before a digit is `?` and a number (§12.8).
    assert_eq!(expr("a?.5:1"), "(? a 0.5 1)");
    assert_eq!(expr("new (a?.b)()"), "(new (paren (chain (?. a b))))");
}

// §13.4 Update expressions and §13.5 unary operators.
#[test]
fn update_and_unary() {
    assert_eq!(expr("a++"), "(post++ a)");
    assert_eq!(expr("a--"), "(post-- a)");
    assert_eq!(expr("++a"), "(++pre a)");
    assert_eq!(expr("--a.b"), "(--pre (. a b))");
    assert_eq!(expr("a.b++"), "(post++ (. a b))");
    assert_eq!(expr("(a)++"), "(post++ (paren a))");
    assert_eq!(expr("!a"), "(! a)");
    assert_eq!(expr("- - a"), "(- (- a))");
    assert_eq!(expr("-a * b"), "(* (- a) b)");
    assert_eq!(expr("typeof a + b"), "(+ (typeof a) b)");
    assert_eq!(expr("void 0"), "(void 0)");
    assert_eq!(expr("delete a.b"), "(delete (. a b))");
    assert_eq!(expr("~!+a"), "(~ (! (+ a)))");
    assert_eq!(expr("!a++"), "(! (post++ a))");
    assert_eq!(expr("typeof typeof a"), "(typeof (typeof a))");
}

// §13.6 to §13.13: precedence and associativity.
#[test]
fn binary_precedence() {
    assert_eq!(expr("a + b * c"), "(+ a (* b c))");
    assert_eq!(expr("a * b + c"), "(+ (* a b) c)");
    assert_eq!(expr("a - b - c"), "(- (- a b) c)");
    assert_eq!(expr("a / b / c"), "(/ (/ a b) c)");
    assert_eq!(expr("a % b * c"), "(* (% a b) c)");
    assert_eq!(expr("a ** b ** c"), "(** a (** b c))");
    assert_eq!(expr("a * b ** c"), "(* a (** b c))");
    assert_eq!(expr("a ** b * c"), "(* (** a b) c)");
    assert_eq!(expr("a ** -b"), "(** a (- b))");
    assert_eq!(expr("(-a) ** b"), "(** (paren (- a)) b)");
    assert_eq!(expr("++a ** b"), "(** (++pre a) b)");
    assert_eq!(expr("a << b + c"), "(<< a (+ b c))");
    assert_eq!(expr("a >> b >>> c"), "(>>> (>> a b) c)");
    assert_eq!(expr("a < b << c"), "(< a (<< b c))");
    assert_eq!(expr("a < b == c < d"), "(== (< a b) (< c d))");
    assert_eq!(expr("a in b instanceof c"), "(instanceof (in a b) c)");
    assert_eq!(expr("a <= b >= c"), "(>= (<= a b) c)");
    assert_eq!(expr("a === b !== c != d"), "(!= (!== (=== a b) c) d)");
    assert_eq!(expr("a & b == c"), "(& a (== b c))");
    assert_eq!(expr("a | b ^ c & d"), "(| a (^ b (& c d)))");
    assert_eq!(expr("a || b && c"), "(|| a (&& b c))");
    assert_eq!(expr("a && b || c"), "(|| (&& a b) c)");
    assert_eq!(expr("a && b | c"), "(&& a (| b c))");
    assert_eq!(expr("a ?? b ?? c"), "(?? (?? a b) c)");
    assert_eq!(expr("a ?? b | c"), "(?? a (| b c))");
    assert_eq!(expr("a ?? (b || c)"), "(?? a (paren (|| b c)))");
    assert_eq!(expr("(a && b) ?? c"), "(?? (paren (&& a b)) c)");
    assert_eq!(
        expr("a || b ** c * d + e << f < g == h & i ^ j | k && l"),
        "(|| a (&& (| (^ (& (== (< (<< (+ (* (** b c) d) e) f) g) h) i) j) k) l))"
    );
}

// §13.14 Conditional, §13.15 assignment, §13.16 comma.
#[test]
fn conditional_assignment_sequence() {
    assert_eq!(expr("a ? b : c"), "(? a b c)");
    assert_eq!(expr("a ? b : c ? d : e"), "(? a b (? c d e))");
    assert_eq!(expr("a ? b ? c : d : e"), "(? a (? b c d) e)");
    assert_eq!(expr("a || b ? c : d"), "(? (|| a b) c d)");
    assert_eq!(expr("a ? b : c = d"), "(? a b (= c d))");
    assert_eq!(expr("a = b = c"), "(= a (= b c))");
    assert_eq!(expr("a = b ? c : d"), "(= a (? b c d))");
    assert_eq!(expr("a.b = c"), "(= (. a b) c)");
    assert_eq!(expr("a[b] = c"), "(= ([] a b) c)");
    assert_eq!(expr("(a) = b"), "(= (paren a) b)");
    assert_eq!(expr("((a.b)) = c"), "(= (paren (paren (. a b))) c)");
    for op in [
        "+=", "-=", "*=", "/=", "%=", "**=", "<<=", ">>=", ">>>=", "&=", "|=", "^=", "&&=", "||=",
        "??=",
    ] {
        assert_eq!(expr(&format!("a {op} b")), format!("({op} a b)"));
    }
    assert_eq!(expr("a, b, c"), "(, a b c)");
    assert_eq!(expr("a = 1, b = 2"), "(, (= a 1) (= b 2))");
    assert_eq!(expr("a ? (b, c) : d"), "(? a (paren (, b c)) d)");
    assert_eq!(err("a ? b, c : d"), K::Unexpected);
    assert_eq!(err("a ? b"), K::UnexpectedEnd);
    // The consequent takes `in` even where the conditional may not
    // (§13.14, AssignmentExpression[+In]).
    assert_eq!(
        tree("for (a ? b in c : d;;);"),
        "(script (for (? a (in b c) d) _ _ (empty)))"
    );
}

// §15.6. Both grammar parameters apply in an async generator. Yield
// takes an assignment expression while await takes a unary expression.
#[test]
fn async_generators() {
    assert_eq!(
        tree("async function* f(x){yield await x + 1; yield* await x}"),
        "(script (async function* f (x) (expr (yield (+ (await x) 1))) (expr (yield* (await x)))))"
    );
    assert_eq!(
        expr("(async function*(){return await (yield x)})"),
        "(paren (async function-expr* () (return (await (paren (yield x))))))"
    );
    assert_eq!(
        expr("({async *m(){yield\nawait x}})"),
        "(paren (object (method-of m (async method* () (expr (yield _)) (expr (await x))))))"
    );
    let p = super::ok("async function *f(x){yield* await x} ({async *[k](){yield await f()}})");
    let q = super::ok(&super::tree::print(&p));
    assert!(super::tree::same(&p, p.root, &q, q.root));
}

// §15.8–15.9 Async functions, methods, arrow heads and await precedence.
#[test]
fn async_functions() {
    assert_eq!(
        expr("async x => await f(x) + 2"),
        "(async arrow= (x) (+ (await (call f x)) 2))"
    );
    assert_eq!(
        expr("async (a, b,) => { return await await a }"),
        "(async arrow (a b) (return (await (await a))))"
    );
    assert_eq!(
        expr("(async function f(x){return await x})"),
        "(paren (async function-expr f (x) (return (await x))))"
    );
    let p = super::ok("async function f(x){return await x} let a = async x => await x; ({async [k](){ await a() }})");
    let q = super::ok(&super::tree::print(&p));
    assert!(super::tree::same(&p, p.root, &q, q.root));
}

// §15.3 Arrow functions, through
// CoverParenthesizedExpressionAndArrowParameterList (§13.2).
#[test]
fn arrow_functions() {
    assert_eq!(expr("x => x"), "(arrow= (x) x)");
    assert_eq!(expr("(x) => x"), "(arrow= (x) x)");
    assert_eq!(expr("() => 1"), "(arrow= () 1)");
    assert_eq!(expr("(a, b) => a + b"), "(arrow= (a b) (+ a b))");
    assert_eq!(expr("(a, b,) => a"), "(arrow= (a b) a)");
    assert_eq!(expr("(a,) => a"), "(arrow= (a) a)");
    assert_eq!(expr("x => { return x; }"), "(arrow (x) (return x))");
    assert_eq!(expr("x => y => z"), "(arrow= (x) (arrow= (y) z))");
    assert_eq!(expr("x => ({})"), "(arrow= (x) (paren (object)))");
    assert_eq!(expr("x => {}"), "(arrow (x))");
    assert_eq!(expr("f(x => 1, y)"), "(call f (arrow= (x) 1) y)");
    assert_eq!(expr("a ? (b) => c : d"), "(? a (arrow= (b) c) d)");
    assert_eq!(expr("a = () => b, c"), "(, (= a (arrow= () b)) c)");
    assert_eq!(expr("yield => 1"), "(arrow= (yield) 1)");
    assert_eq!(expr("async => async"), "(arrow= (async) async)");
    assert_eq!(expr("(async)"), "(paren async)");
    assert_eq!(expr("async(a, b)"), "(call async a b)");
    assert_eq!(err("()"), K::Unexpected);
    assert_eq!(err("() + 1"), K::Unexpected);
    assert_eq!(err("(a,)"), K::Unexpected);
    assert_eq!(err("(a, b,) + 1"), K::Unexpected);
    assert_eq!(err("x => {} + 1"), K::Unexpected);
    assert_eq!(err("x => {}()"), K::Unexpected);
    tree("(...a) => 1");
    tree("(a, ...b) => 1");
}

// §15.1, §15.2 Function declarations and expressions.
#[test]
fn functions() {
    assert_eq!(tree("function f() {}"), "(script (function f ()))");
    assert_eq!(
        tree("function f(a, b,) { return a; }"),
        "(script (function f (a b) (return a)))"
    );
    assert_eq!(expr("(function () {})"), "(paren (function-expr ()))");
    assert_eq!(expr("(function g(a) {})"), "(paren (function-expr g (a)))");
    assert_eq!(
        tree("function f() { function g() { return function () {}; } }"),
        "(script (function f () (function g () (return (function-expr ())))))"
    );
    assert_eq!(err("function () {}"), K::Unexpected);
    assert_eq!(err("function f(a b) {}"), K::Unexpected);
    assert_eq!(err("function f(,) {}"), K::Unexpected);
    assert_eq!(err("function f(a,,) {}"), K::Unexpected);
    assert_eq!(err("function f() {"), K::UnexpectedEnd);
    tree("function* g() {}");
    tree("(function* () {})");
    assert_eq!(
        tree("async function f() {}"),
        "(script (async function f ()))"
    );
    tree("function f(a = 1) {}");
    tree("function f(...a) {}");
    tree("function f([a]) {}");
    tree("function f({a}) {}");
    super::ok("class A {}");
    super::ok("(class {})");
}

// §14.3 Declarations and the variable statement.
#[test]
fn declarations() {
    assert_eq!(tree("var a;"), "(script (var a))");
    assert_eq!(tree("var a = 1, b;"), "(script (var (a 1) b))");
    assert_eq!(tree("let a = 1;"), "(script (let (a 1)))");
    assert_eq!(tree("const a = 1, b = 2;"), "(script (const (a 1) (b 2)))");
    assert_eq!(tree("var let = 1;"), "(script (var (let 1)))");
    // `let` then a binding on the next line is still a declaration.
    assert_eq!(tree("let\na = 1"), "(script (let (a 1)))");
    // `let` that no binding follows is an identifier in sloppy code.
    assert_eq!(tree("let = 1;"), "(script (expr (= let 1)))");
    assert_eq!(tree("let.a;"), "(script (expr (. let a)))");
    assert_eq!(tree("let in a;"), "(script (expr (in let a)))");
    tree("let [a] = b;");
    tree("let {a} = b;");
    tree("var [a] = b;");
    assert_eq!(err("var a = 1 var b"), K::Unexpected);
    assert_eq!(err("var 1;"), K::Unexpected);
}

// §14.6 to §14.10, §14.12, §14.14, §14.15, §14.16: control statements.
#[test]
fn control_statements() {
    assert_eq!(tree("if (a) b;"), "(script (if a (expr b)))");
    assert_eq!(
        tree("if (a) b; else c;"),
        "(script (if a (expr b) (expr c)))"
    );
    // The `else` is the nearest `if`'s (§14.6).
    assert_eq!(
        tree("if (a) if (b) c; else d;"),
        "(script (if a (if b (expr c) (expr d))))"
    );
    assert_eq!(tree("while (a) b;"), "(script (while a (expr b)))");
    assert_eq!(tree("do a; while (b);"), "(script (do (expr a) b))");
    assert_eq!(tree("for (;;);"), "(script (for _ _ _ (empty)))");
    assert_eq!(
        tree("for (var i = 0; i < n; i++) f(i);"),
        "(script (for (var (i 0)) (< i n) (post++ i) (expr (call f i))))"
    );
    assert_eq!(
        tree("for (let i = 0, j;;) {}"),
        "(script (for (let (i 0) j) _ _ (block)))"
    );
    assert_eq!(tree("for (i = 0;;);"), "(script (for (= i 0) _ _ (empty)))");
    assert_eq!(tree("for (let;;);"), "(script (for let _ _ (empty)))");
    assert_eq!(tree("for (a in b);"), "(script (for-in a b (empty)))");
    assert_eq!(
        tree("for (a.b in c);"),
        "(script (for-in (. a b) c (empty)))"
    );
    assert_eq!(
        tree("for ((a) in c);"),
        "(script (for-in (paren a) c (empty)))"
    );
    assert_eq!(
        tree("for (var a in b);"),
        "(script (for-in (var a) b (empty)))"
    );
    assert_eq!(
        tree("for (let a in b);"),
        "(script (for-in (let a) b (empty)))"
    );
    assert_eq!(
        tree("for (const a in b);"),
        "(script (for-in (const a) b (empty)))"
    );
    assert_eq!(tree("for (let in b);"), "(script (for-in let b (empty)))");
    // The `in` inside parentheses is the operator's (§14.7.4, [~In]).
    assert_eq!(
        tree("for (var a = (b in c);;);"),
        "(script (for (var (a (paren (in b c)))) _ _ (empty)))"
    );
    assert_eq!(tree("for (a of b);"), "(script (for-of a b (empty)))");
    assert_eq!(
        tree("for (let a of b);"),
        "(script (for-of (let a) b (empty)))"
    );
    assert_eq!(
        tree("for (const a of b);"),
        "(script (for-of (const a) b (empty)))"
    );
    assert_eq!(err("for await (a of b);"), K::Unexpected);
    assert!(tree("async function f(){for await (a of b);}").contains("(for-await-of a b (empty))"));
    assert_eq!(err("for (a; b);"), K::Unexpected);
    assert_eq!(
        tree("try {} catch (e) {}"),
        "(script (try (block) (catch e (block)) _))"
    );
    assert_eq!(
        tree("try {} catch {}"),
        "(script (try (block) (catch _ (block)) _))"
    );
    assert_eq!(
        tree("try {} finally {}"),
        "(script (try (block) _ (block)))"
    );
    assert_eq!(
        tree("try { a } catch (e) { b } finally { c }"),
        "(script (try (block (expr a)) (catch e (block (expr b))) (block (expr c))))"
    );
    tree("try {} catch ([e]) {}");
    assert_eq!(err("try a; catch (e) {}"), K::Unexpected);
    assert_eq!(tree("throw a;"), "(script (throw a))");
    assert_eq!(
        tree("switch (a) { case 1: b; case 2: default: c; d; }"),
        "(script (switch a (case 1 (expr b)) (case 2) (default (expr c) (expr d))))"
    );
    assert_eq!(tree("switch (a) {}"), "(script (switch a))");
    assert_eq!(err("switch (a) { b; }"), K::Unexpected);
    assert_eq!(tree("a: b;"), "(script (label a (expr b)))");
    assert_eq!(tree("a: b: c;"), "(script (label a (label b (expr c))))");
    assert_eq!(tree(";"), "(script (empty))");
    assert_eq!(tree("debugger;"), "(script (debugger))");
    assert_eq!(tree("{}"), "(script (block))");
    assert_eq!(
        tree("{ a; { b } }"),
        "(script (block (expr a) (block (expr b))))"
    );
    assert_eq!(
        tree("function f() { return; }"),
        "(script (function f () (return)))"
    );
    assert_eq!(
        tree("function f() { return a, b; }"),
        "(script (function f () (return (, a b))))"
    );
    assert_eq!(
        tree("while (1) { break; continue; }"),
        "(script (while 1 (block (break) (continue))))"
    );
    assert_eq!(
        tree("a: while (1) { break a; continue a; }"),
        "(script (label a (while 1 (block (break a) (continue a)))))"
    );
    assert_eq!(err("export var a;"), K::Unexpected);
    assert_eq!(err("import a from 'b';"), K::Unexpected);
    assert_eq!(err("}"), K::Unexpected);
    assert_eq!(err("{"), K::UnexpectedEnd);
}

// §11.2.1 Directive prologues decide strictness.
#[test]
fn directive_prologues() {
    assert_eq!(
        tree("'use strict';"),
        "(script strict (expr \"use strict\"))"
    );
    assert_eq!(
        tree("\"use strict\""),
        "(script strict (expr \"use strict\"))"
    );
    assert_eq!(
        tree("'a'; 'use strict';"),
        "(script strict (expr \"a\") (expr \"use strict\"))"
    );
    // Not a directive: an escape, a parenthesis, a later statement, a
    // longer expression.
    assert_eq!(tree("'use\\x20strict';"), "(script (expr \"use strict\"))");
    assert_eq!(
        tree("('use strict');"),
        "(script (expr (paren \"use strict\")))"
    );
    assert_eq!(
        tree("a; 'use strict';"),
        "(script (expr a) (expr \"use strict\"))"
    );
    assert_eq!(
        tree("'use strict' + a;"),
        "(script (expr (+ \"use strict\" a)))"
    );
    assert_eq!(
        tree("'use strict'.length;"),
        "(script (expr (. \"use strict\" length)))"
    );
    assert_eq!(
        tree("function f() { 'use strict'; }"),
        "(script (function f strict () (expr \"use strict\")))"
    );
    assert_eq!(
        tree("'use strict'; function f() {}"),
        "(script strict (expr \"use strict\") (function f strict ()))"
    );
    assert_eq!(
        tree("function f() { 'use strict'; return () => 1; }"),
        "(script (function f strict () (expr \"use strict\") (return (arrow= strict () 1))))"
    );
    // Strictness ends with the function.
    assert_eq!(
        tree("function f() { 'use strict'; } 010;"),
        "(script (function f strict () (expr \"use strict\")) (expr 8))"
    );
    let p = super::parse_with(
        "a;",
        crate::ParseOptions {
            strict: true,
            hash_key: super::KEY,
        },
    )
    .unwrap();
    assert_eq!(super::tree::dump(&p, p.root), "(script strict (expr a))");
}

// §12.10 Automatic semicolon insertion, each rule and exception.
#[test]
fn automatic_semicolon_insertion() {
    // Rule 1: an offending token after a line terminator, a `}`, or a
    // do-while's `)`.
    assert_eq!(tree("a\nb"), "(script (expr a) (expr b))");
    assert_eq!(tree("a /*\n*/ b"), "(script (expr a) (expr b))");
    assert_eq!(err("a /* */ b"), K::Unexpected);
    assert_eq!(err("a b"), K::Unexpected);
    assert_eq!(tree("{ a }"), "(script (block (expr a)))");
    assert_eq!(tree("{ a } b"), "(script (block (expr a)) (expr b))");
    assert_eq!(
        tree("do {} while (a) b"),
        "(script (do (block) a) (expr b))"
    );
    assert_eq!(
        tree("do ; while (a) /b/"),
        "(script (do (empty) a) (expr /b/))"
    );
    assert_eq!(
        tree("if (a) b\nelse c"),
        "(script (if a (expr b) (expr c)))"
    );
    assert_eq!(err("if (a) b else c"), K::Unexpected);
    // Rule 2: the end of the input.
    assert_eq!(tree("a"), "(script (expr a))");
    assert_eq!(tree("var a = 1"), "(script (var (a 1)))");
    assert_eq!(tree("debugger"), "(script (debugger))");
    // Not inserted where the grammar takes the token.
    assert_eq!(tree("a\n(b)"), "(script (expr (call a b)))");
    assert_eq!(tree("a\n[b]"), "(script (expr ([] a b)))");
    assert_eq!(tree("a\n`b`"), "(script (expr (tag a (template \"b\"))))");
    assert_eq!(tree("a\n/b/g"), "(script (expr (/ (/ a b) g)))");
    assert_eq!(tree("a\n+b"), "(script (expr (+ a b)))");
    assert_eq!(tree("a\n.b"), "(script (expr (. a b)))");
    assert_eq!(tree("a\n?.b"), "(script (expr (chain (?. a b))))");
    // Not inserted where it would make an empty statement or a `for`
    // head's semicolon.
    assert_eq!(err("if (a)\n}"), K::Unexpected);
    assert_eq!(err("if (a)\nelse b"), K::Unexpected);
    assert_eq!(err("for (a\nb\n) c"), K::Unexpected);
    assert_eq!(err("for (;\n) c"), K::Unexpected);
    // Restricted productions: a line terminator ends them (§12.10.1).
    assert_eq!(
        tree("function f() { return\na }"),
        "(script (function f () (return) (expr a)))"
    );
    assert_eq!(
        tree("function f() { return /*\n*/ a }"),
        "(script (function f () (return) (expr a)))"
    );
    assert_eq!(err("throw\na"), K::LineBreakAfterThrow);
    assert_eq!(
        tree("a: while (1) { break\na }"),
        "(script (label a (while 1 (block (break) (expr a)))))"
    );
    assert_eq!(
        tree("a: while (1) { continue\na }"),
        "(script (label a (while 1 (block (continue) (expr a)))))"
    );
    assert_eq!(tree("a\n++b"), "(script (expr a) (expr (++pre b)))");
    assert_eq!(tree("a\n--\nb"), "(script (expr a) (expr (--pre b)))");
    assert_eq!(tree("a++\nb"), "(script (expr (post++ a)) (expr b))");
    assert_eq!(err("a\n=> b"), K::LineBreakBeforeArrow);
    assert_eq!(err("(a)\n=> b"), K::LineBreakBeforeArrow);
    assert_eq!(err("()\n=> b"), K::LineBreakBeforeArrow);
    assert_eq!(
        tree("async\nfunction f() {}"),
        "(script (expr async) (function f ()))"
    );
    assert_eq!(
        tree("async\nx => x"),
        "(script (expr async) (expr (arrow= (x) x)))"
    );
    // `let` as an identifier where only a statement may stand (§14.5).
    assert_eq!(tree("if (a) let\nb"), "(script (if a (expr let)) (expr b))");
    assert_eq!(err("if (a) let b"), K::Unexpected);
}

// §12: the syntactic grammar chooses the goal; a `/` starts a regular
// expression only where an expression may begin.
#[test]
fn regexp_or_division() {
    assert_eq!(expr("a / b / c"), "(/ (/ a b) c)");
    assert_eq!(expr("a /= b"), "(/= a b)");
    assert_eq!(expr("/a/.test(b)"), "(call (. /a/ test) b)");
    assert_eq!(expr("x = /a/g"), "(= x /a/g)");
    assert_eq!(expr("(a) / b"), "(/ (paren a) b)");
    assert_eq!(expr("a[0] / b"), "(/ ([] a 0) b)");
    assert_eq!(expr("f() / b"), "(/ (call f) b)");
    assert_eq!(expr("a++ / b"), "(/ (post++ a) b)");
    assert_eq!(expr("typeof /a/"), "(typeof /a/)");
    assert_eq!(expr("a ? /b/ : /c/"), "(? a /b/ /c/)");
    assert_eq!(expr("[/a/, /=b/]"), "(array /a/ /=b/)");
    assert_eq!(expr("f(/a/)"), "(call f /a/)");
    assert_eq!(expr("x => /a/"), "(arrow= (x) /a/)");
    assert_eq!(expr("`${/a/}` / 2"), "(/ (template \"\" /a/ \"\") 2)");
    assert_eq!(tree("if (a) /b/.c"), "(script (if a (expr (. /b/ c))))");
    assert_eq!(tree("{}\n/a/"), "(script (block) (expr /a/))");
    assert_eq!(tree("{} /a/"), "(script (block) (expr /a/))");
    assert_eq!(expr("({} / 1)"), "(paren (/ (object) 1))");
    assert_eq!(
        tree("function f() { return /a/ }"),
        "(script (function f () (return /a/)))"
    );
    assert_eq!(
        tree("switch (a) { case /b/: }"),
        "(script (switch a (case /b/)))"
    );
    // After a statement that ends without an expression, a `/` on the
    // next line begins one: the token is lexed again as a regexp.
    assert_eq!(
        tree("var a\n/b/.test(c)"),
        "(script (var a) (expr (call (. /b/ test) c)))"
    );
    assert_eq!(
        tree("while (1) { break\n/x/.test(y) }"),
        "(script (while 1 (block (break) (expr (call (. /x/ test) y)))))"
    );
    assert_eq!(tree("debugger\n/x/"), "(script (debugger) (expr /x/))");
    assert_eq!(
        tree("x => {}\n/re/"),
        "(script (expr (arrow (x))) (expr /re/))"
    );
    // After an expression a `/` divides, even on a new line.
    assert_eq!(err("a\n/b/"), K::UnexpectedEnd);
}

// §8.1 and §8.2's early errors aside, a script is fine with what sloppy
// code allows of `yield` and `await` (§13.1.1).
#[test]
fn sloppy_identifiers() {
    assert_eq!(
        tree("var yield = 1, await = 2, static = 3; yield: ;"),
        "(script (var (yield 1) (await 2) (static 3)) (label yield (empty)))"
    );
    assert_eq!(
        tree("function let() {} function f(implements, package) {}"),
        "(script (function let ()) (function f (implements package)))"
    );
}
