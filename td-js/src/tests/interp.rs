//! The interpreter's fixtures: whole programs whose `print` output and
//! completion value are what the cited sections say.

use super::run::run;
use crate::Outcome;

#[track_caller]
fn prints(src: &str, expected: &str) {
    let r = run(src);
    assert_eq!(r.outcome, Outcome::Normal, "{src}\n{}", r.result);
    assert_eq!(r.out, expected, "{src}");
}

#[track_caller]
fn value(src: &str, expected: &str) {
    let r = run(src);
    assert_eq!(r.outcome, Outcome::Normal, "{src}\n{}", r.result);
    assert_eq!(r.result, expected, "{src}");
}

#[track_caller]
fn throws(src: &str, expected: &str) {
    let r = run(src);
    assert_eq!(r.outcome, Outcome::Threw, "{src}\n{}", r.result);
    assert_eq!(r.result, expected, "{src}");
}

/// Each `expr` evaluated in one script, printed one per line.
#[track_caller]
fn each(cases: &[(&str, &str)]) {
    let mut src = String::new();
    let mut want = String::new();
    for (expr, expected) in cases {
        src.push_str(&format!("print({expr});\n"));
        want.push_str(expected);
        want.push('\n');
    }
    let r = run(&src);
    assert_eq!(r.outcome, Outcome::Normal, "{}", r.result);
    let got: Vec<&str> = r.out.lines().collect();
    for (i, (expr, expected)) in cases.iter().enumerate() {
        assert_eq!(got.get(i).copied(), Some(*expected), "{expr}");
    }
}

#[test]
fn smoke() {
    prints("print(1 + 2)", "3\n");
    prints(
        "print('a', 1, true, null, undefined)",
        "a 1 true null undefined\n",
    );
    value("1; 2", "2");
}

/// §6.1.6.1.20 Number::toString, through `print`.
#[test]
fn number_to_string() {
    each(&[
        ("0", "0"),
        ("-0", "0"),
        ("1/3", "0.3333333333333333"),
        ("1e21", "1e+21"),
        ("1e20", "100000000000000000000"),
        ("123456789012345680000", "123456789012345680000"),
        ("1.5e-7", "1.5e-7"),
        ("0.000001", "0.000001"),
        ("1e-7", "1e-7"),
        ("-1.5", "-1.5"),
        ("5e-324", "5e-324"),
        ("1.7976931348623157e308", "1.7976931348623157e+308"),
        ("1/0", "Infinity"),
        ("-1/0", "-Infinity"),
        ("0/0", "NaN"),
        ("2147483647 + 1", "2147483648"),
        ("-2147483648 - 1", "-2147483649"),
        ("0.1 + 0.2", "0.30000000000000004"),
    ]);
}

/// §7.1.4.1.1 StringToNumber, §7.1.4 ToNumber.
#[test]
fn to_number() {
    each(&[
        ("+''", "0"),
        ("+'  '", "0"),
        ("+' 12 '", "12"),
        ("+'\\n\\t1.5\\u2028'", "1.5"),
        ("+'0x1F'", "31"),
        ("+'0o17'", "15"),
        ("+'0b101'", "5"),
        ("+'-0x1'", "NaN"),
        ("+'1e3'", "1000"),
        ("+'.5'", "0.5"),
        ("+'5.'", "5"),
        ("+'.'", "NaN"),
        ("+'1e'", "NaN"),
        ("+'Infinity'", "Infinity"),
        ("+'-Infinity'", "-Infinity"),
        ("+'infinity'", "NaN"),
        ("+'1_000'", "NaN"),
        ("+'12px'", "NaN"),
        ("+true", "1"),
        ("+false", "0"),
        ("+null", "0"),
        ("+undefined", "NaN"),
        ("+[]", "0"),
        ("+[5]", "5"),
        ("+{}", "NaN"),
        ("1/+'-0'", "-Infinity"),
    ]);
}

/// §7.2.15 IsLooselyEqual's table.
#[test]
fn loose_equality() {
    each(&[
        ("null == undefined", "true"),
        ("null == 0", "false"),
        ("undefined == 0", "false"),
        ("'' == 0", "true"),
        ("'0' == 0", "true"),
        ("'0' == false", "true"),
        ("'' == false", "true"),
        ("'1' == true", "true"),
        ("'2' == true", "false"),
        ("NaN == NaN", "false"),
        ("[] == ''", "true"),
        ("[0] == false", "true"),
        ("[1,2] == '1,2'", "true"),
        ("({}) == '[object Object]'", "true"),
        ("({valueOf() { return 7 }}) == 7", "true"),
        ("null == false", "false"),
        ("'a' == 'a'", "true"),
        ("'a' != 'b'", "true"),
        ("globalThis == globalThis", "true"),
        ("({}) == ({})", "false"),
    ]);
}

/// §7.2.16 IsStrictlyEqual, -0 and NaN.
#[test]
fn strict_equality() {
    each(&[
        ("0 === -0", "true"),
        ("NaN === NaN", "false"),
        ("1 === 1.0", "true"),
        ("'1' === 1", "false"),
        ("'ab' === 'a' + 'b'", "true"),
        ("null === undefined", "false"),
        ("1/0 === 1/-0", "false"),
    ]);
}

/// §7.2.13 IsLessThan: strings by code units, numbers otherwise, NaN
/// unordered.
#[test]
fn relational() {
    each(&[
        ("'a' < 'b'", "true"),
        ("'B' < 'a'", "true"),
        ("'10' < '9'", "true"),
        ("'10' < 9", "false"),
        ("10 < '9'", "false"),
        ("'abc' < 'abcd'", "true"),
        ("NaN < 1", "false"),
        ("NaN >= 1", "false"),
        ("undefined < 1", "false"),
        ("undefined >= 1", "false"),
        ("null < 1", "true"),
        ("null >= 0", "true"),
        ("1 <= 1", "true"),
        ("2 > 1", "true"),
        ("[2] > 1", "true"),
        ("-0 < 0", "false"),
        ("-0 <= 0", "true"),
    ]);
    // LeftFirst: `>` and `<=` convert their left operand first too.
    prints(
        "var log = ''; var a = {valueOf() { log += 'a'; return 1 }}, b = {valueOf() { log += 'b'; return 2 }};
         a < b; a > b; a <= b; a >= b; print(log)",
        "abababab\n",
    );
}

/// §13.15.3 ApplyStringOrNumericBinaryOperator, §6.1.6.1.
#[test]
fn arithmetic() {
    each(&[
        ("1 + '2'", "12"),
        ("'1' + 2", "12"),
        ("1 + 2 + '3'", "33"),
        ("'3' - 1", "2"),
        ("'3' * '4'", "12"),
        ("true + 1", "2"),
        ("null + 1", "1"),
        ("undefined + 1", "NaN"),
        ("[] + []", ""),
        ("[] + {}", "[object Object]"),
        ("[1] + [2]", "12"),
        ("1 / 0", "Infinity"),
        ("-1 / 0", "-Infinity"),
        ("1 / -0", "-Infinity"),
        ("0 / 0", "NaN"),
        ("5 % 3", "2"),
        ("-5 % 3", "-2"),
        ("5 % -3", "2"),
        ("1 / (-5 % 5)", "-Infinity"),
        ("5.5 % 2", "1.5"),
        ("1 % 0", "NaN"),
        ("2 ** 10", "1024"),
        ("2 ** -1", "0.5"),
        ("(-2) ** 3", "-8"),
        ("1 ** NaN", "NaN"),
        ("NaN ** 0", "1"),
        ("(-1) ** Infinity", "NaN"),
        ("2 ** 3 ** 2", "512"),
        ("-(2147483647 + 1)", "-2147483648"),
        ("1 / -(0)", "-Infinity"),
        ("2147483647 * 2", "4294967294"),
        ("-2147483648 * -1", "2147483648"),
        ("0.1 * 3", "0.30000000000000004"),
    ]);
}

/// §13.12 bitwise and §13.9 shift operators through ToInt32/ToUint32.
#[test]
fn bitwise() {
    each(&[
        ("5 & 3", "1"),
        ("5 | 3", "7"),
        ("5 ^ 3", "6"),
        ("~5", "-6"),
        ("~-1", "0"),
        ("1 << 31", "-2147483648"),
        ("1 << 32", "1"),
        ("-1 >>> 0", "4294967295"),
        ("-8 >> 1", "-4"),
        ("-8 >>> 28", "15"),
        ("4294967296 | 0", "0"),
        ("4294967297 | 0", "1"),
        ("2147483648 | 0", "-2147483648"),
        ("1e21 | 0", "-559939584"),
        ("-1e21 | 0", "559939584"),
        ("NaN | 0", "0"),
        ("Infinity | 0", "0"),
        ("1.9 | 0", "1"),
        ("-1.9 | 0", "-1"),
        ("'12' << 1", "24"),
    ]);
}

/// §13.5.3 typeof, an unresolvable reference included.
#[test]
fn type_of() {
    each(&[
        ("typeof undefined", "undefined"),
        ("typeof null", "object"),
        ("typeof 1", "number"),
        ("typeof 'a'", "string"),
        ("typeof true", "boolean"),
        ("typeof {}", "object"),
        ("typeof []", "object"),
        ("typeof function(){}", "function"),
        ("typeof (() => 1)", "function"),
        ("typeof notDeclared", "undefined"),
        ("typeof print", "function"),
    ]);
}

/// §13.13 binary logical operators and `??`, short-circuiting.
#[test]
fn logical() {
    each(&[
        ("0 || 'a'", "a"),
        ("1 && 'b'", "b"),
        ("0 && f()", "0"),
        ("1 || f()", "1"),
        ("null ?? 'd'", "d"),
        ("0 ?? 'd'", "0"),
        ("!0", "true"),
        ("!''", "true"),
        ("!'0'", "false"),
        ("!NaN", "true"),
        ("!{}", "false"),
    ]);
}

/// §10.2.11 FunctionDeclarationInstantiation and §16.1.7: hoisting of
/// `var` and function declarations; §9.1.1.1 TDZ.
#[test]
fn hoisting_and_tdz() {
    prints("print(x); var x = 1; print(x);", "undefined\n1\n");
    prints(
        "print(f()); function f() { return 'hoisted'; }",
        "hoisted\n",
    );
    throws(
        "print(y); let y = 1;",
        "ReferenceError: Cannot access 'y' before initialization",
    );
    throws(
        "function g() { return z; } g(); let z = 1;",
        "ReferenceError: Cannot access 'z' before initialization",
    );
    throws(
        "{ f(); let q = 1; function f() { return q; } }",
        "ReferenceError: Cannot access 'q' before initialization",
    );
    throws(
        "x = 1; const x = 2;",
        "ReferenceError: Cannot access 'x' before initialization",
    );
    throws(
        "const c = 1; c = 2;",
        "TypeError: Assignment to constant variable.",
    );
    throws(
        "function h() { const c = 1; c++; } h()",
        "TypeError: Assignment to constant variable.",
    );
    throws(
        "(function() { let a = a; })()",
        "ReferenceError: Cannot access 'a' before initialization",
    );
    throws("undeclared", "ReferenceError: undeclared is not defined");
    prints(
        "function f() { var v = 1; { let v = 2; print(v); } print(v); } f()",
        "2\n1\n",
    );
    prints(
        "var a = 1; function f() { print(a); var a = 2; print(a); } f(); print(a)",
        "undefined\n2\n1\n",
    );
    prints("function f(a) { var a; print(a); } f(5)", "5\n");
    prints(
        "function f(a) { function a() {} print(typeof a); } f(5)",
        "function\n",
    );
    prints(
        "f(); function f() { print(1) } function f() { print(2) }",
        "2\n",
    );
    prints("print(typeof arguments)", "undefined\n");
}

/// §16.1.7 GlobalDeclarationInstantiation across scripts in one realm.
#[test]
fn global_declarations() {
    let (_b, mut e) = super::run::engine(super::run::Opts::default());
    let mut host = super::run::TestHost::default();
    let fuel = u64::MAX / 4;
    let mut go = |e: &mut crate::Engine, src: &str| {
        let o = e.run_script(&mut host, src.as_bytes(), fuel).unwrap();
        (o, super::run::display(e, e.result().unwrap()))
    };
    assert_eq!(
        go(
            &mut e,
            "var v = 1; let l = 2; const c = 3; function f() { return 4; }"
        )
        .0,
        Outcome::Normal
    );
    assert_eq!(go(&mut e, "v + l + c + f()").1, "10");
    assert_eq!(
        go(&mut e, "let v;").1,
        "SyntaxError: Identifier 'v' has already been declared"
    );
    assert_eq!(
        go(&mut e, "var l;").1,
        "SyntaxError: Identifier 'l' has already been declared"
    );
    assert_eq!(
        go(&mut e, "let undefined;").1,
        "SyntaxError: Identifier 'undefined' has already been declared"
    );
    assert_eq!(
        go(&mut e, "c = 5").1,
        "TypeError: Assignment to constant variable."
    );
    assert_eq!(go(&mut e, "l = 7; l").1, "7");
    assert_eq!(go(&mut e, "globalThis.v").1, "1");
    assert_eq!(go(&mut e, "globalThis.l").1, "undefined");
    assert_eq!(go(&mut e, "delete globalThis.v").1, "false");
    assert_eq!(go(&mut e, "w = 3; delete globalThis.w").1, "true");
    assert_eq!(go(&mut e, "typeof w").1, "undefined");
    assert_eq!(go(&mut e, "this === globalThis").1, "true");
    // B.3.2.2: a block function whose global `var` a lexical binding of
    // another script would clash with declares none and sets none.
    assert_eq!(go(&mut e, "{ function l() {} } typeof l").1, "number");
    assert_eq!(
        go(
            &mut e,
            "if (0) { function l() {} } else { function l() {} } typeof l"
        )
        .1,
        "number"
    );
    // The SyntaxError checks come before CanDeclareGlobalFunction's.
    assert_eq!(
        go(&mut e, "var l; function undefined() {}").1,
        "SyntaxError: Identifier 'l' has already been declared"
    );
    assert_eq!(go(&mut e, "{ function bf() { return 3 } } bf()").1, "3");
    // §16.1.7: every check before any binding is made.
    assert_eq!(
        go(&mut e, "function early() {} function undefined() {}").1,
        "TypeError: Cannot redefine property: undefined"
    );
    assert_eq!(go(&mut e, "typeof early").1, "undefined");
    // §16.1.7 step 3.a with §9.1.1.4.17 step 6: a `var` over a
    // configurable global property is still in [[VarNames]], so another
    // script's `let` of it is refused; a B.3.2.2 block function's too.
    go(
        &mut e,
        "globalThis.cv = 1; globalThis.ab = 1; globalThis.dv = 1",
    );
    assert_eq!(go(&mut e, "var cv; cv").1, "1");
    assert_eq!(
        go(&mut e, "let cv;").1,
        "SyntaxError: Identifier 'cv' has already been declared"
    );
    assert_eq!(go(&mut e, "{ function ab() {} } typeof ab").1, "function");
    assert_eq!(
        go(&mut e, "const ab = 2;").1,
        "SyntaxError: Identifier 'ab' has already been declared"
    );
    // §9.1.1.4.7: deleting the binding by name leaves [[VarNames]]; through
    // the object it does not.
    assert_eq!(go(&mut e, "delete cv").1, "true");
    assert_eq!(go(&mut e, "let cv = 'lex'; cv").1, "lex");
    assert_eq!(go(&mut e, "var dv; delete globalThis.dv").1, "true");
    assert_eq!(
        go(&mut e, "let dv;").1,
        "SyntaxError: Identifier 'dv' has already been declared"
    );
}

/// §10.2 closures over §9.1 environments: each call's bindings its own,
/// shared by the closures made in it, per iteration for `let` loops
/// (§14.7.4.4).
#[test]
fn closures() {
    prints(
        "function counter() { var n = 0; return function() { return ++n; }; }
         var a = counter(), b = counter();
         print(a(), a(), b(), a());",
        "1 2 1 3\n",
    );
    prints(
        "var fs = []; for (let i = 0; i < 3; i++) fs.push = 0, fs[i] = function() { return i; };
         print(fs[0](), fs[1](), fs[2]());",
        "0 1 2\n",
    );
    prints(
        "var fs = []; for (var i = 0; i < 3; i++) fs[i] = function() { return i; };
         print(fs[0](), fs[1](), fs[2]());",
        "3 3 3\n",
    );
    prints(
        "var fs = []; for (let i = 0; i < 3; i++) { fs[i] = () => i; i++; }
         print(fs[0](), fs[2]());",
        "1 3\n",
    );
    prints(
        "var fs = []; for (const k in {a: 1, b: 2}) fs[fs.length] = () => k;
         print(fs[0](), fs[1]());",
        "a b\n",
    );
    prints(
        "function outer() { let x = 1; function mid() { function inner() { return x++; } return inner; } return mid(); }
         var f = outer(); f(); print(f());",
        "2\n",
    );
    prints(
        "var f = function fact(n) { return n <= 1 ? 1 : n * fact(n - 1); }; print(f(10));",
        "3628800\n",
    );
    prints(
        "var f = function g() { g = 1; return typeof g; }; print(f());",
        "function\n",
    );
    throws(
        "(function g() { 'use strict'; g = 1; })()",
        "TypeError: Assignment to constant variable.",
    );
    prints(
        "function f() { return () => this.v; } var o = { v: 9, f: f }; print(o.f()());",
        "9\n",
    );
    prints(
        "function f() { return () => arguments[0]; } print(f(4, 5)());",
        "4\n",
    );
    prints(
        "function F() { this.n = new.target === F; } print(new F().n, (function() { return new.target; })());",
        "true undefined\n",
    );
    prints(
        "let x = 'outer'; { let x = 'inner'; var g = () => x; } print(g(), x);",
        "inner outer\n",
    );
    prints(
        "try { throw 1 } catch (e) { var h = () => e; } print(h());",
        "1\n",
    );
}

/// §14.15.3 try statements' completion records and §14 UpdateEmpty: the
/// script's completion value.
#[test]
fn completion_values() {
    value("1; if (true) {}", "undefined");
    value("1; {}", "1");
    value("1; var x = 2;", "1");
    value("1; while (false) {}", "undefined");
    value("2; do { 3; break; } while (true)", "3");
    value("1; do { break; } while (false)", "undefined");
    value("try { 1 } finally { 2 }", "1");
    value("try { 1; throw 0 } catch (e) { }", "undefined");
    value("try { 1; throw 0 } catch (e) { 2 }", "2");
    value("try { 1 } catch (e) { 2 }", "1");
    value("3; try { } finally { 4 }", "undefined");
    value("l: { 1; break l; }", "1");
    value("1; l: { break l; }", "1");
    value("do { try { 5 } finally { 6; break; } } while (false)", "6");
    value(
        "do { try { 5 } finally { break; } } while (false)",
        "undefined",
    );
    value("x: try { 7 } finally { break x; }", "undefined");
    value("1; switch (1) { case 1: }", "undefined");
    value(
        "switch (2) { case 1: 'a'; case 2: 'b'; case 3: 'c'; break; case 4: 'd' }",
        "c",
    );
    value("for (var i = 0; i < 3; i++) i * 10", "20");
    value(
        "var n = 0; while (n < 3) { n++; if (n == 2) continue; n }",
        "3",
    );
    value("1; for (var k in {a: 1}) {}", "undefined");
    value("'use strict'", "use strict");
}

/// §14.15 try/catch/finally: finally always runs, an abrupt finally
/// replaces the completion, return through finally.
#[test]
fn exceptions() {
    prints(
        "function f() { try { return 'try' } finally { print('finally') } } print(f())",
        "finally\ntry\n",
    );
    prints(
        "function f() { try { return 1 } finally { return 2 } } print(f())",
        "2\n",
    );
    prints(
        "function f() { try { throw 1 } finally { return 3 } } print(f())",
        "3\n",
    );
    prints(
        "function f() { for (;;) { try { break; } finally { print('a') } } return 'b' } print(f())",
        "a\nb\n",
    );
    prints(
        "function f() { outer: for (var i = 0; i < 2; i++) { for (;;) { try { continue outer; } finally { print(i) } } } }
         f()",
        "0\n1\n",
    );
    prints(
        "function f() { try { try { throw 'x' } finally { print('inner') } } catch (e) { print('caught ' + e) } } f()",
        "inner\ncaught x\n",
    );
    prints(
        "function f() { try { try { return 'r' } finally { print('1') } } finally { print('2') } } print(f())",
        "1\n2\nr\n",
    );
    prints(
        "try { null.x } catch (e) { print(e.message) }",
        "Cannot read properties of null (reading 'x')\n",
    );
    prints(
        "function thrower() { throw new Error2() } function Error2() { this.m = 'm' }
         try { thrower() } catch (e) { print(e.m) }",
        "m\n",
    );
    prints(
        "var log = ''; function f(n) { try { if (n) f(n - 1); else throw 'deep' } finally { log += n } }
         try { f(3) } catch (e) { print(e, log) }",
        "deep 0123\n",
    );
    prints(
        "try { throw 1 } catch { print('no binding') }",
        "no binding\n",
    );
    prints(
        "var e = 'outer'; try { throw 'inner' } catch (e) { print(e) } print(e)",
        "inner\nouter\n",
    );
    prints(
        "function f() { try { throw 1 } catch (e) { return e + 1 } finally { print('f') } } print(f())",
        "f\n2\n",
    );
    throws("throw 'plain'", "plain");
    throws("throw {name: 'N', message: 'M'}", "N: M");
    prints(
        "try { ({}).missing() } catch (e) { print(e.message) } print('after')",
        "undefined is not a function\nafter\n",
    );
}

/// §13.3 property access and §10.1 ordinary objects; §10.4.2 arrays.
#[test]
fn objects_and_arrays() {
    prints(
        "var o = {a: 1, 'b': 2, 3: 'c'}; print(o.a, o['b'], o[3], o['3'], o.z)",
        "1 2 c c undefined\n",
    );
    prints("var o = {}; o.x = 1; o['y'] = 2; print(o.x + o.y)", "3\n");
    prints(
        "var a = [1, 2, 3]; print(a.length, a[0], a[2], a[3])",
        "3 1 3 undefined\n",
    );
    prints(
        "var a = []; a[5] = 1; print(a.length, a[4], a)",
        "6 undefined ,,,,,1\n",
    );
    prints(
        "var a = [1,,3]; print(a.length, 1 in a, a)",
        "3 false 1,,3\n",
    );
    prints(
        "var a = [1, 2, 3]; a.length = 1; print(a, a.length, a[1])",
        "1 1 undefined\n",
    );
    prints(
        "var a = []; a[4294967294] = 'x'; print(a.length)",
        "4294967295\n",
    );
    prints(
        "var a = []; a[100000] = 1; print(a.length); a.length = 0; print(a[100000])",
        "100001\nundefined\n",
    );
    throws(
        "var a = []; a.length = -1",
        "RangeError: Invalid array length",
    );
    prints("var o = {get x() { return this.y * 2 }, set x(v) { this.y = v }, y: 1}; o.x = 5; print(o.x)", "10\n");
    prints(
        "var p = {v: 1}; var o = {__proto__: p}; print(o.v, 'v' in o)",
        "1 true\n",
    );
    prints(
        "var o = {a: 1}; print(delete o.a, o.a, 'a' in o, delete o.zz)",
        "true undefined false true\n",
    );
    prints(
        "var a = [1, 2]; print(delete a[0], a[0], a.length)",
        "true undefined 2\n",
    );
    prints("print('abc'.length, 'abc'[1], 'abc'[5])", "3 b undefined\n");
    prints(
        "var k = 'dyn'; var o = {[k + 1]: 'v'}; print(o.dyn1)",
        "v\n",
    );
    prints("var o = {f() { return this.n }, n: 4}; print(o.f())", "4\n");
    prints(
        "var o = {x: 1, y: 2, 1: 'a', 0: 'b'}; var s = ''; for (var k in o) s += k; print(s)",
        "01xy\n",
    );
    prints(
        "function P() {} P.prototype.inherited = 1; var o = new P(); o.own = 2; var s = []; for (var k in o) s[s.length] = k; print(s)",
        "own,inherited\n",
    );
    prints(
        "var o = {a: 1, b: 2}; for (var k in o) { delete o.b; print(k) }",
        "a\n",
    );
    // §14.7.5.9: a property deleted before it is processed is ignored,
    // though it uncovers a non-enumerable one; an enumerable one it
    // uncovers is still a property of that name to visit.
    prints(
        "var o = {a: 1, toString: 2}; for (var k in o) { delete o.toString; print(k) }",
        "a\n",
    );
    prints(
        "function P() {} P.prototype.b = 1; var o = new P(); o.a = 1; o.b = 2;
         for (var k in o) { delete o.b; print(k) }",
        "a\nb\n",
    );
    // An array's own `length`, not enumerable, shadows an inherited one.
    prints(
        "Object.prototype.length = 1; var s = ''; for (var k in [5, 6]) s += k + ','; delete Object.prototype.length; print(s)",
        "0,1,\n",
    );
    prints(
        "for (var k in null) print(k); for (var k in undefined) print(k); print('done')",
        "done\n",
    );
    prints("var s = ''; for (var k in 'ab') s += k; print(s)", "01\n");
    prints(
        "var o = {}; o.a ||= 1; o.a ||= 2; o.b ??= 3; o.a &&= 4; print(o.a, o.b)",
        "4 3\n",
    );
    prints("var o = {n: 1}; o.n += 2; o['n'] *= 3; print(o.n)", "9\n");
    prints("var o = {n: 1}; print(o.n++, o.n, ++o.n)", "1 2 3\n");
    prints(
        "var a = [10]; var i = 0; a[i++] += 5; print(a[0], i)",
        "15 1\n",
    );
    throws(
        "undefined.x",
        "TypeError: Cannot read properties of undefined (reading 'x')",
    );
    throws(
        "null[0] = 1",
        "TypeError: Cannot set properties of null (setting '0')",
    );
    throws(
        "'use strict'; 'abc'.x = 1",
        "TypeError: Cannot create property 'x' on abc",
    );
    prints("var s = 'abc'; s.x = 1; print(s.x)", "undefined\n");
    prints(
        "print({}, [1, [2, 3]], {toString() { return 'T' }})",
        "[object Object] 1,2,3 T\n",
    );
}

/// §13.3.9 optional chains.
#[test]
fn optional_chains() {
    each(&[
        ("null?.x", "undefined"),
        ("undefined?.x.y.z", "undefined"),
        ("({a: {b: 1}})?.a.b", "1"),
        ("({a: null}).a?.b", "undefined"),
        ("null?.[0]", "undefined"),
        ("[5]?.[0]", "5"),
        ("({f() { return 2 }}).f?.()", "2"),
        ("({}).f?.()", "undefined"),
        ("null?.f()", "undefined"),
        ("delete null?.x", "true"),
    ]);
}

/// Cases the review found: a `for`-`in` head's TDZ scope (§14.7.5.6) seen
/// by a closure made there; a string's own properties not deleted
/// (§10.4.3); ToObject's TypeError in `Object.prototype.valueOf`;
/// sequential blocks reusing their registers.
#[test]
fn review_cases() {
    prints(
        "var g; for (let k in (g = () => k, {a: 1})) print(k);
         try { g() } catch (e) { print(e.message) }",
        "a\nCannot access 'k' before initialization\n",
    );
    prints(
        "var fs = []; for (let k in {a: 1, b: 2}) { fs[fs.length] = () => k; } print(fs[0](), fs[1]())",
        "a b\n",
    );
    prints(
        "print(delete 'abc'[0], delete 'abc'.length, delete 'abc'[7], delete 'abc'.x)",
        "false false true true\n",
    );
    throws(
        "'use strict'; delete 'abc'[1]",
        "TypeError: Cannot delete property '1' of abc",
    );
    throws(
        "var v = ({}).valueOf; v()",
        "TypeError: Cannot convert undefined or null to object",
    );
    let blocks = "{ let a = 1; }\n".repeat(70_000);
    let r = run(&format!("{blocks} 'fits'"));
    assert_eq!(r.result, "fits");
}

/// §13.3.6 calls and `this` (§10.2.1.2 OrdinaryCallBindThis), §13.3.5
/// `new` (§10.2.2).
#[test]
fn calls_and_this() {
    prints(
        "var o = {m() { return this === o }}; print(o.m(), (o.m)(), (0, o.m)() === false)",
        "true true true\n",
    );
    prints(
        "function f() { return this } print(f() === globalThis)",
        "true\n",
    );
    prints(
        "function f() { 'use strict'; return this } print(f())",
        "undefined\n",
    );
    prints("function C(x) { this.x = x } var c = new C(3); print(c.x, c instanceof C, c.constructor === C)", "3 true true\n");
    prints("function C() {} function D() {} print(new D() instanceof C, ({}) instanceof C, [] instanceof D)", "false false false\n");
    prints("function C() { return {r: 1} } print(new C().r)", "1\n");
    prints(
        "function C() { return 1 } print(typeof new C())",
        "object\n",
    );
    prints(
        "function f(a, b) { return arguments.length + ':' + b } print(f(1), f(1, 2, 3))",
        "1:undefined 3:2\n",
    );
    prints(
        "function f(a) { arguments[0] = 9; return a } print(f(1))",
        "9\n",
    );
    prints(
        "print((function(a, b, c) {}).length, (function named() {}).name, (() => 1).name)",
        "3 named \n",
    );
    prints("var f = function() {}; let g = () => 0; var o = {m() {}, get p() {}}; print(f.name, g.name, o.m.name)", "f g m\n");
    // §13.15.2: only an IdentifierRef target names the function; a
    // parenthesized one (test262 fn-name-lhs-cover) leaves it unnamed.
    prints(
        "var a, b, c; a = function() {}; (b) = function() {}; (c) ||= () => 0; print(a.name, b.name === '', c.name === '')",
        "a true true\n",
    );
    prints(
        "function f() {} print(f.prototype.constructor === f, typeof f.prototype)",
        "true object\n",
    );
    throws("var x = 1; x()", "TypeError: 1 is not a function");
    throws(
        "new (() => 1)()",
        "TypeError: function is not a constructor",
    );
    throws(
        "({}) instanceof 1",
        "TypeError: Right-hand side of 'instanceof' is not callable",
    );
    throws(
        "'a' in 'abc'",
        "TypeError: Cannot use 'in' operator to search for 'a' in abc",
    );
    prints(
        "var o = {valueOf() { return 2 }}; print(o * 3, o + 1, `${o}`)",
        "6 3 [object Object]\n",
    );
    prints(
        "var o = {toString() { return 'S' }, valueOf() { return 1 }}; print(o + '', `${o}`)",
        "1 S\n",
    );
}

/// §14.7, §14.8, §14.9, §14.12, §14.13 control flow with labels.
#[test]
fn control_flow() {
    prints("for (var i = 0; i < 3; i++) print(i)", "0\n1\n2\n");
    prints("var i = 0; while (i < 3) print(i++)", "0\n1\n2\n");
    prints("var i = 5; do print(i); while (i < 3)", "5\n");
    prints(
        "outer: for (var i = 0; i < 3; i++) { for (var j = 0; j < 3; j++) { if (j == 1) continue outer; if (i == 2) break outer; print(i, j) } }",
        "0 0\n1 0\n",
    );
    prints("b: { print(1); break b; print(2) } print(3)", "1\n3\n");
    prints(
        "function f(x) { switch (x) { case 1: return 'one'; case 'a': return 'A'; default: return 'other'; case 2: return 'two' } }
         print(f(1), f('a'), f(2), f('1'), f(3))",
        "one A two other other\n",
    );
    prints(
        "switch (3) { default: print('d'); case 1: print('1'); break; case 2: print('2') }",
        "d\n1\n",
    );
    prints("switch (1) { case 1: let x = 'lex'; print(x) }", "lex\n");
    // §14.12.4: no case matched and no default leaves the case block's
    // scope as a break does, a captured binding in it or not.
    prints(
        "switch (0) { case 1: let x = 2; (() => x); } print('out')",
        "out\n",
    );
    prints(
        "function g(v) { switch (v) { case 1: let x = 'one'; return () => x; } return 'none'; }
         var f; for (var i = 0; i < 3; i++) { switch (i) { case 1: let y = i; f = () => y; } }
         print(g(0), g(1)(), f())",
        "none one 1\n",
    );
    prints(
        "var n = 0; for (;;) { if (++n > 4) break; if (n % 2) continue; print(n) }",
        "2\n4\n",
    );
    prints("print(1 ? 'y' : 'n', 0 ? 'y' : 'n')", "y n\n");
    prints("var x = (1, 2, 3); print(x)", "3\n");
    prints("print(void 0, typeof void 1)", "undefined undefined\n");
    prints(
        "var t = `a${1 + 1}b${'c'}`; print(t, `x`, `${[]}`)",
        "a2bc x \n",
    );
}

/// Annex B.3.2 block-level functions in sloppy code.
#[test]
fn annex_b_block_functions() {
    prints("{ function f() { return 1 } } print(f())", "1\n");
    prints(
        "print(typeof g); { function g() {} } print(typeof g)",
        "undefined\nfunction\n",
    );
    prints(
        "'use strict'; { function h() {} } print(typeof h)",
        "undefined\n",
    );
    prints(
        "function o() { { function i() { return 'i' } } return i() } print(o())",
        "i\n",
    );
    prints(
        "function o() { let i = 1; { function i() {} } return i } print(o())",
        "1\n",
    );
    // B.3.2.1 step 29.a.ii: a parameter's name is never hoisted onto
    // (test262 annexB/language/function-code/block-decl-func-skip-param).
    prints(
        "function p(x) { { function x() {} } return typeof x } print(p(0))",
        "number\n",
    );
}

/// Strict code's PutValue (§6.2.5.6) and the global object's fixed
/// properties (§19.1).
#[test]
fn strict_assignments() {
    throws(
        "'use strict'; nope = 1",
        "ReferenceError: nope is not defined",
    );
    prints(
        "undefined = 1; NaN = 2; print(undefined, NaN)",
        "undefined NaN\n",
    );
    throws(
        "'use strict'; undefined = 1",
        "TypeError: Cannot assign to read only property 'undefined' of object",
    );
    throws(
        "'use strict'; var o = {get x() { return 1 }}; o.x = 2",
        "TypeError: Cannot assign to read only property 'x' of object",
    );
    prints("var o = {get x() { return 1 }}; o.x = 2; print(o.x)", "1\n");
    throws(
        "'use strict'; delete globalThis.NaN",
        "TypeError: Cannot delete property 'NaN' of object",
    );
    prints("print(delete globalThis.NaN, typeof NaN)", "false number\n");
    throws("BigInt; 1n", "SyntaxError: BigInt is not supported yet");
    prints("print(/re/.test('here'))", "true\n");
    throws("if (false) /(/", "SyntaxError: invalid regular expression");
}

/// §14.7.5.6 and §14.7.5.9: `for`-`in` over a primitive enumerates its
/// wrapper, so a key deleted from the prototype before it is reached is
/// skipped, as for an object; a string's own indices stay.
#[test]
fn for_in_over_primitives_skips_deleted_keys() {
    prints(
        "Object.prototype.a = 1; Object.prototype.b = 2; var s = '';
         for (var k in 5) { s += k; delete Object.prototype.b } print(s)",
        "a\n",
    );
    prints(
        "Object.prototype.z = 1; var s = '';
         for (var k in 'ab') { s += k; delete Object.prototype.z } print(s)",
        "01\n",
    );
}

/// §13.15.2 with GetValue (§6.2.5.5): a compound assignment, a logical
/// one or an update of `base[key]` takes ToObject of a nullish base, and
/// throws, before ToPropertyKey of the key, as a plain read and a plain
/// assignment do; on an object the key is converted once.
#[test]
fn nullish_base_throws_before_the_key_converts() {
    let key = "{toString: function () { log += 'key'; return 'k' }}";
    for (base, op) in [
        ("null", "[K] += 1"),
        ("undefined", "[K]++"),
        ("null", "[K] ??= 1"),
        ("undefined", "[K] &&= 1"),
        ("null", "[K]"),
        ("null", "[K] = 1"),
    ] {
        let src = format!(
            "var log = ''; try {{ {base}{} }} catch (e) {{ print(e.name === 'TypeError', log) }}",
            op.replace('K', key)
        );
        prints(&src, "true \n");
    }
    prints(
        &format!("var log = ''; var o = {{k: 1}}; o[{key}] += 1; o[{key}]++; print(o.k, log)"),
        "3 keykey\n",
    );
}

/// §16.1.7: a script's functions become the global object's properties
/// in the order of each name's last declaration, then its `var`s in
/// declaration order; CanDeclareGlobalFunction is asked of the last
/// declared function first.
#[test]
fn global_declarations_in_order() {
    prints(
        "function b() {} var y; function a() {} var x; function b() {}
         var s = ''; for (var k in this) if (k.length == 1) s += k; print(s)",
        "abyxsk\n",
    );
    throws(
        "function NaN() {} function undefined() {}",
        "TypeError: Cannot redefine property: undefined",
    );
}
