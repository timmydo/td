//! The built-in library's tests (td-js/DESIGN.md, "Built-ins"), each case
//! citing the section it holds: a script, and what it prints. Every case
//! also runs collecting at every safepoint with the heap verified, and
//! in slices of a few fuel, to the same output.

use super::run::{engine, run, run_opts, Opts, TestHost};
use crate::Outcome;

const STRESS: Opts = Opts {
    stress: true,
    verify: true,
    fuel: u64::MAX / 4,
    budget: 256 << 20,
};

#[track_caller]
fn cases(list: &[(&str, &str)]) {
    for &(src, want) in list {
        let r = run(src);
        assert_eq!(
            (r.out.as_str(), r.outcome),
            (want, Outcome::Normal),
            "{src}\nresult: {}",
            r.result
        );
        let s = run_opts(src, STRESS);
        assert_eq!(s.out, r.out, "stressed: {src}");
    }
}

#[track_caller]
fn throws(list: &[(&str, &str)]) {
    for &(src, want) in list {
        let r = run(src);
        assert_eq!(
            (r.result.as_str(), r.outcome),
            (want, Outcome::Threw),
            "{src}\nout: {}",
            r.out
        );
        let s = run_opts(src, STRESS);
        assert_eq!(
            (s.result, s.outcome),
            (r.result, r.outcome),
            "stressed: {src}"
        );
    }
}

/// §20.1.1, §20.1.2: the constructor and its statics.
#[test]
fn object_constructor_and_statics() {
    cases(&[
        ("print(typeof Object(), Object(null) instanceof Object, typeof Object(1), Object('s') instanceof String)", "object true object true\n"),
        ("var o = {}; print(Object(o) === o, new Object(o) === o)", "true true\n"),
        ("print(Object.keys({b: 1, a: 2, 2: 3, 1: 4}), Object.values({x: 1, y: 'z'}))", "1,2,b,a 1,z\n"),
        ("print(JSON_like(Object.entries({a: 1, b: [2]}))); function JSON_like(e) { return e.length + ':' + e[0][0] + e[0][1] + e[1][0] + e[1][1]; }", "2:a1b2\n"),
        ("print(Object.keys('ab'), Object.getOwnPropertyNames('ab'))", "0,1 0,1,length\n"),
        ("var t = Object.assign({a: 1}, null, {b: 2}, 'xy', undefined); print(t.a, t.b, t[0], t[1])", "1 2 x y\n"),
        ("var log = ''; var src = {get a() { log += 'a'; return 1 }, get b() { log += 'b'; return 2 }}; Object.assign({}, src); print(log)", "ab\n"),
        ("var p = {x: 1}; var o = Object.create(p, {y: {value: 2, enumerable: true}}); print(o.x, o.y, Object.getPrototypeOf(o) === p, Object.keys(o))", "1 2 true y\n"),
        ("var o = Object.create(null); print(Object.getPrototypeOf(o), typeof o.toString)", "null undefined\n"),
        ("print(Object.getPrototypeOf(1) === Number.prototype || Object.getPrototypeOf(1) === Object.getPrototypeOf(new Object(1)))", "true\n"),
        ("print(Object.is(NaN, NaN), Object.is(0, -0), Object.is('a', 'a'), Object.is({}, {}))", "true false true false\n"),
        ("print(Object.hasOwn({a: 1}, 'a'), Object.hasOwn({a: 1}, 'b'), Object.hasOwn([1], 0))", "true false true\n"),
        ("var o = {a: 1}; var s = Symbol('k'); o[s] = 2; print(Object.getOwnPropertySymbols(o).length, Object.getOwnPropertySymbols(o)[0] === s, Object.keys(o))", "1 true a\n"),
        ("var a = Object.setPrototypeOf({}, null); print(Object.getPrototypeOf(a)); print(Object.setPrototypeOf(1, null))", "null\n1\n"),
    ]);
    throws(&[
        (
            "Object.create(1)",
            "TypeError: Object prototype may only be an Object or null: 1",
        ),
        (
            "Object.defineProperty(1, 'a', {})",
            "TypeError: Object.defineProperty called on non-object",
        ),
        (
            "Object.keys(null)",
            "TypeError: Cannot convert undefined or null to object",
        ),
        (
            "var a = {}; var b = Object.create(a); Object.setPrototypeOf(a, b)",
            "TypeError: Cannot set the prototype of this object",
        ),
        (
            "Object.setPrototypeOf(Object.prototype, Object.create(null))",
            "TypeError: Cannot set the prototype of this object",
        ),
        (
            "Object.setPrototypeOf(Object.preventExtensions({}), {})",
            "TypeError: Cannot set the prototype of this object",
        ),
    ]);
}

/// §10.1.6.3 ValidateAndApplyPropertyDescriptor, §6.2.6 descriptors.
#[test]
fn property_descriptors_and_attributes() {
    cases(&[
        ("var o = {}; Object.defineProperty(o, 'x', {value: 1}); var d = Object.getOwnPropertyDescriptor(o, 'x'); print(d.value, d.writable, d.enumerable, d.configurable, Object.keys(d))", "1 false false false value,writable,enumerable,configurable\n"),
        ("var o = {}; Object.defineProperty(o, 'x', {value: 1}); o.x = 2; print(o.x, delete o.x, o.x)", "1 false 1\n"),
        ("'use strict'; var o = Object.defineProperty({}, 'x', {value: 1}); try { o.x = 2 } catch (e) { print(e.name) }", "TypeError\n"),
        ("var o = {}; Object.defineProperty(o, 'g', {get: function () { return 7 }, configurable: true}); var d = Object.getOwnPropertyDescriptor(o, 'g'); print(o.g, typeof d.get, d.set, d.enumerable, d.configurable, Object.keys(d))", "7 function undefined false true get,set,enumerable,configurable\n"),
        ("var o = {}; Object.defineProperty(o, 'v', {value: 1, writable: true, configurable: true}); Object.defineProperty(o, 'v', {get() { return 2 }}); print(o.v, Object.getOwnPropertyDescriptor(o, 'v').configurable)", "2 true\n"),
        ("var o = Object.defineProperty({}, 'k', {value: NaN}); Object.defineProperty(o, 'k', {value: NaN}); print('same NaN redefines')", "same NaN redefines\n"),
        ("var o = Object.defineProperties({}, {a: {value: 1, enumerable: true}, b: {value: 2}}); print(Object.keys(o), o.b)", "a 2\n"),
        ("var d = Object.getOwnPropertyDescriptors({a: 1, get b() { return 2 }}); print(d.a.value, typeof d.b.get)", "1 function\n"),
        ("print(Object.getOwnPropertyDescriptor({}, 'nope'))", "undefined\n"),
        ("var a = [1, 2, 3]; Object.defineProperty(a, 1, {value: 9, writable: false}); a[1] = 5; print(a, a.length, Object.getOwnPropertyDescriptor(a, 1).writable)", "1,9,3 3 false\n"),
        ("var a = [1, 2, 3]; Object.defineProperty(a, 'length', {value: 1}); print(a, a.length)", "1 1\n"),
        ("var a = [1, 2]; Object.defineProperty(a, 'length', {writable: false}); a[5] = 1; a.length = 0; print(a.length, a[5])", "2 undefined\n"),
        ("var a = []; Object.defineProperty(a, 5, {get() { return 'g' }, configurable: true}); print(a.length, a[5])", "6 g\n"),
        ("var s = new String('ab'); var d = Object.getOwnPropertyDescriptor(s, 0); print(d.value, d.writable, d.enumerable, d.configurable, s.length)", "a false true false 2\n"),
        ("var o = {}; o.__defineGetter__('x', function () { return 3 }); print(o.x, typeof o.__lookupGetter__('x'), o.__lookupSetter__('x'))", "3 function undefined\n"),
    ]);
    throws(&[
        ("var o = Object.defineProperty({}, 'x', {value: 1}); Object.defineProperty(o, 'x', {value: 2})", "TypeError: Cannot redefine property: x"),
        ("Object.defineProperty({}, 'x', {get: 1})", "TypeError: Getter or setter must be a function: 1"),
        ("Object.defineProperty({}, 'x', {get() {}, value: 1})", "TypeError: Invalid property descriptor. Cannot both specify accessors and a value or writable attribute"),
        ("Object.defineProperty({}, 'x', 1)", "TypeError: Property description must be an object: 1"),
        ("var a = [1]; Object.defineProperty(a, 'length', {value: -1})", "RangeError: Invalid array length"),
    ]);
}

/// §7.3.15 SetIntegrityLevel, §7.3.16 TestIntegrityLevel, §10.1.4.
#[test]
fn frozen_sealed_and_non_extensible() {
    cases(&[
        ("var o = Object.freeze({a: 1, b: {c: 2}}); o.a = 9; o.z = 1; delete o.a; o.b.c = 3; print(o.a, o.z, o.b.c, Object.isFrozen(o), Object.isSealed(o), Object.isExtensible(o))", "1 undefined 3 true true false\n"),
        ("var o = Object.seal({a: 1}); o.a = 2; o.b = 3; delete o.a; print(o.a, o.b, Object.isSealed(o), Object.isFrozen(o))", "2 undefined true false\n"),
        ("var o = Object.preventExtensions({a: 1}); o.b = 1; print(o.b, Object.isExtensible(o), Object.isSealed(o)); delete o.a; print(Object.isSealed(o), Object.isFrozen(o))", "undefined false false\ntrue true\n"),
        ("var a = Object.freeze([1, 2, 3]); a[0] = 9; a[3] = 4; a.length = 0; print(a, a.length, Object.isFrozen(a))", "1,2,3 3 true\n"),
        ("'use strict'; var a = Object.freeze([1]); try { a[0] = 2 } catch (e) { print(e.name) } try { a.length = 0 } catch (e) { print(e.name) }", "TypeError\nTypeError\n"),
        ("'use strict'; var o = Object.preventExtensions({}); try { o.x = 1 } catch (e) { print(e.name) }", "TypeError\n"),
        ("print(Object.freeze(1), Object.isFrozen(1), Object.isSealed('s'), Object.isExtensible(1))", "1 true true false\n"),
        ("print(Object.isFrozen(Object.preventExtensions({})))", "true\n"),
        ("var a = Object.seal([1, 2]); a.length = 0; print(a.length, a[1])", "2 2\n"),
    ]);
}

/// §20.1.3: `Object.prototype` and Annex B's `__proto__` (§B.2.2.1).
#[test]
fn object_prototype() {
    cases(&[
        ("print({}.toString(), [].toString(), Object.prototype.toString.call([]), Object.prototype.toString.call(null), Object.prototype.toString.call(undefined))", "[object Object]  [object Array] [object Null] [object Undefined]\n"),
        ("var t = Object.prototype.toString; print(t.call(1), t.call('s'), t.call(true), t.call(function () {}), t.call(new Error('x')), t.call(Symbol()))", "[object Number] [object String] [object Boolean] [object Function] [object Error] [object Symbol]\n"),
        ("print((function () { return Object.prototype.toString.call(arguments) })())", "[object Arguments]\n"),
        ("var o = {}; o[Symbol.toStringTag] = 'Tag'; print(String(o), Object.prototype.toString.call(o))", "[object Tag] [object Tag]\n"),
        ("var o = {a: 1}; print(o.hasOwnProperty('a'), o.hasOwnProperty('toString'), 'x'.hasOwnProperty('length'), [1].hasOwnProperty(0))", "true false true true\n"),
        ("var p = {}; var o = Object.create(p); print(p.isPrototypeOf(o), o.isPrototypeOf(p), Object.prototype.isPrototypeOf(o), p.isPrototypeOf(1))", "true false true false\n"),
        ("var o = Object.defineProperty({a: 1}, 'b', {value: 2}); print(o.propertyIsEnumerable('a'), o.propertyIsEnumerable('b'), [1].propertyIsEnumerable('length'))", "true false false\n"),
        ("var o = {toString() { return 'ts' }}; print(o.toLocaleString(), (1).valueOf(), typeof Object.prototype.valueOf.call(1))", "ts 1 object\n"),
        ("var p = {q: 1}; var o = {}; o.__proto__ = p; print(o.q, o.__proto__ === p, ({__proto__: null}).__proto__)", "1 true undefined\n"),
        ("var o = {}; o.__proto__ = 5; print(Object.getPrototypeOf(o) === Object.prototype)", "true\n"),
    ]);
    throws(&[
        (
            "Object.prototype.hasOwnProperty.call(null, 'a')",
            "TypeError: Cannot convert undefined or null to object",
        ),
        (
            "var a = {}; var b = Object.create(a); a.__proto__ = b",
            "TypeError: Cannot set the prototype of this object",
        ),
    ]);
}

/// §20.2.3: `call`, `apply`, `bind` (§10.4.1), `toString`, and
/// `name`/`length` on every function, built-ins included (§10.3.4).
#[test]
fn function_prototype() {
    cases(&[
        ("function f(a, b) { return this.v + a + b } print(f.call({v: 1}, 2, 3), f.apply({v: 'x'}, ['y', 'z']), f.apply({v: 0}), f.call({v: 4}, 1))", "6 xyz NaN NaN\n"),
        ("function f() { return arguments.length } print(f.apply(null, {length: 3}), f.apply(null, null), f.apply(null, [1, , 3]))", "3 0 3\n"),
        ("function f() { 'use strict'; return this } print(f.call(5), f.call(undefined), typeof (function () { return this }).call(5))", "5 undefined object\n"),
        ("var g = function (a, b, c) { return this.k + a + b + c }.bind({k: 'k'}, 'a'); print(g('b', 'c'), g.length, g.name)", "kabc 2 bound \n"),
        ("function named(a, b) {} var b = named.bind(null, 1, 2, 3); print(b.name, b.length, named.bind().length)", "bound named 0 2\n"),
        ("function P(x) { this.x = x } var B = P.bind(null, 7); var o = new B(); print(o.x, o instanceof P, o instanceof B)", "7 true true\n"),
        ("var b = Math_max.bind(null, 1); function Math_max(a, b) { return a > b ? a : b } var bb = b.bind(null, 5); print(bb(), bb.name)", "5 bound bound Math_max\n"),
        ("print(Object.prototype.hasOwnProperty.name, Object.prototype.hasOwnProperty.length, Object.defineProperty.length, Function.prototype.name === '', Function.prototype.length)", "hasOwnProperty 1 3 true 0\n"),
        ("var d = Object.getOwnPropertyDescriptor(Object.keys, 'name'); print(d.value, d.writable, d.enumerable, d.configurable)", "keys false false true\n"),
        ("print(Object.keys.toString(), (function nm() {}).toString())", "function keys() { [native code] } function nm() {}\n"),
        ("print(Object.getOwnPropertyDescriptor(Object.prototype, '__proto__').get.name, Object.getOwnPropertyDescriptor(Symbol.prototype, 'description').get.name)", "get __proto__ get description\n"),
        ("function f(n) { return n ? f.call(null, n - 1) + 1 : 0 } print(f(500))", "500\n"),
        ("function f(n) { return n ? f.apply(null, [n - 1]) + 1 : 0 } print(f(500))", "500\n"),
        ("var c = Function.prototype.call; print(c.call(function (a) { return a + this }, 1, 2))", "3\n"),
        ("print(typeof Function.prototype, Function.prototype(), Function.prototype instanceof Object)", "function undefined true\n"),
    ]);
    throws(&[
        ("Function.prototype.bind.call(1)", "TypeError: Bind must be called on a function"),
        ("Function.prototype.toString.call({})", "TypeError: Function.prototype.toString requires that 'this' be a Function"),
        ("(function () {}).apply(null, 1)", "TypeError: CreateListFromArrayLike called on non-object"),
        ("Function.prototype.call.call(1)", "TypeError: 1 is not a function"),
        ("new Object.keys()", "TypeError: function is not a constructor"),
        ("new (function () {}.call)()", "TypeError: function is not a constructor"),
        ("var a = [Function.prototype.apply]; a[1] = a; Function.prototype.apply.apply(Function.prototype.apply, a)", "RangeError: too much recursion"),
    ]);
}

/// §20.5: Error and the NativeErrors, `message`, `cause`, `toString`.
#[test]
fn errors() {
    cases(&[
        ("var e = new Error('m'); print(e.message, e.name, e instanceof Error, String(e), Object.keys(e).length)", "m Error true Error: m 0\n"),
        ("var e = TypeError('t'); print(e instanceof TypeError, e instanceof Error, e.name, e.constructor === TypeError)", "true true TypeError true\n"),
        ("var e = new RangeError(); print(e.hasOwnProperty('message'), e.message === '', String(e))", "false true RangeError\n"),
        ("var e = new Error('x', {cause: 0}); print(e.cause, e.hasOwnProperty('cause'), new Error('x', {}).hasOwnProperty('cause'))", "0 true false\n"),
        ("print(Object.getPrototypeOf(SyntaxError) === Error, Object.getPrototypeOf(URIError.prototype) === Error.prototype, EvalError.name, URIError.length)", "true true EvalError 1\n"),
        ("try { null.x } catch (e) { print(e instanceof TypeError, Object.prototype.toString.call(e)) }", "true [object Error]\n"),
        ("var o = {name: 'N', message: 'M'}; print(Error.prototype.toString.call(o)); o.name = ''; print(Error.prototype.toString.call(o))", "N: M\nM\n"),
        ("function E() {} E.prototype = Object.create(Error.prototype); print(new E() instanceof Error, String(new E()), String(new TypeError()))", "true Error TypeError\n"),
    ]);
}

/// §20.3, §20.4: Boolean and Symbol, boxing (§7.1.18) and sloppy `this`
/// (§10.2.1.2).
#[test]
fn booleans_symbols_and_wrappers() {
    cases(&[
        ("print(Boolean(''), Boolean('0'), Boolean(0), Boolean({}), typeof new Boolean(false), !!new Boolean(false))", "false true false true object true\n"),
        ("print(true.toString(), new Boolean(true).valueOf(), Boolean.prototype.valueOf())", "true true false\n"),
        ("var s = Symbol('d'); print(typeof s, s.toString(), s.description, Symbol().description, Symbol().toString())", "symbol Symbol(d) d undefined Symbol()\n"),
        ("print(Symbol.for('k') === Symbol.for('k'), Symbol.keyFor(Symbol.for('k')), Symbol.keyFor(Symbol('k')), Symbol.for('k').description)", "true k undefined k\n"),
        ("print(typeof Symbol.iterator, Symbol.iterator.toString(), Symbol.hasInstance.description)", "symbol Symbol(Symbol.iterator) Symbol.hasInstance\n"),
        ("var o = Object(Symbol('w')); print(typeof o, o.description, o.valueOf() === o.valueOf(), Object.prototype.toString.call(o))", "object w true [object Symbol]\n"),
        ("Boolean.prototype.me = function () { return typeof this }; String.prototype.me2 = function () { 'use strict'; return typeof this }; print(true.me(), 'x'.me2())", "object string\n"),
        ("Object.defineProperty(String.prototype, 'twice', {get() { return this + this }, configurable: true}); print('ab'.twice)", "abab\n"),
        ("'use strict'; Object.defineProperty(Number.prototype, 'w', {set(v) { print('set', typeof this, v) }, configurable: true}); (5).w = 1", "set number 1\n"),
        ("var n = 0; for (var k in new String('abc')) n++; print(n, 'abc'.length, new String('abc').length)", "3 3 3\n"),
    ]);
    throws(&[
        ("new Symbol()", "TypeError: Symbol is not a constructor"),
        (
            "Symbol() + ''",
            "TypeError: Cannot convert a Symbol value to a string",
        ),
        ("Symbol.keyFor('x')", "TypeError: x is not a symbol"),
        (
            "Boolean.prototype.toString.call(1)",
            "TypeError: Boolean.prototype method called on an incompatible receiver",
        ),
        (
            "'use strict'; 'abc'[0] = 'x'",
            "TypeError: Cannot create property '0' on abc",
        ),
    ]);
}

/// §7.1.1 ToPrimitive's `@@toPrimitive`, §13.10.2's `@@hasInstance`.
#[test]
fn well_known_symbols_are_honoured() {
    cases(&[
        ("var o = {[Symbol.toPrimitive](h) { return h }}; print(o + '', `${o}`, +{[Symbol.toPrimitive]() { return 4 }}, o == 'default')", "default string 4 true\n"),
        ("var o = {[Symbol.toPrimitive]: undefined, valueOf() { return 2 }}; print(o * 3)", "6\n"),
        ("var Even = {[Symbol.hasInstance](n) { return n % 2 === 0 }}; print(2 instanceof Even, 3 instanceof Even)", "true false\n"),
        ("print(Function.prototype[Symbol.hasInstance].call(Object, {}), Object[Symbol.hasInstance]([]))", "true true\n"),
        ("var s = Object(Symbol('p')); print(typeof s[Symbol.toPrimitive]('number'))", "symbol\n"),
    ]);
    throws(&[
        (
            "var o = {[Symbol.toPrimitive]() { return {} }}; o + 1",
            "TypeError: Cannot convert object to primitive value",
        ),
        (
            "var o = {[Symbol.toPrimitive]: 1}; o + 1",
            "TypeError: 1 is not a function",
        ),
        (
            "1 instanceof {}",
            "TypeError: Right-hand side of 'instanceof' is not callable",
        ),
    ]);
}

/// §10.4.4: an arguments object's class and `callee`.
#[test]
fn arguments_callee() {
    cases(&[
        ("function f() { return arguments.callee === f } print(f())", "true\n"),
        ("function f() { 'use strict'; try { return arguments.callee } catch (e) { return e.name } } print(f())", "TypeError\n"),
        ("function f() { return Object.keys(arguments) } print(f(1, 2))", "0,1\n"),
    ]);
}

/// Seeded programs that lean on the built-ins: the same output whole,
/// collecting at every safepoint with verification, and in slices.
#[test]
fn builtin_heavy_programs_self_differential() {
    let programs = [
        "var o = {}; for (var i = 0; i < 200; i++) Object.defineProperty(o, 'k' + i, {value: i, enumerable: i % 2 == 0, configurable: true}); print(Object.keys(o).length, Object.getOwnPropertyNames(o).length); Object.freeze(o); print(Object.isFrozen(o))",
        "var f = function (a, b) { return a + b + this.c }; var s = 0; for (var i = 0; i < 100; i++) { s += f.call({c: i}, 1, 2) + f.apply({c: 1}, [i, i]) + f.bind({c: 2}, i)(3) } print(s)",
        "var es = []; for (var i = 0; i < 50; i++) { try { if (i % 3) throw new TypeError('t' + i); throw new RangeError('r' + i, {cause: i}) } catch (e) { es[es.length] = String(e) + (e.cause === undefined ? '' : e.cause) } } print(es.length, es[0], es[1], es[49])",
        "var s = Symbol.for('a'); var o = {[s]: 1, [Symbol('b')]: 2}; var n = 0; for (var i = 0; i < 100; i++) n += Object.getOwnPropertySymbols(o).length + (Symbol.for('a') === s); print(n)",
        "var a = []; for (var i = 0; i < 300; i++) a[i] = Object.assign({}, {i: i}, {s: 'x' + i}); var t = 0; for (var i = 0; i < 300; i++) t += a[i].i; print(t, Object.entries(a[299]))",
        "var w = []; for (var i = 0; i < 100; i++) w[i] = new String('s' + i).length + new Boolean(i % 2).valueOf() + Object(i).valueOf(); print(w[99], Object.prototype.toString.call(Object(1)))",
    ];
    for src in programs {
        let whole = run(src);
        assert_eq!(whole.outcome, Outcome::Normal, "{src}: {}", whole.result);
        let stressed = run_opts(src, STRESS);
        assert_eq!(
            (stressed.out.as_str(), stressed.outcome),
            (whole.out.as_str(), whole.outcome),
            "{src}"
        );
        let (_b, mut e) = engine(Opts::default());
        let mut host = TestHost::default();
        let mut outcome = e.run_script(&mut host, src.as_bytes(), 23).unwrap();
        let mut slices = 0;
        while outcome == Outcome::Suspended {
            slices += 1;
            assert!(slices < 10_000_000, "never ends");
            outcome = e.resume(&mut host, 23).unwrap();
        }
        assert_eq!(
            (host.out.as_str(), outcome),
            (whole.out.as_str(), whole.outcome),
            "sliced: {src}"
        );
        assert!(slices > 10, "{src}: {slices}");
    }
}

/// "Bounded work": a built-in visiting elements charges fuel and reads
/// the deadline inside its loop, so a long one is seen there.
#[test]
fn builtins_charge_their_work() {
    let (_b, mut e) = engine(Opts::default());
    let mut host = TestHost {
        deadline: Some(1_000),
        ..TestHost::default()
    };
    let src =
        "var o = {}; for (var i = 0; i < 20000; i++) o['k' + i] = i; while (true) Object.keys(o);";
    let r = e.run_script(&mut host, src.as_bytes(), u64::MAX / 4);
    assert_eq!(r, Err(crate::Termination::Deadline));
}

/// §21.1.1, §22.1.1 and Number::toString in a radix (§6.1.6.1.20), with
/// outputs the major engines give.
#[test]
fn number_and_string_wrappers() {
    cases(&[
        ("print(Number(), Number('0x10'), Number(' 12 '), Number(null), Number(undefined), typeof new Number(1))", "0 16 12 0 NaN object\n"),
        ("print(String(), String(1.5), String(null), String(Symbol('s')), typeof new String('x'), new String('x').valueOf())", " 1.5 null Symbol(s) object x\n"),
        ("print((255).toString(16), (255).toString(2), (-255).toString(36), (0).toString(7))", "ff 11111111 -73 0\n"),
        ("print((0.5).toString(2), (0.1).toString(2), (3.75).toString(16), (-0.25).toString(4))", "0.1 0.0001100110011001100110011001100110011001100110011001101 3.c -0.1\n"),
        ("print((2 ** 60).toString(2).length, (1.7976931348623157e308).toString(16).length, (NaN).toString(2), (-Infinity).toString(16))", "61 256 NaN -Infinity\n"),
        ("print((1.5).toString(), (1.5).toString(10), Number.prototype.toString.call(new Number(4), 4))", "1.5 1.5 10\n"),
    ]);
    throws(&[
        (
            "(1).toString(1)",
            "RangeError: toString() radix must be between 2 and 36",
        ),
        (
            "(1).toString(37)",
            "RangeError: toString() radix must be between 2 and 36",
        ),
        (
            "Number.prototype.valueOf.call('1')",
            "TypeError: Number.prototype method called on an incompatible receiver",
        ),
        (
            "String.prototype.toString.call(1)",
            "TypeError: String.prototype method called on an incompatible receiver",
        ),
    ]);
}

/// td-alloc/DESIGN.md, "Reservation admission and failure tests": every
/// refusal from the first attempt on, through the realm's making and the
/// built-ins' own allocations, ends in out of memory, never a panic or a
/// fault, until enough is admitted.
#[test]
fn budget_stepping_through_builtins() {
    let src = "var o = Object.defineProperties({}, {a: {value: 1, enumerable: true}, b: {get() { return 2 }, enumerable: true}}); var e = Object.entries(Object.freeze(o)); var b = function (x, y) { return x + y }.bind(null, 'p'); print(e, b.call(null, 'q'), String(new TypeError('t', {cause: 1})), Symbol.for('s').description, Object.getOwnPropertyNames('ab'))";
    let src = format!("{src};try{{Iterator.zip([[],[1]],{{mode:'strict'}}).next()}}catch(e){{if(!(e instanceof TypeError))throw e}}");
    let expected = run(&src).out;
    assert_eq!(expected, "a,1,b,2 pq TypeError: t s 0,1,length\n");
    let mut refusals = 0;
    for attempts in 0.. {
        let budget = td_alloc::Budget::with_reservation_limit(64 << 20, attempts).unwrap();
        let mut e = match crate::Engine::new(&budget, super::run::options(Opts::default())) {
            Ok(e) => e,
            Err(t) => {
                assert_eq!(t, crate::Termination::OutOfMemory, "attempts {attempts}");
                refusals += 1;
                continue;
            }
        };
        let mut host = TestHost::default();
        match e.run_script(&mut host, src.as_bytes(), u64::MAX / 4) {
            Err(t) => {
                assert_eq!(t, crate::Termination::OutOfMemory, "attempts {attempts}");
                refusals += 1;
            }
            Ok(o) => {
                assert_eq!((o, host.out.as_str()), (Outcome::Normal, expected.as_str()));
                break;
            }
        }
    }
    assert!(refusals > 100, "{refusals}");
}

/// What review found: holes of a non-extensible array (§10.4.2.1), a
/// non-extensible global's declarations (§9.1.1.4.15, §9.1.1.4.16), a
/// string wrapper's fixed properties under `delete` (§10.4.3), the
/// order of ArraySetLength's conversion (§10.4.2.4) and of
/// ToPropertyDescriptor's checks (§6.2.6.5), and `Array.prototype.
/// toString`'s `join` (§23.1.3.36).
#[test]
fn review_cases() {
    cases(&[
        ("var a = [1, , 3]; Object.preventExtensions(a); a[1] = 2; print(a[1], 1 in a)", "undefined false\n"),
        ("var a = [, ]; Object.freeze(a); a[0] = 1; print(a[0], Object.isFrozen(a), a.length)", "undefined true 1\n"),
        ("Object.preventExtensions(globalThis); var known = 1; print(typeof undefined)", "undefined\n"),
        ("var s = new String('ab'); print(delete s[0], delete s.length, delete s[5], s[0], s.length)", "false false true a 2\n"),
        ("var n = 0; try { Object.defineProperty([], 'length', {value: {valueOf() { n++; return -1 }}, configurable: true}) } catch (e) { print(e.name, n) }", "RangeError 2\n"),
        ("var log = ''; try { Object.defineProperty({}, 'x', {get: 1, get set() { log += 'set'; return undefined }}) } catch (e) { print(e.name, log === '') }", "TypeError true\n"),
        ("print([].toString.call({join() { return 'joined' }}), [].toString.call({}), String([1, [2, 3]]))", "joined [object Object] 1,2,3\n"),
        ("var f = function (a, b, c) { return '' + this + a + b + c }; var g = f.bind(1, 2).bind(3, 4); print(g(5), g.apply(null, {length: 1, get 0() { return {toString() { return 'x' + [1, 2] } } }}))", "1245 124x1,2\n"),
        ("function sloppy() { return typeof this } print(sloppy.bind('p')(), sloppy.call(1), sloppy.apply(true))", "object object object\n"),
    ]);
    throws(&[
        ("'use strict'; var s = new String('ab'); delete s[0]", "TypeError: Cannot delete property '0' of object"),
        ("var d = {get value() { Object.defineProperties({}, {p: d}); return 1 }, enumerable: true}; Object.defineProperties({}, {p: d})", "RangeError: too much recursion"),
    ]);
}

/// GlobalDeclarationInstantiation (§16.1.7) against a global object a
/// first script made non-extensible: a new `var` or function is a
/// TypeError, an existing one is kept.
#[test]
fn non_extensible_global_refuses_new_declarations() {
    for (first, second, want) in [
        (
            "var old = 1; Object.preventExtensions(globalThis)",
            "var newcomer;",
            "TypeError: Cannot declare global variable 'newcomer'",
        ),
        (
            "Object.freeze(globalThis)",
            "function g() {}",
            "TypeError: Cannot declare global function 'g'",
        ),
        (
            "var old = 1; Object.preventExtensions(globalThis)",
            "var old; old",
            "1",
        ),
        (
            "Object.preventExtensions(globalThis)",
            "{ function blockFn() {} } typeof blockFn",
            "undefined",
        ),
    ] {
        let (_b, mut e) = engine(Opts::default());
        let mut host = TestHost::default();
        assert_eq!(
            e.run_script(&mut host, first.as_bytes(), u64::MAX / 4)
                .unwrap(),
            Outcome::Normal
        );
        e.run_script(&mut host, second.as_bytes(), u64::MAX / 4)
            .unwrap();
        assert_eq!(
            super::run::display(&e, e.result().unwrap()),
            want,
            "{second}"
        );
    }
}

/// The confirmation's cases: §16.1.7 throws its SyntaxErrors before
/// CanDeclareGlobalVar's TypeError; B.3.2.2's store does nothing for a
/// function the global could not take; `Array.prototype.toString` with
/// a `join` that is no function (§23.1.3.36 step 3); and a deadline met
/// while an array's elements turn ordinary leaves it whole.
#[test]
fn confirmation_cases() {
    for (first, second, want) in [
        ("let x; Object.preventExtensions(globalThis)", "var newcomer; var x;", "SyntaxError: Identifier 'x' has already been declared"),
        (
            "Object.preventExtensions(globalThis); var hits = 0; Object.defineProperty(Object.prototype, 'blk', {set(v) { hits++ }, configurable: true})",
            "{ function blk() {} } hits",
            "0",
        ),
        (
            "globalThis.redone = 1",
            "delete globalThis.redone; { function redone() {} } typeof redone",
            "function",
        ),
    ] {
        let (_b, mut e) = engine(Opts::default());
        let mut host = TestHost::default();
        assert_eq!(e.run_script(&mut host, first.as_bytes(), u64::MAX / 4).unwrap(), Outcome::Normal);
        e.run_script(&mut host, second.as_bytes(), u64::MAX / 4).unwrap();
        assert_eq!(super::run::display(&e, e.result().unwrap()), want, "{second}");
    }
    cases(&[(
        "var a = [1]; a.join = 0; print(String(a))",
        "[object Array]\n",
    )]);
    let (_b, mut e) = engine(Opts::default());
    let mut host = TestHost::default();
    let make = "var a = []; for (var i = 0; i < 50000; i++) a[i] = i;";
    assert_eq!(
        e.run_script(&mut host, make.as_bytes(), u64::MAX / 4)
            .unwrap(),
        Outcome::Normal
    );
    host.deadline = Some(host.clock + 2);
    let cut = e.run_script(
        &mut host,
        b"Object.defineProperty(a, 0, {writable: false})",
        u64::MAX / 4,
    );
    assert_eq!(cut, Err(crate::Termination::Deadline));
    host.deadline = None;
    e.run_script(
        &mut host,
        b"print(Object.keys(a).length, a[0], a[49999], a.length)",
        u64::MAX / 4,
    )
    .unwrap();
    assert_eq!(host.out, "50000 0 49999 50000\n");
}

/// Values a built-in holds stay rooted across the collections it meets
/// ("Collection"), each case also run collecting at every safepoint
/// with the heap verified: a symbol's rope description (§20.4.1.1) and
/// the `join` a getter makes fresh for `Array.prototype.toString`
/// (§23.1.3.36), on a wrapper made for a primitive receiver too.
#[test]
fn builtins_keep_what_they_hold_rooted() {
    cases(&[
        (
            "var s = Symbol(('a' + 1 + 'aaaaaaaaaaaaaaaaaaaaaa') + ('b' + 2 + 'bbbbbbbbbbbbbbbbbbbbbb')); var o = {x: 1, y: [2]}; print(s.description.length, s.toString())",
            "48 Symbol(a1aaaaaaaaaaaaaaaaaaaaaab2bbbbbbbbbbbbbbbbbbbbbb)\n",
        ),
        (
            "print([].toString.call({get join() { return function () { return 'ok' + this.k; }; }, k: 1}))",
            "ok1\n",
        ),
        (
            "Number.prototype.join = function () { return typeof this + this.valueOf(); }; print([].toString.call(7), [].toString.call(true))",
            "object7 [object Boolean]\n",
        ),
        // LengthOfArrayLike (§7.3.19): a `length` getter's fresh object,
        // converted through its own valueOf.
        (
            "function f(a, b) { return a + b } print(f.apply(null, {get length() { return {valueOf: function () { return 2 }} }, 0: 'a', 1: 'b'}))",
            "ab\n",
        ),
    ]);
}

/// "Bounded work": each bound function `instanceof` unwraps (§13.10.2,
/// §10.4.1) charges fuel, so a long chain spends a slice's fuel.
#[test]
fn instanceof_charges_each_bound_function() {
    let (_b, mut e) = engine(Opts::default());
    let mut host = TestHost::default();
    let make =
        "var b = function () {}; for (var i = 0; i < 5000; i++) b = b.bind(null); var o = {};";
    assert_eq!(
        e.run_script(&mut host, make.as_bytes(), u64::MAX / 4),
        Ok(Outcome::Normal)
    );
    assert_eq!(
        e.run_script(
            &mut host,
            b"for (var j = 0; j < 2; j++) var r = o instanceof b; r",
            1000
        ),
        Ok(Outcome::Suspended)
    );
    assert_eq!(e.resume(&mut host, u64::MAX / 4), Ok(Outcome::Normal));
    assert_eq!(super::run::display(&e, e.result().unwrap()), "false");
}

/// A built-in reached through `apply` (§20.2.3.1) or a bound function
/// (§10.4.1.1) runs on registers grown past its caller's frame; they
/// are let go when it returns, so they root nothing for the rest of the
/// caller's run ("Values and the heap": the register stack is a root).
#[test]
fn natives_called_through_apply_give_their_registers_back() {
    for src in [
        "Boolean.apply(null, {length: 3000}); for (;;) {}",
        "var f = Boolean.bind(null, 1, 2); f.apply(null, {length: 3000}); for (;;) {}",
        "function g() { Boolean.apply(null, {length: 3000}); for (;;) {} } g()",
    ] {
        let (_b, mut e) = engine(Opts::default());
        let mut host = TestHost::default();
        assert_eq!(
            e.run_script(&mut host, src.as_bytes(), 20_000),
            Ok(Outcome::Suspended),
            "{src}"
        );
        let len = e.heap().registers_len();
        assert!(len < 100, "{src}: {len} registers held");
    }
}

/// A script function entered through apply or a bound function lets the
/// arguments past its registers go as it starts, `arguments` holding
/// them where it is made; nothing roots them while it runs ("Values and
/// the heap": the register stack is a root, traced whole).
#[test]
fn closures_entered_through_apply_hold_only_their_registers() {
    for (src, want) in [
        ("function g(a) { for (;;) {} } g.apply(null, {length: 3000})", ""),
        (
            "function g(a) { for (;;) {} } var h = g.bind(null, 1, 2); h.apply(null, {length: 3000})",
            "",
        ),
        (
            "function g() { print(arguments.length, arguments[2999]); for (;;) {} } g.apply(null, {length: 3000, 2999: 'last'})",
            "3000 last\n",
        ),
        (
            "function g(a, b) { print(a, b); for (;;) {} } g.bind(null, 1)(2, 3, 4, 5)",
            "1 2\n",
        ),
    ] {
        let (_b, mut e) = engine(Opts::default());
        let mut host = TestHost::default();
        assert_eq!(
            e.run_script(&mut host, src.as_bytes(), 20_000),
            Ok(Outcome::Suspended),
            "{src}"
        );
        assert_eq!(host.out, want, "{src}");
        let len = e.heap().registers_len();
        assert!(len < 100, "{src}: {len} registers held");
    }
}

/// §14.7.5.9 with §10.4.3: a String wrapper's own `length`, not
/// enumerable, shadows an enumerable one up its chain; §10.2.4.1:
/// %ThrowTypeError% has an own frozen `name`, the empty string (test262
/// built-ins/ThrowTypeError/name.js); §B.2.2.3: `__defineSetter__`
/// names itself refusing a non-callable setter.
#[test]
fn wrapper_length_thrower_name_and_define_setter() {
    cases(&[
        (
            "var s = new String('ab'); Object.setPrototypeOf(s, {length: 99, x: 1}); var r = ''; for (var k in s) r += k + ','; print(r)",
            "0,1,x,\n",
        ),
        (
            "var t = Object.getOwnPropertyDescriptor(function () { 'use strict'; return arguments; }(), 'callee').get; var d = Object.getOwnPropertyDescriptor(t, 'name'); print(JSON_(d)); function JSON_(d) { return (d.value === '') + ',' + d.writable + ',' + d.enumerable + ',' + d.configurable; }",
            "true,false,false,false\n",
        ),
    ]);
    throws(&[
        (
            "({}).__defineSetter__('x', 1)",
            "TypeError: Object.prototype.__defineSetter__: Expecting function",
        ),
        (
            "({}).__defineGetter__('x', 1)",
            "TypeError: Object.prototype.__defineGetter__: Expecting function",
        ),
    ]);
}

/// §16.1.7 and B.3.2.2 step 12 create block globals before functions
/// and ordinary variables. Each declarator list binds left to right.
#[test]
fn global_property_order() {
    cases(&[(
        "var a, b, c; function f() {} { function g() {} } print(Object.keys(this))",
        "g,f,a,b,c\n",
    )]);
}

/// §20.1.2.1, §20.2.3.2 and §10.4.4.6 visit every argument, even
/// undefined values. Gathering and moving apply's list cost a pass each.
#[test]
fn argument_passes_check_deadline() {
    for (src, limit) in [
        ("Object.assign.apply(null,{0:{},length:4098})", 3),
        (
            "Function.prototype.bind.apply(function(){},{length:4098})",
            3,
        ),
        (
            "(function(){return arguments.length}).apply(null,{length:4098})",
            3,
        ),
        ("Boolean.call.apply(Boolean,{length:8200})", 6),
        ("Boolean.bind(null,1).apply(null,{length:8200})", 6),
    ] {
        let (_b, mut e) = engine(Opts::default());
        let mut host = TestHost {
            deadline: Some(limit + 1),
            ..TestHost::default()
        };
        assert_eq!(
            e.run_script(&mut host, src.as_bytes(), u64::MAX / 4),
            Err(crate::Termination::Deadline),
            "{src}"
        );
        host.deadline = None;
        assert_eq!(e.run_script(&mut host, b"1", 100), Ok(Outcome::Normal));
    }
}

/// §23.1.3. Getters may return otherwise unrooted ropes or observe
/// movement direction even when the ranges are disjoint.
#[test]
fn array_getters() {
    cases(&[
        ("var half='aaaaaaaaaaaaaaaa';var a={length:1,get 0(){return half+half}}; var p=Array.prototype;print(p.indexOf.call(a,half+half),p.lastIndexOf.call(a,half+half),p.includes.call(a,half+half))","0 0 true\n"),
        ("var log='';function obj(){return {length:2,get 0(){log+='a'},get 1(){log+='b'},set 0(v){},set 1(v){}}}Array.prototype.unshift.call(obj(),1,2,3);Array.prototype.splice.call(obj(),0,0,1,2,3);print(log)","baba\n"),
    ]);
}

/// §23.1.1–3. Length, holes and observable creation and mutation order.
#[test]
fn array_creation_and_edits() {
    let (_budget, mut e) = engine(Opts::default());
    let mut host = TestHost::default();
    assert_eq!(
        e.run_script(
            &mut host,
            b"Array.prototype.copyWithin.call({length:4294967300},4294967299,4294967298)",
            100_000
        ),
        Ok(Outcome::Normal)
    );
    assert!(e
        .heap()
        .lookup_atom(crate::StrView::Latin1(b"4294967299"))
        .is_none());
    cases(&[("let a={length:4294967300};Object.defineProperty(a,4294967299,{value:1});try{Array.prototype.copyWithin.call(a,4294967299,4294967298)}catch(e){print(e.name,a[4294967299])}","TypeError 1\n")]);
    throws(&[
        (
            "Array.of.call(Symbol.bind(),1)",
            "TypeError: Symbol is not a constructor",
        ),
        (
            "let a=[];a.constructor={[Symbol.species]:Symbol};a.slice()",
            "TypeError: Symbol is not a constructor",
        ),
        (
            "Array.of.call(Symbol,1)",
            "TypeError: Symbol is not a constructor",
        ),
        (
            "Array.from.call(Symbol,[2])",
            "TypeError: Symbol is not a constructor",
        ),
    ]);
    cases(&[("let a={length:4294967300,4294967298:3};Array.prototype.copyWithin.call(a,4294967298,4294967296,4294967298);print(4294967298 in a)","false\n")]);
    cases(&[
 ("var a=Array(3);print(Array.isArray(a),a.length,0 in a,Array.of(3).length,new Array('s'),a instanceof Array)","true 3 false 1 s true\n"),
 ("var a=[1,,3];print(a.push(4,5),a.pop(),a.shift(),a.unshift('x','y'),a,2 in a);print(a.reverse(),1 in a)","5 5 1 5 x,y,,3,4 false\n4,3,,y,x true\n"),
 ("var a=[1,,3,4];print(a.splice(1,2,6,7,8),a);print(a.splice(0,3),a,a.toSpliced(1,0,9))",",3 1,6,7,8,4\n1,6,7 8,4 8,9,4\n"),
 ("var a=[1,,3,4];print(a.slice(-3,-1),a.with(-2,8),a.toReversed(),1 in a.with(0,0));print(a.copyWithin(1,0,3),a.fill(9,-2))",",3 1,,8,4 4,3,,1 true\n1,1,9,9 1,1,9,9\n"),
 ("var a={length:4294967296,4294967295:7};print(Array.prototype.pop.call(a),a.length);print(Array.from({0:2,length:2},(x,i)=>i?3:x))","7 4294967295\n2,3\n"),
 ("var a=[1,,3];a[1]=a;print(a.join('|'));a.join=undefined;print(a.toString())","1||3\n[object Array]\n"),
 ("var a=[1,2]; a.constructor={[Symbol.species]:function(n){this.n=n}};var b=a.map(x=>x*2); print(b.n,b[1],Array.isArray(b))","2 4 false\n"),
 ("var a={0:3,length:2,[Symbol.isConcatSpreadable]:true};print([1].concat(a,[4]),[1,[2,[3]],,4].flat(Infinity),[1,,2].flatMap(x=>[x,x]))","1,3,,4 1,2,3,4 1,1,2,2\n"),
 ]);
    throws(&[
        ("Array(-1)", "RangeError: Invalid array length"),
        (
            "[].reduce((a,b)=>a+b)",
            "TypeError: Reduce of empty array with no initial value",
        ),
    ]);
}
/// §23.1.3. Callback order, skipped holes and stable collection before sort.
#[test]
fn array_callback_order() {
    cases(&[
 ("var a=[1,,3];var r=a.map((x,i)=>{a.push(4);return x*2});print(r,1 in r,a,r.filter(x=>x>2),r.at(-1))","2,,6 false 1,,3,4,4 6 6\n"),
 ("var a=[1,,3];print(a.reduce((x,y)=>x-y),a.reduceRight((x,y)=>x-y),a.every(x=>x>0),a.some(x=>x===3));a.forEach(printIndex);function printIndex(x,i){print(i)}","-2 2 true true\n0\n2\n"),
 ("var a=[,NaN,2,2];print(a.includes(NaN),a.includes(undefined),a.indexOf(undefined),a.lastIndexOf(2,-2),a.findIndex(x=>x===undefined),a.findLastIndex(x=>x===2))","true true -1 2 0 3\n"),
 ("var a=[10,,2,1,undefined];print(a.toSorted(),a.sort((x,y)=>x-y),4 in a);print(['b2','a1','b1'].sort((x,y)=>x[0]<y[0]?-1:x[0]>y[0]?1:0))","1,10,2,, 1,2,10,, false\na1,b2,b1\n"),
 ("var a=[{valueOf(){return 2}},,{valueOf(){return 1}}];var b=a.toSorted((x,y)=>({valueOf(){return x-y}})); print(+b[0],+b[1],2 in b)","1 2 true\n"),
 ("var a=[1,2];var seen='';Object.defineProperty(a,0,{get(){seen+='g';return 1},set(v){seen+=v}});a.reverse();print(seen,a[1])","g2 1\n"),
 ]);
}

/// §22.1.3. Coercion order, single-alignment matching and surrogate pairs.
#[test]
fn string_hooks_and_boundaries() {
    cases(&[
        (r#"var log='';'xy'.split({toString(){log+='s';return 'x'}},{valueOf(){log+='l';return 0}}); print(log,'abc'.endsWith('ac'),'abc'.replace('ax','!'),'abc'.padEnd(Infinity,''))"#,"ls false abc abc\n"),
        (r#"print('\ud800\ud800\udc00'.toWellFormed().codePointAt(1),'\udc00\ud800'.toWellFormed().charCodeAt(1),'\ud800\udc00'.localeCompare('\ue000'),'x'.trimLeft==='x'.trimStart)"#,"65536 65533 1 true\n"),
        ("print('a'.replaceAll({[Symbol.match]:true,get flags(){return {toString(){return 'g'}}},toString(){return 'a'}},'b'))","b\n"),
    ]);
    throws(&[
        (
            "'a'.replaceAll({[Symbol.match]:true,flags:''},'b')",
            "TypeError: replaceAll requires a global pattern",
        ),
        (
            "'a'.includes({[Symbol.match]:true})",
            "TypeError: Search string must not be a regular expression",
        ),
    ]);
}

/// §22.1.2 and §22.1.3 operate on UTF-16 including isolated surrogates.
#[test]
fn string_units_and_boundaries() {
    cases(&[
("var s=String.fromCodePoint(128578);print(s.length,s.codePointAt(0),s.charCodeAt(1),s.at(-1)===s[1],s.at(2),s.charCodeAt(-1))","2 128578 56898 true undefined NaN\n"),
("var t=String.fromCharCode(-1,55296,0);print(t.charCodeAt(0),t.isWellFormed(),t.toWellFormed().charCodeAt(1),String.fromCodePoint(65536).isWellFormed())","65535 false 65533 true\n"),
("print('abc'.slice(-2),'abc'.substr(-2,1),'abc'.substring(3,1),'  ab  '.trim(),'x'.padStart(4,'ab'),'x'.padEnd(4,'ab'),'abc'.repeat(2))","bc b bc ab abax xaba abcabc\n"),
("print(String.raw({raw:['a','b','c']},1,2),'abc'.concat(2,'f'),String.prototype.charAt.call(12,1))","a1b2c abc2f 2\n"),
]);
    throws(&[
        (
            "String.fromCodePoint(1.5)",
            "RangeError: Invalid code point",
        ),
        ("'x'.repeat(Infinity)", "RangeError: Invalid count value"),
    ]);
}
/// §22.1.3, literal search and replacement, GetSubstitution and symbol hooks.
#[test]
fn string_search_and_replacement() {
    cases(&[
("print('aabaaba'.indexOf('aba'),'ababa'.lastIndexOf('aba',2),'abc'.lastIndexOf('',NaN),'abc'.includes('bc',2),'abc'.startsWith('abd'),'abc'.endsWith('ab',2))","1 2 3 false false true\n"),
("print('ababa'.split('aba').join('|'),'ab'.split('',1),''.split('').length,'a,,'.split(',').length,'abc'.split(undefined,0).length)","|ba a 0 3 0\n"),
("print('aba'.replace('b','[$&][$' + String.fromCharCode(96) + \"][$'][$$]\"),'aa'.replaceAll('', '-'),'aaaa'.replaceAll('aa','b'))","a[b][a][a][$]a -a-a- bb\n"),
("print('abcabc'.replaceAll('bc',(s,i,t)=>({toString(){return i+t.length}})), 'a'.split({[Symbol.split](s,n){return s+n}},2))","a7a10 a2\n"),
("print('a'.replace({get [Symbol.replace](){return function(s,x){return s+x}}},'b'),'aaa'.replaceAll('aa',''))","ab a\n"),
]);
}

/// §21.1.2–3. Exact decimal ties, subnormals and changes of notation.
#[test]
fn number_formatting_and_globals() {
    cases(&[
("print((2.5).toFixed(),(-2.5).toFixed(0),(1.005).toFixed(2),(0.125).toFixed(2),(-0.001).toFixed(2),(0.00002).toFixed(2))","3 -3 1.00 0.13 -0.00 0.00\n"),
("print((9.999).toPrecision(3),(99.9).toPrecision(2),(0.000001).toPrecision(2),(0).toPrecision(3),Number.MIN_VALUE.toPrecision(3))","10.0 1.0e+2 0.0000010 0.00 4.94e-324\n"),
("print((10).toExponential(),(1.25).toExponential(1),(9.99).toExponential(1),(1e21).toFixed(2),(1).toFixed(100).length)","1e+1 1.3e+0 1.0e+1 1e+21 102\n"),
("print(Number.isNaN('x'),isNaN('x'),Number.isFinite(null),isFinite(null),Number.isInteger(1.5),Number.isSafeInteger(Number.MAX_SAFE_INTEGER+1),Number.EPSILON>0)","false true false true false false true\n"),
("print(parseInt===Number.parseInt,parseFloat===Number.parseFloat,parseInt('  -0xFFz'),parseInt('zz!',36),parseInt('011',2),parseInt('9007199254740995'),1/parseInt('-0'),parseFloat('-.5e+2z'),parseFloat('1e-'),parseFloat('Infinity!'))","true true -255 1295 3 9007199254740996 -Infinity -50 1 Infinity\n"),
]);
}
/// §21.3. Signed zeros, ties to positive infinity, variadic coercion.
#[test]
fn math_namespace() {
    cases(&[
("print(Math.hypot(Number.MAX_VALUE,Number.MAX_VALUE,NaN),Math.hypot(Infinity,NaN))","NaN Infinity\n"),
("try{NaN.toFixed(-1)}catch(e){print(e.name)} print(NaN.toPrecision(-1),NaN.toExponential(-1),parseInt('1'+'0'.repeat(309)),parseInt('0x',16),parseInt('0x',10),parseInt('a',37))","RangeError\nNaN NaN Infinity NaN 0 NaN\n"),
("print((1234567.1256).toLocaleString(),(-0).toLocaleString(),(1e-8).toLocaleString(),Infinity.toLocaleString())","1,234,567.126 -0 0 ∞\n"),
("print(Math.round(-1.5),1/Math.round(-0.5),1/Math.min(0,-0),1/Math.max(-0,0),Math.min(),Math.max(),Math.hypot(3,4,12),Math.hypot(NaN,Infinity))","-1 -Infinity -Infinity Infinity Infinity -Infinity 13 Infinity\n"),
("print(Math.pow(-1,Infinity),Math.cbrt(-8),Math.log2(1024),Math.acos(-1)===Math.PI,Math.atanh(1),Math.sin(0),Math.exp(0),Math.fround(16777217),Math.clz32(0),Math.imul(-2,3))","NaN -2 10 true Infinity 0 1 16777216 32 -6\n"),
("var x=Math.random();print(x>=0,x<1,x!==Math.random(),Object.prototype.toString.call(Math)); print(Math.max(NaN,{valueOf(){print('called');return 42}}))","true true true [object Math]\ncalled\nNaN\n"),
]);
}

/// §25.5.1, JSON.parse and InternalizeJSONProperty.
#[test]
fn json_parse_and_revive() {
    cases(&[
        ("let r; print(JSON.parse('1',function(){r=this;return 2}),r['']);JSON.parse('{}',function(){r=this});print(typeof r[''])","2 1\nobject\n"),
        (
            r#"var o=JSON.parse('{"__proto__":true,"a":3,"a":2,"b":[-0,null,4.5e2]}');print(Object.hasOwn(o,'__proto__'),o.a,1/o.b[0],o.b[1],o.b[2])"#,
            "true 2 -Infinity null 450\n",
        ),
        (
            r#"var log='';var a=JSON.parse('{"x":[1,2],"b":3}',function(k,v){log+=k+',';if(k!=='0')return typeof v==='number'?2*v:v});print(log,0 in a.x,a.x[1],a.b)"#,
            "0,1,x,b,, false 4 6\n",
        ),
        (
            r#"print(JSON.parse('"\\uD800"').charCodeAt(0),JSON.parse('1e400'),JSON.parse('123',function(){return undefined}))"#,
            "55296 Infinity undefined\n",
        ),
    ]);
    for text in [
        "",
        "00",
        "1.",
        "+2",
        "-",
        "1e",
        "[1,]",
        "[,2]",
        "{a:1}",
        "{\"a\":1,}",
        "true null",
        "NaN",
        "\"\\q\"",
        "\"\\u12\"",
        "\"\n\"",
    ] {
        let src = format!("JSON.parse({text:?})");
        throws(&[(&src, "SyntaxError: Invalid JSON")]);
    }
}
/// §25.5.2, toJSON, replacer, property list, gap and cycle handling.
#[test]
fn json_stringify() {
    cases(&[
        ("let log='';print(JSON.stringify({get toJSON(){log+='a';return ()=>({a:3})}},function(k,v){log+=k;return v}),log)", "{\"a\":3} aa\n"),
        (
            r#"print(JSON.stringify({b:undefined,a:[1,,null,Infinity,Symbol(),()=>1],c:'\uD800',d:'\n"'}))"#,
            "{\"a\":[1,null,null,null,null,null],\"c\":\"\\ud800\",\"d\":\"\\n\\\"\"}\n",
        ),
        (
            r#"print(JSON.stringify({a:2,b:1,c:0},['b',new String('a'),'a'],2))"#,
            "{\n  \"b\": 1,\n  \"a\": 2\n}\n",
        ),
        (
            r#"var o={toJSON(k){return k+'!'}};print(JSON.stringify({x:o,y:o},function(k,v){return k==='x'?v+'?':v}))"#,
            "{\"x\":\"x!?\",\"y\":\"y!\"}\n",
        ),
        (
            r#"var o=Object.create({x:3});o.y=1;print(JSON.stringify(o,['x','y']),JSON.stringify([new Number(2),new Boolean(false),new String('xy')]),JSON.stringify(undefined))"#,
            "{\"x\":3,\"y\":1} [2,false,\"xy\"] undefined\n",
        ),
    ]);
    throws(&[(
        "var a=[];a[0]=a;JSON.stringify(a)",
        "TypeError: Converting circular structure to JSON",
    )]);
}
#[test]
fn json_deep_inputs_use_heap_stacks() {
    let r=run("var s='['.repeat(1200)+'0'+']'.repeat(1200);print(JSON.stringify(JSON.parse(s,(k,v)=>v))===s)");
    assert_eq!(r.out, "true\n");
}

/// §13.2.8.4, §20.2.3.5 and §22.1.2.4. Site identity, receiver,
/// invalid escapes, original source and frozen raw and cooked strings.
#[test]
fn tagged_templates_and_source() {
    cases(&[
        ("let a=Object.getOwnPropertyDescriptor(Function.prototype,'caller');let b=Object.getOwnPropertyDescriptor(Function.prototype,'arguments');print(a.get===b.set,a.configurable,b.enumerable);try{Function.prototype.caller}catch(e){print(e.name)}try{(function(){}).arguments=1}catch(e){print(e.name)}","true true false\nTypeError\nTypeError\n"),
        ("let g=Object.getOwnPropertyDescriptor({get y() {return 1}},'y').get;print(g.toString())","get y() {return 1}\n"),
        (r#"var obj={tag(a,b){print(this===obj,a[0].length,a.raw[0].length,b,Object.isFrozen(a),Object.isFrozen(a.raw))}};obj.tag`a\n${3}!`"#,"true 2 3 3 true true\n"),
        (r#"function f(){return (a=>a)`x`}print(f()===f(),f()===(a=>a)`x`,String.raw`a\n${2}b`)"#,"true false a\\n2b\n"),
        (r#"print((a=>a[0])`\xQ`,(a=>a.raw[0])`\xQ`)"#,"undefined \\xQ\n"),
        ("function f( x ) { /*hi*/ return x } print(f.toString(),(x => x+1).toString(),({a() {}}).a.toString())","function f( x ) { /*hi*/ return x } x => x+1 a() {}\n"),
    ]);
}

/// §19.2.1, §20.2.1. Direct/indirect eval, lexical environments and source.
#[test]
fn dynamic_compilation() {
    cases(&[
        ("'use strict';globalThis.x=1;eval('');try{x=(delete globalThis.x,2)}catch(e){print(e.name)}print(typeof x)","ReferenceError\nundefined\n"),
        ("var x=1; function f(){eval('var x=(delete x,2)');print(x,globalThis.x)}f()","2 1\n"),
        ("var x=1;function f(){eval('var x={valueOf(){delete x;return 4}};x++');print(x,globalThis.x)}f()","5 1\n"),
        ("var x=1; function f(){x=(eval('var x=2'),3);print(x,globalThis.x)}f()","2 3\n"),
        ("let x=1; function f(){x+=(eval('var x=2'),3);print(x)}f();print(x)","2\n4\n"),
        ("function f(){try{throw 1}catch(e){eval('function e(){}');print(e)} print(typeof e)} f()","1\nfunction\n"),
        ("function f(){eval('var x=1');x=(delete x,2);print(x,typeof globalThis.x)} f()","2 undefined\n"),
        ("function f(){let x=1;return function(){eval('var x=2'); print(x,delete x,x)}} f()()","2 true 1\n"),
        ("let f;try{eval('throw 4')}catch(e){print(e)};try{eval('let x=x')}catch(e){print(e.name)};try{Function('}','return 2')}catch(e){print(e.name)}","4\nReferenceError\nSyntaxError\n"),
        ("let f=Function('x','return function(){return x}');print(f(3)(), String(f(3)))","3 function(){return x}\n"),
        ("function f(){return eval('f()')}try{f()}catch(e){print(e.name)}","RangeError\n"),
        ("let x=2;function f(x){let z=5;print(eval('x+=z;x'),x,(0,eval)('x'),eval?.('x'));} f(3)","8 8 2 2\n"),
        ("function f(){eval('var y=1; function add(v){return y+=v}');print(add(2),y,eval('delete y'),typeof y)}f();print(typeof y,typeof add)","3 3 true undefined\nundefined undefined\n"),
        ("function f(x){return eval('let z=2;()=>x+=z')} let g=f(1);print(g(),g())","3 5\n"),
        ("function f(){'use strict'; eval('var a=1'); print(typeof a,eval('this'),eval('arguments[0]'))} f(9)","undefined undefined 9\n"),
        ("function F(){this.x=1; print((()=>eval('new.target === F && this.x===1'))())} new F()","true\n"),
        ("function f(){const a=2;try{eval('a=1')}catch(e){print(e.name)}try{eval('var a')}catch(e){print(e.name)} } f()","TypeError\nSyntaxError\n"),
        ("let x=4; function f(x){return new Function('a','return a+x')} let g=f(3);print(g(1),g.name,g.length,String(g))","5 anonymous 1 function anonymous(a\n) {\nreturn a+x\n}\n"),
        ("print(Function('return typeof anonymous')(),eval(42));try{Function('a/*','*/return 1')}catch(e){print(e.name)}","undefined 42\nSyntaxError\n"),
        (r#"let s='\ud800';let f=Function("return '"+s+"'");print(f()===s,String(f).includes(s),eval('String.raw\u0060'+s+'\u0060')===s)"#,"true true true\n"),
        ("function f(eval){return eval(2)}print(f(x=>x*3))","6\n"),
        ("let fs=[];for(let i=0;i<3;i++)fs.push(()=>eval('i'));print(fs[0](),fs[2]());","0 2\n"),
    ]);
}
/// ECMA-262 §13.3.6. Direct eval retains access to locals.
#[test]
fn only_potential_direct_eval_and_with_require_dynamic_scopes() {
    let dynamic = |source| {
        let parsed = super::ok(source);
        crate::compile::analyze::analyze(&parsed.ast, parsed.root, &super::budget())
            .unwrap()
            .dynamic
    };
    for src in [
        "const alias=eval;function f(x){return alias('x')}",
        "(0,eval)('x')",
        "eval?.('x')",
        "globalThis.eval('x')",
        "function f(eval){return eval}",
        "({eval:'eval'})",
        "eval`x`",
        "new eval()",
    ] {
        assert!(!dynamic(src), "{src}");
    }
    for src in [
        "function f(x){return ((eval))('x')}",
        "function f(eval){return eval('x')}",
        "function f(x){return ()=>eval('x')}",
        "eval(...args)",
        "with({}){}",
    ] {
        assert!(dynamic(src), "{src}");
    }
    cases(&[
        ("let x=1; const go=eval;function f(x){print(go('x'), (0,eval)('x'), eval?.('x'),globalThis.eval('x'),x)}f(7)","1 1 1 1 7\n"),
        ("let x=1; function f(x){return ()=>((eval))('++x')} let next=f(4);print(next(),next(),x)","5 6 1\n"),
    ]);
}

#[test]
fn global_eval_function_redeclaration() {
    let (_b, mut e) = engine(STRESS);
    let mut h = TestHost::default();
    for (script, outcome) in [
        ("eval('function g(){}')", Outcome::Normal),
        ("let g=1", Outcome::Threw),
        ("print(delete g)", Outcome::Normal),
        ("let g=1; print(g)", Outcome::Normal),
    ] {
        assert_eq!(
            e.run_script(&mut h, script.as_bytes(), STRESS.fuel),
            Ok(outcome),
            "{script}"
        );
    }
    assert_eq!(h.out, "true\n1\n");
}
#[test]
fn host_dynamic_policy() {
    let (_b, mut e) = engine(STRESS);
    let mut h = TestHost {
        deny_eval: true,
        ..TestHost::default()
    };
    assert_eq!(e.run_script(&mut h,b"print(eval(3));try{eval('1')}catch(e){print(e.name)}try{Function()}catch(e){print(e.name)}",STRESS.fuel),Ok(Outcome::Normal));
    assert_eq!(h.out, "3\nEvalError\nEvalError\n");
}

#[test]
fn eval_nested_catch() {
    cases(&[("function f(){try{try{throw 3}catch(e){try{return eval('e')}catch(x){}}}finally{print('finally')}} print(f())","finally\n3\n"),("for(let i=0;i<1;i++){try{eval('throw 1')}catch(e){try{eval('var u');continue}catch(ignore){}throw e}} print('ok')","ok\n")]);
}

/// §23.1.5, §22.1.5, §10.4.4.6, §27.1.3. Iterator prototypes, brands,
/// re-entry, live lengths, and Unicode code point boundaries.
#[test]
fn iterator_methods() {
    cases(&[
        (
            "let a=[4], i=a.entries();print(i[Symbol.iterator]()===i, Object.prototype.toString.call(i), i.next().value); a.push(7);print(i.next().value,i.next().done);a.push(8);print(i.next().done)",
            "true [object Array Iterator] 0,4\n1,7 true\ntrue\n",
        ),
        (
            "let o={get 0(){throw 1},length:2};print(Array.from(Array.prototype.keys.call(o)))",
            "0,1\n",
        ),
        (
            "let it=Array.prototype.values.call({get length(){try{it.next()}catch(e){print(e.name)}return 1},get 0(){throw 4}});try{it.next()}catch(e){print(e,it.next().done)}",
            "TypeError\n4 true\n",
        ),
        (
            "let a=[];let f=a.values; print(f===a[Symbol.iterator]);Array.prototype.values=42; (function(){print(arguments[Symbol.iterator]===f,Array.from(arguments))})(2,3)",
            "true\ntrue 2,3\n",
        ),
        (
            r"let s='a\uD800\uD800\uDC00\uDC00z'; print(Array.from(s,x=>x.codePointAt(0)));let it=s[Symbol.iterator]();print(Object.prototype.toString.call(it),it[Symbol.iterator]()===it)",
            "97,55296,65536,56320,122\n[object String Iterator] true\n",
        ),
    ]);
    throws(&[
        (
            "[].values().next.call(''[Symbol.iterator]())",
            "TypeError: Incompatible iterator receiver",
        ),
        (
            "''[Symbol.iterator]().next.call([][Symbol.iterator]())",
            "TypeError: Incompatible iterator receiver",
        ),
    ]);
}

/// §7.4, §23.1.2.1. Iterator method before construction, cached next,
/// late return, and throw completion priority even under collection.
#[test]
fn iterator_consumers() {
    cases(&[
        (
            "function C(){print('ctor',arguments.length)}let src={get [Symbol.iterator](){print('get');return function(){print('call',this===src);return [6,8].values()}}};let out=Array.from.call(C,src,(v,i)=>i+v);print(out.length,out[1],out instanceof C)",
            "get\nctor 0\ncall true\n2 9 true\n",
        ),
        (
            "let src={[Symbol.iterator](){return this},get next(){print('once');let i=0;return ()=>({done:i===2,get value(){return {v:++i}}})}};print(Array.from(src,x=>x.v))",
            "once\n1,2\n",
        ),
        (
            "let it=[1].values();try{Array.from(it,()=>{it.return=function(){print('return');throw 2};throw {v:1}})}catch(e){print(e.v)}",
            "return\n1\n",
        ),
        (
            "let it={[Symbol.iterator](){return this},next(){return {get value(){throw 1}}},return(){print('wrong')}};try{Array.from(it)}catch(e){print(e)}",
            "1\n",
        ),
    ]);
    throws(&[
        (
            "Array.from({[Symbol.iterator](){return 3}})",
            "TypeError: Iterator is not an object",
        ),
        (
            "Array.from({[Symbol.iterator](){return this},next(){return 4}})",
            "TypeError: Iterator result is not an object",
        ),
    ]);
}

/// §20.1.2 Object.fromEntries and Object.groupBy.
#[test]
fn iterator_collection() {
    cases(&[
        (
            "let k=Symbol();let a=Object.fromEntries([['__proto__',2],[k,3],{get 0(){return {toString(){print('key');return 'zz'}}},get 1(){print('value');return {x:8}}}]);print(Object.getPrototypeOf(a)===Object.prototype,a.__proto__,a[k],a.zz.x)",
            "value\nkey\ntrue 2 3 8\n",
        ),
        (
            "let k=Symbol();let g=Object.groupBy('abca',(x,i)=>i===1?k:x==='a'?'__proto__':0);print(Object.getPrototypeOf(g),g[k],g.__proto__,g[0])",
            "null b a,a c\n",
        ),
        (
            "let it=[1].values();it.return=()=>print('closed');try{Object.fromEntries(it)}catch(e){print(e.name)};it=[1].values();it.return=()=>print('closed');try{Object.groupBy(it,()=>({toString(){throw 1}}))}catch(e){print(e)}",
            "closed\nTypeError\nclosed\n1\n",
        ),
    ]);
}

// §10.2.11 and §15.1. Parameters initialize left to right, before
// body declarations, with their own environment for expressions.
#[test]
fn formal_parameters() {
    cases(&[
        ("function f(a=1){function arguments(){return 1}{function arguments(){return 2}}return arguments()}function g(a=1){var arguments;{function arguments(){return 3}}return arguments()}print(f(),g())","2 3\n"),
        ("print(Object.getOwnPropertyDescriptor({set x(v=1){}},'x').set.length)", "0\n"),
        ("function f(a=1){function a(){return 'top'}{function a(){return 'block'}}return a()}print(f())","top\n"),
        ("function f(){function arguments(){return 1}{function arguments(){return 2}}return arguments()}print(f(),(()=>{{function arguments(){return 3}}return arguments()})())","2 3\n"),
        ("function f(p=eval('var arguments')){} try{ f() }catch(e){print(e.name)}; function g(a=1){ {function a(){}} print(a) } g()", "SyntaxError\n1\n"),
        ("function f(a,b=a+1,c=b,...r){print(a,b,c,r,r.length,arguments.length)} f(2); f(3,null,1,4,5); print(f.length)", "2 3 3  0 1\n3 null 1 4,5 2 5\n1\n"),
        ("var x=7; function f(a=()=>x,b=3,c=()=>b){var x=1,b; print(a(),b); b=8; print(c(),b)} f()", "7 3\n3 8\n"),
        ("function f(a=arguments[1],b,...r){b=9;print(a,b,arguments[1],r[0]);try{arguments.callee}catch(e){print(e.name)}} f(undefined,4,5)", "4 9 4 5\nTypeError\n"),
        ("function f(a=()=>b,b=3){return a} print(f()()); print(((a=6,...b)=>a+b.length)(undefined,1,2))","3\n8\n"),
        ("function f(a=a){ } try{f()}catch(e){print(e.name)}; try{((a=b,b=1)=>a)()}catch(e){print(e.name)}", "ReferenceError\nReferenceError\n"),
        ("var o={m(a=this.x){return a},x:5};print(o.m(),new Function('x=1','...r','return x+r.length')(undefined,1,2));print(((x=()=>1)=>x.name)())", "5 3\nx\n"),
        ("function f(x=2,g=()=>x){var x; x=5; print(eval('x'),g())} f()", "5 2\n"),
        ("function f(a,b,...c){print(b,c.length,arguments.length)} for(let n=0;n<2;n++) { f(1) }", "undefined 0 1\nundefined 0 1\n"),
    ]);
}

// §13.2.4, §13.2.5, §13.3.8. Spread consumes iterators in position.
// CopyDataProperties creates data properties, including symbols.
#[test]
fn spread_expressions() {
    let overflow = run("try{print(...new Array(65537))}catch(e){print(e.name)}print(...[42])");
    assert_eq!(overflow.outcome, Outcome::Normal);
    assert_eq!(overflow.out, "RangeError\n42\n");
    cases(&[
        ("print(eval(...[]));function f(eval){print(eval(...[2,3]))} f((a,b)=>a+b)", "undefined\n5\n"),
        ("var a=[,...'A😀',...[1,,3],];print(a,a.length,0 in a,4 in a)",",A,😀,1,,3 6 false true\n"),
        ("let k=Symbol();let a={get x(){delete this.y;return 1},y:2,[k]:8,['__proto__']:9};let b={set x(v){print('bad')},...null,...a,...'hi'};print(b.x,b.y,b[k],b.__proto__,b[1])","1 undefined 8 9 i\n"),
        ("let o={x:4,f(...args){return this.x+args.length}};print(o.f(0,...'ab',...[]),o['f']?.(...[1]));print(o.absent?.(...null))","7 5\nundefined\n"),
        ("function C(a,b){this.n=a+b} print(new C(...[3,4]).n);function f(){let a=7;return eval(...['a',0])} print(f())","7\n7\n"),
        ("let v={[Symbol.iterator](){print(1);return {next(){print(2);return {done:true}}}}};function g(){print(3);return 4} print(...v,g(),...[5])","1\n2\n3\n4 5\n"),
        ("let a=new Array(3000);a[2999]=7; function f(x,...tail){print(x,tail.length,tail[tail.length-1])}f(9,...a)","9 3000 7\n"),
        ("try{print(...{})}catch(e){print(e.name)};try{new Array(...null)}catch(e){print(e.name)}","TypeError\nTypeError\n"),
    ]);
}

// §13.15.5 and §14.3.3. Assignment and binding patterns share reads,
// defaults and closing, including nested abrupt completions.
#[test]
fn destructuring() {
    cases(&[
        ("let {...r}='ab';let {...s}={x:3};print(r[0],r[1],s.x)", "a b 3\n"),
        ("let a=[];for(const [k,{x=2}] of [[1,{}],[3,{x:4}]])a.push(()=>k+x);print(a[0](),a[1]())","3 7\n"),
        ("let it={next(){return {value:[undefined]}},[Symbol.iterator](){return this},return(){print('return');return {}}};try{for(let [a=a] of it){break}}catch(e){print(e.name)}","return\nReferenceError\n"),
        ("let [a,,b=2,...r]=[1,8,,3,4];const {x:{p=q}={},y=5,...other}={x:{p:7},foo:42};print(a,b,r,p,y,other.foo)", "1 2 3,4 7 5 42\n"),
        ("let x,y,r; let a=[{a:1},[2,3]]; print(([{a:x},[y,...r]]=a)===a,x,y,r); ([x,y]=[y,x]);print(x,y)", "true 1 2 3\n2 1\n"),
        ("let k=Symbol(); let o={[k]:1,0:2,__proto__:null,['__proto__']:4,x:5};let {[k]:a,0:b,...r}=o;print(a,b,r[k],r[0],r.__proto__,Object.keys(r))","1 2 undefined undefined 4 __proto__,x\n"),
        ("let a=5; function f({a=2},[b=a,...r],...{length:c}){let g=()=>b;print(a,g(),r,c)} f({},[,9],3,4);print(f.length,a)", "2 2 9 2\n2 5\n"),
        ("try{throw {m:[3]}}catch({m:[x],y=x}){ print(y) } let f=([a],{b=()=>a})=>b();print(f([4],{}))", "3\n4\n"),
        ("let o={}; let k={toString(){print(1);return 'x'}};function dst(){print(2);return o} ({[k]:dst().v=5,...o.r}={get x(){print(3)},y:7});print(o.v,o.r.y)", "1\n2\n3\n5 7\n"),
        ("let i=0; let o={[Symbol.iterator](){return this},next(){return {done:false,get value(){print('value');return 3}}},return(){print('close');return {}}};let [,x]=o;let []=o;print(x)", "value\nclose\nclose\n3\n"),
        ("let it={[Symbol.iterator](){return this},next(){return {value:undefined}},return(){print('close');throw 9}};function boom(){throw 7} try{let [x=boom()]=it}catch(e){print(e)}try{let [y]=it}catch(e){print(e)}","close\n7\nclose\n9\n"),
        ("try{let [a=b,b=3]=[]}catch(e){print(e.name)}try{let {}=null}catch(e){print(e.name)}try{let []={}}catch(e){print(e.name)}","ReferenceError\nTypeError\nTypeError\n"),
        ("let f;try{let [a=(f=()=>b),b=5]=[]}catch{}print(f());let {x=()=>1}={};print(x.name)","5\nx\n"),
        ("var s='';for (const [x] in {xy:5,ab:8})s+=x; print(s);var [g,h=g]=[6];print(g,h)", "xa\n6 6\n"),
        ("let out; function f({a=1},b=()=>a){var a=9;out=b}f({});print(out()); function g([a]){var a; return a} print(g([8]))","1\n8\n"),
    ]);
}

// §19.2.6 and Annex B.2.1. URI operations use scalar values, while
// escape and unescape preserve individual UTF-16 code units.
#[test]
fn uri_globals() {
    cases(&[
        ("let p=Object.getOwnPropertyDescriptor(globalThis,'encodeURI');print(p.value.name,p.value.length,p.enumerable,p.writable,p.configurable)", "encodeURI 1 false true true\n"),
        ("print(decodeURIComponent('%C2%A2'));for(let f of [()=>new encodeURI(),()=>decodeURI(Symbol()),()=>decodeURI('%F0%80%80%80'),()=>decodeURI('%C2%20')])try{f()}catch(e){print(e.name)}", "¢\nTypeError\nTypeError\nURIError\nURIError\n"),
        ("let s=';/?:@&=+$,#';print(encodeURI(s),encodeURIComponent(s),decodeURI('%2f%3F%23%25'),decodeURIComponent('%2f%3F%23%25'))",";/?:@&=+$,# %3B%2F%3F%3A%40%26%3D%2B%24%2C%23 %2f%3F%23% /?#%\n"),
        ("let s='€😀\\0';print(encodeURIComponent(s),decodeURI(encodeURI(s))===s,encodeURIComponent(\"!'()*~ -._\"))","%E2%82%AC%F0%9F%98%80%00 true !'()*~%20-._\n"),
        ("print(escape(' \\u00ff€😀\\ud800/@!'),unescape('%uD800').charCodeAt(0),unescape('%U0000 %u1 %zz %25u0031'))","%20%FF%u20AC%uD83D%uDE00%uD800/@%21 55296 %U0000 %u1 %zz %u0031\n"),
        ("let x={toString(){print('convert');return '%41'}};print(decodeURI(x),encodeURI(),decodeURI('\\ud800').charCodeAt(0))","convert\nA undefined 55296\n"),
        ("for(let s of ['%','%e','%2g','%80','%c0%80','%E0%80%80','%ED%A0%80','%F4%90%80%80','%C2a','%F0%A0%AE'])try{decodeURI(s)}catch(e){print(e instanceof URIError)}","true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n"),
        ("for(let s of ['\\ud800','\\udc00','\\ud800a'])try{encodeURIComponent(s)}catch(e){print(e.name)}", "URIError\nURIError\nURIError\n"),
    ]);
}

// §10.4.4. Mappings survive escaping arguments, closures and eval.
// Only successful property changes can sever a link.
#[test]
fn mapped_arguments() {
    cases(&[
        ("function f(a){eval('arguments[0]=8');return a}print(f(1))", "8\n"),
        ("function f(a){var x=1;return ()=>[x,arguments[0]]}print(f(2)())", "1,2\n"),
        ("function f(a){var x=1;eval('a=2');return arguments[0]}print(f(1))", "2\n"),
        ("function f(a){function x(){return arguments.length}return ()=>[x(),arguments[0]]}print(f(2)())", "0,2\n"),
        ("function f(a,b){a={v:7};b={v:8};return arguments}let r=f(0,0);delete r[1];let x={};print(r[0].v);Object.freeze(r);print(r[0].v)", "7\n7\n"),
        ("function f(a){function arguments(){return 9}print(eval('arguments()'))}f(1)", "9\n"),
        ("function f(a){let arguments=9;print(eval('arguments'))}f(1)", "9\n"),
        ("function f(a){function a(){return 9}print(arguments[0]())} f(1)", "9\n"),
        ("function f(a){var arguments;arguments[0]=9;print(a)}f(1)", "9\n"),
        ("function f(a){a=5;return ()=>arguments[0]}print(f(1)())", "5\n"),
        ("function f(a){for(var a of [7])print(arguments[0])} f(1)", "7\n"),
        ("function f(a){eval('var a=9');print(arguments[0])}f(1)", "9\n"),
        ("function f(a,b){a=4;arguments[1]=5;print(Array.from(arguments),a,b)} f(1,2,3)", "4,5,3 4 5\n"),
        ("function f(a,a){a=9;print(arguments[0],arguments[1]);arguments[0]=5;print(a)} f(1);f(1,2)", "1 undefined\n9\n1 9\n9\n"),
        ("function f(a,b){arguments[1]=7;b=8;print(arguments[1],arguments.length)}f(1)", "7 1\n"),
        ("function f(a){var r=arguments;arguments=0;a=4;return [r,()=>a,x=>a=x]} var t=f(1);print(t[0][0]);t[0][0]=3;print(t[1]());t[2]({v:7});print(t[0][0].v)", "4\n3\n7\n"),
        ("function f(a){eval('a=7');print(arguments[0]);eval('arguments[0]=8');print(a);return ()=>arguments[0]} print(f(1)())", "7\n8\n8\n"),
        ("function f(a){a=8;var d=Object.getOwnPropertyDescriptor(arguments,0);print(d.value,d.writable,d.configurable,d.enumerable); Object.defineProperty(arguments,0,{value:7,enumerable:false});print(a);a=2;print(Object.getOwnPropertyDescriptors(arguments)[0].value)} f(1)", "8 true true true\n7\n2\n"),
        ("function f(a){a=5;Object.defineProperty(arguments,'0',{writable:false});a=6;print(arguments[0]);Object.defineProperty(arguments,0,{writable:true,value:7});print(a)} f(1)", "5\n6\n"),
        ("function f(a){Object.defineProperty(arguments,0,{writable:false,value:9});print(a);a=8;print(arguments[0])}f(1)", "9\n9\n"),
        ("function f(a){Object.defineProperty(arguments,0,{get(){return 3},set(v){print(v)}});arguments[0]=7;print(a);a=4;print(arguments[0])} f(1)", "7\n1\n3\n"),
        ("function f(a){delete arguments[0];a=7;print(arguments[0]);arguments[0]=8;print(a)} f(1)", "undefined\n7\n"),
        ("function f(a){Object.seal(arguments);print(delete arguments[0]);try{Object.defineProperty(arguments,0,{get(){}})}catch(e){print(e.name)}a=4;print(arguments[0]);Object.freeze(arguments);a=6;print(arguments[0])}f(1)", "false\nTypeError\n4\n4\n"),
        ("function f(a){'use strict';a=4;print(arguments[0])} function g(a,...r){a=5;print(arguments[0])} f(1);g(2)", "1\n2\n"),
        ("function f(a){var x=Object.create(arguments);x[0]=7;print(a,arguments[0],x[0]);delete x[0];a=9;print(x[0])}f(1)", "1 1 7\n9\n"),
    ]);
}
/// §12.7 and §22.1.3. Unicode identifiers preserve their spelling and
/// String methods interpret scalar runs separated by lone surrogates.
#[test]
fn unicode_string_methods() {
    cases(&[
        (
            r"print('\u0345Σ'.toLowerCase() === '\u0345σ', 'ΑΣ\u0345'.toLowerCase() === 'ας\u0345')",
            "true true\n",
        ),
        (
            r"var 𐐀 = 3, é = 1, e\u0301 = 2; print(\u{10400}, é, é)",
            "3 1 2\n",
        ),
        (
            "print('Straße ﬃ 𐐨'.toUpperCase(), 'İ 𐐀'.toLowerCase())",
            "STRASSE FFI 𐐀 i\u{307} 𐐨\n",
        ),
        (
            r"print('ΟΣ Σ ΑΣΣ Α\u0301Σ. ΑΣ\u0301Β'.toLowerCase())",
            "ος σ ασς α\u{301}ς. ασ\u{301}β\n",
        ),
        (
            r"print('I'.toLocaleLowerCase('tr'), 'i'.toLocaleUpperCase('tr'))",
            "i I\n",
        ),
        (
            r"print('Σ\uD800Σ'.toLowerCase() === 'σ\uD800σ', '\uDC00ß'.toUpperCase() === '\uDC00SS')",
            "true true\n",
        ),
        (
            r"print('a\u030A'.normalize(), 'å'.normalize('NFD'), 'ﬁ'.normalize('NFKC'), '㍍'.normalize('NFKD'))",
            "å a\u{30A} fi メートル\n",
        ),
        (
            r"print('\u1100\u1161\u11a8'.normalize(), '각'.normalize('NFD').length, '\uFDFA'.normalize('NFKD').length)",
            "각 3 18\n",
        ),
        (
            r"print('A\uD800\u030A\uDC00e\u0301'.normalize() === 'A\uD800\u030A\uDC00é')",
            "true\n",
        ),
        (
            r"var marks = '\u0315'.repeat(300); print(('A' + marks + '\u030A').normalize() === 'Å' + marks)",
            "true\n",
        ),
        (
            r"print(String.prototype.normalize.call({toString(){print(1); return 'ﬁ'}}, {toString(){print(2); return 'NFKC'}}))",
            "1\n2\nfi\n",
        ),
    ]);
    throws(&[
        (
            "'a'.normalize('nfc')",
            "RangeError: Invalid normalization form",
        ),
        (
            "String.prototype.toUpperCase.call(null)",
            "TypeError: String method requires a receiver",
        ),
    ]);
}

// §22.2.3, §22.2.6, §22.2.7 and the corresponding String symbol hooks.
#[test]
fn regexp_objects_and_string_dispatch() {
    cases(&[
        (
            r"function f(){return /a/ydg;} var a=f();print(a!==f(),a.flags,a.source,RegExp(a)===a,new RegExp(a)!==a,Object.prototype.toString.call(a));",
            "true dgy a true true [object RegExp]\n",
        ),
        (
            r"var r=/(?<word>[a-z]+)(\d)?/igd, m=r.exec('~Uk!');print(m,m.index,m.input,m.groups.word,m.indices.groups.word===m.indices[1],m.indices[1],m.indices[2],r.lastIndex,r.test('~Uk!'),r.lastIndex);",
            "Uk,Uk, 1 ~Uk! Uk true 1,3 undefined 3 false 0\n",
        ),
        (
            r"var r=/a/y;r.lastIndex=1;print('ba'.search(r),r.lastIndex,r.test('ba'),r.lastIndex);",
            "-1 1 true 2\n",
        ),
        (
            r"print('abcd'.match(/(?<=[a-b])./g),'a😀'.match(/(?:)/gu).length, 'abc'.search('b'), 'ABC'.match('A.'));",
            "b,c 3 1 AB\n",
        ),
        (
            r"var r=/./gu;r.lastIndex=1;var it='a😀b'.matchAll(r);print(it.next().value[0],it.next().value[0],it.next().done,r.lastIndex,Object.prototype.toString.call(it));",
            "😀 b true 1 [object RegExp String Iterator]\n",
        ),
        (
            r"print('a,b;c'.split(/([,;])/),'😀b'.split(/(?:)/u),'abc'.split(/x*/,2));",
            "a,,,b,;,c 😀,b a,b\n",
        ),
        (
            r"print('ab!c'.replace(/(?<first>\w)(\w)?/g,'($2$<first>.$01)'),'ca!'.replace(/(a)/,(m,a,i,s)=>s+i+a));",
            "(ba.a)!(c.c) cca!1a!\n",
        ),
        (
            r"print(RegExp.escape('ab 😀+\n-'),new RegExp('a/b\n').source,RegExp.prototype.source);",
            "\\x61b\\x20😀\\+\\n\\x2d a\\/b\\n (?:)\n",
        ),
        (
            r"var r=/a/g;r.compile('(x)','ig'); print(r.test('X'),r.lastIndex,r.source);",
            "true 1 (x)\n",
        ),
        (
            r"print('a'.match({[Symbol.match](s){return s+s}}), RegExp.prototype.test.call({exec(){return {}}},'x'));",
            "aa true\n",
        ),
        (
            r"var r=/x/g;var log='';r.exec=function(){log+='e';return log.length>2?null:{0:'x',index:log.length-1,length:1}};print('xx'.replace(r,()=>{log+='r';return 'z'}),log);",
            "zz eeerr\n",
        ),
    ]);
    throws(&[
        ("new RegExp('(')", "SyntaxError: Invalid regular expression"),
        (
            "new RegExp('', 'uv')",
            "SyntaxError: Invalid regular expression flags",
        ),
        (
            "'x'.matchAll(/x/)",
            "TypeError: matchAll requires a global pattern",
        ),
    ]);
}

#[test]
fn regexp_hooks_skip_primitives() {
    cases(&[(
        r"for (var key of [Symbol.match,Symbol.matchAll,Symbol.replace,Symbol.search,Symbol.split]) {
            Object.defineProperty(Number.prototype,key,{get(){throw 'unexpected'}});
        }
        print('a1b'.match(1),'a1b'.matchAll(1).next().value[0],'a1b'.search(1),
            'a1b'.replace(1,''),'a1b'.replaceAll(1,'x'),'a1b'.split(1))",
        "1 1 1 ab axb a,b\n",
    )]);
}

#[test]
fn regexp_utf16_dynamic_sources_and_limits() {
    let result = run("/^(a+)+$/.test('aaaaaaaaaaaaaaaaaaaaaaaa!')");
    assert_eq!(result.outcome, Outcome::Threw);
    assert_eq!(
        result.result,
        "RangeError: Regular expression limit exceeded"
    );
    cases(&[
        (
            r"var r=eval('/β\ud800\ufffd/u');print(r.source.charCodeAt(1),r.test('β\ud800\ufffd'),r.test('β\ufffd\ufffd'))",
            "55296 true false\n",
        ),
        (
            r"print(Function('return /\udc00/.source.charCodeAt(0)')()); try{eval('/[\udc00-\ud800]/')}catch(e){print(e.name)}",
            "56320\nSyntaxError\n",
        ),
    ]);
    throws(&[(
        "new RegExp('a'.repeat(65537))",
        "RangeError: Regular expression limit exceeded",
    )]);
}

#[test]
fn legacy_html_strings() {
    cases(&[
        (
            r#"try{'x'.link(Symbol())}catch(e){print(e.name)}print('x'.bold(Symbol()));
          try{String.prototype.link.call({toString(){throw 9}}, {toString(){print('arg')}})}catch(e){print(e)}"#,
            "TypeError\n<b>x</b>\n9\n",
        ),
        (
            r#"print('<b>&'.link('a"&"b'));print('x'.anchor());print('y'.fixed())"#,
            "<a href=\"a&quot;&&quot;b\"><b>&</a>\n<a name=\"undefined\">x</a>\n<tt>y</tt>\n",
        ),
        (
            r#"let arg={toString(){print('arg');return 4}};let s={toString(){print('receiver');return 'x'}};print(String.prototype.fontsize.call(s,arg));print('y'.bold(arg));try{String.prototype.link.call(null,arg)}catch(e){print(e.name)}"#,
            "receiver\narg\n<font size=\"4\">x</font>\n<b>y</b>\nTypeError\n",
        ),
        (
            r#"print('\uD800'.fontcolor('\uDC00')==='<font color="\uDC00">\uD800</font>')"#,
            "true\n",
        ),
    ]);
}

#[test]
fn annex_b_statements() {
    cases(&[
        (
            "if (false) function f(){return 1} else function f(){return 2} print(f())",
            "2\n",
        ),
        ("let f = 5; if (true) function f(){} print(f)", "5\n"),
        ("print(g());a:b:function g(){return 'g'}", "g\n"),
        ("{a:b:function f(){}} print(typeof f)", "undefined\n"),
        ("switch(0){case 0: l:function f(){}} print(typeof f)", "undefined\n"),
        (
            "var get=()=>f; {l:function f(){} print(get());function f(){}} print(typeof f)",
            "undefined\nfunction\n",
        ),
        (
            "switch(0){case 0:function f(){return 1} break; default:function f(){return 2}} print(f())",
            "2\n",
        ),
        ("{function f(){} f = 42; function f(){}} print(f)", "42\n"),
        (
            "{print(f());function f(){return 1} {function f(){return 3}} function f(){return 2}} print(f())",
            "2\n2\n",
        ),
        ("function f(x){try{throw 4}catch(x){var x=9;print(x)}print(x)} f(5)", "9\n5\n"),
        ("for(var k=(print(1),7) in (print(k),{x:1})){print(k)}print(k)", "1\n7\nx\nx\n"),
        ("for(var [letter] in {xyz:1})print(letter)", "x\n"),
        ("for(var k=3 in null);print(k)", "3\n"),
    ]);
}

#[test]
fn with_statements() {
    cases(&[
        ("var f=1;with({}){{function f(){return 3}}}print(typeof f, f())","function 3\n"),
        (r#"let o={f:2};with(o){eval("var f;{function f(){return 3}}")} print(o.f, f())"#,"2 3\n"),
        (r#"'use strict'; let calls=0;
           Object.setPrototypeOf(globalThis,new Proxy({},{
             has(t,k){return k==='missing' && ++calls>1}, get(){return 4}
           }));try{missing++}catch(e){print(e.name,calls)}"#,"ReferenceError 1\n"),
        (
            r#"let o={x:42,f(){return this.x}};
            with(o) {
                print(eval("var f; f()"));
                print(eval("function f(){return 0}; f?.()"));
                print(eval("var f;function g(){return f``} g()"));
            }"#,
            "42\n42\n42\n",
        ),
        (
            r#"let o={x:1};with(o){try{(function(){'use strict';x=(delete o.x,5)})()}catch(e){print(e.name)}}print(o.x)"#,
            "ReferenceError\nundefined\n",
        ),
        (
            r#"let queries=0,o=new Proxy({x:3},{has(t,k){queries++;return k in t}});with(o){x++}print(o.x,queries)"#,
            "4 3\n",
        ),
        (
            "let x=1,o={x:2};with(o){x+=3; print(x);let y=9;print(y)}print(x,o.x)",
            "5\n9\n1 5\n",
        ),
        (
            "let x=0,f;with({x:7}){f=()=>x}print(f(),x)",
            "7 0\n",
        ),
        (
            "let x=8;with({x:1,[Symbol.unscopables]:{x:true}}){x++}print(x)",
            "9\n",
        ),
        (
            "let o={x:4,method(){return this.x}};with(o){print(method(),(method)(),method?.(),eval('method()'))}",
            "4 4 4 4\n",
        ),
        (
            "let x=0,o={x:4};with(o){x=(delete o.x,11)}print(x,o.x);with(o){print(delete x,typeof x)}",
            "0 11\ntrue number\n",
        ),
        (
            "let x=5;for(let i=0;i<2;i++){with({x:1}){if(i)break;continue}}print(x);try{with(null){}}catch(e){print(e.name)}",
            "5\nTypeError\n",
        ),
        (
            "let x=5;with({x:2}){try{throw x}catch(y){print(y)}finally{print(x)}}print(x)",
            "2\n2\n5\n",
        ),
        (
            "let count=0,o={x:3,get [Symbol.unscopables](){count++;return null}};with(o){x++;x*=2}print(o.x,count)",
            "8 2\n",
        ),
        (
            "let f;with({x:3}){f=function(){'use strict';return x}}print(f())",
            "3\n",
        ),
        (
            "function* g(){with({x:4}){yield x;yield ++x}}print(...g())",
            "4 5\n",
        ),
    ]);
}

#[test]
fn weak_reference_turns() {
    for stress in [false, true] {
        let (_, mut e) = engine(Opts {
            stress,
            verify: true,
            ..Opts::default()
        });
        let mut h = TestHost::default();
        let mut out = e
            .run_script(
                &mut h,
                br#"
            let w=new WeakRef({n:4}), s=new WeakRef(Symbol('s'));
            Promise.resolve().then(()=>print(w.deref().n, s.deref().description));
        "#,
                1,
            )
            .unwrap();
        let mut paused = false;
        while out == Outcome::Suspended {
            paused = true;
            e.heap.collect().unwrap();
            out = e.resume(&mut h, 7).unwrap();
        }
        assert!(paused);
        assert_eq!(out, Outcome::Normal);
        assert_eq!(h.out, "4 s\n");
        e.heap.collect().unwrap();
        assert_eq!(
            e.run_script(&mut h, b"print(w.deref(),s.deref())", 5000)
                .unwrap(),
            Outcome::Normal
        );
        assert_eq!(h.out, "4 s\nundefined undefined\n");
    }
}

#[test]
fn empty_cleanup_after_unregister() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(
            &mut h,
            br#"
        let t={}, r=new FinalizationRegistry(print);
        r.register({},'gone',t);
    "#,
            10000
        )
        .unwrap(),
        Outcome::Normal
    );
    e.heap.collect().unwrap();
    assert!(e.cleanup_pending());
    assert_eq!(
        e.run_script(&mut h, b"if(!r.unregister(t))throw 1", 10000)
            .unwrap(),
        Outcome::Normal
    );
    assert!(e.cleanup_pending());
    assert_eq!(e.run_cleanup(&mut h, 1000).unwrap(), None);
    assert!(!e.cleanup_pending());
    assert!(h.out.is_empty());
}

#[test]
fn weak_registry_cleanup_tasks() {
    for stress in [false, true] {
        let (_, mut e) = engine(Opts {
            stress,
            verify: true,
            ..Opts::default()
        });
        let mut h = TestHost::default();
        let out = e
            .run_script(
                &mut h,
                br#"
            let t=Symbol(), live={}, calls=0;
            let registry=new FinalizationRegistry(v=>{
                calls+=v.n;
                Promise.resolve().then(()=>print('job'));
                if(v.fail)throw 'error';
            });
            registry.register(live,{n:2});
            registry.register({},{n:3,fail:true});
            registry.register(Symbol(),{n:7},t);
            registry.register({},{n:11},t);
            let native=new FinalizationRegistry(print);
            native.register({},'native');
        "#,
                50000,
            )
            .unwrap();
        assert_eq!(out, Outcome::Normal);
        e.heap.collect().unwrap();
        assert!(h.out.is_empty());
        assert!(e.cleanup_pending());
        assert_eq!(
            e.run_script(
                &mut h,
                b"print(registry.unregister(t),registry.unregister(t))",
                10000
            )
            .unwrap(),
            Outcome::Normal
        );
        assert_eq!(h.out, "true false\n");
        h.cancel = true;
        assert_eq!(
            e.run_cleanup(&mut h, 1000),
            Err(crate::Termination::Cancelled)
        );
        h.cancel = false;
        let mut thrown = 0;
        let mut normal = 0;
        while let Some(mut result) = e.run_cleanup(&mut h, 1).unwrap() {
            while result == Outcome::Suspended {
                assert!(!e.cleanup_pending());
                e.heap.collect().unwrap();
                result = e.resume(&mut h, 5).unwrap();
            }
            if result == Outcome::Threw {
                thrown += 1
            } else {
                normal += 1
            }
        }
        assert_eq!((thrown, normal), (1, 1));
        assert!(!e.cleanup_pending());
        assert!(
            h.out.contains("native\n") && h.out.contains("job\n"),
            "{}",
            h.out
        );
        assert_eq!(
            e.run_script(&mut h, b"live=null", 5000).unwrap(),
            Outcome::Normal
        );
        e.heap.collect().unwrap();
        assert_eq!(e.run_cleanup(&mut h, 5000).unwrap(), Some(Outcome::Normal));
        assert_eq!(e.run_cleanup(&mut h, 5000).unwrap(), None);
        assert_eq!(
            e.run_script(&mut h, b"print(calls)", 5000).unwrap(),
            Outcome::Normal
        );
        assert!(h.out.ends_with("job\n5\n"));
    }
}

#[test]
fn chained_references() {
    cases(&[
        (
            "let o={n:2,f(){return this.n}};print((o?.f)(),(o?.['f'])?.(), (o?.f)``)",
            "2 2 2\n",
        ),
        (
            "let x=null,n=0;print((x?.[n++])?.(n++),n);try{(x?.a.b)(n++)}catch(e){print(e.name,n)}",
            "undefined 0\nTypeError 1\n",
        ),
        (
            "class C{#f(){return this.n} n=4; test(o){return (o?.#f)?.()}} let c=new C;print(c.test(c),c.test(null))",
            "4 undefined\n",
        ),
        (
            "let o={n:3, f(){return this.n}};print((o?.f.bind(o))(),((o?.f))?.(), (o?.f)?.call(o))",
            "3 3 3\n",
        ),
        (
            "let o={n:1,a:{n:2,f(){return this.n}}};print((o?.a.f)(),(o?.a?.f)())",
            "2 2\n",
        ),
        (
            "let p=Proxy.revocable(function(){},{get(){p.revoke()}});try{new p.proxy()}catch(e){print(e.name)}",
            "TypeError\n",
        ),
        (
            "let p=Proxy.revocable(function(){},{get(){p.revoke();return {x:3}}}); print(new p.proxy().x)",
            "3\n",
        ),
        (
            r#"let p=Proxy.revocable(function(){},{}), b=p.proxy.bind(null);
              let outer=new Proxy(b,{get(){p.revoke()}});
              try {Reflect.construct(function(){},[],outer)} catch(e){print(e.name)}"#,
            "TypeError\n",
        ),
        (
            "let x=Array.prototype[Symbol.unscopables];print(x.toSorted, x.with)",
            "true undefined\n",
        ),
    ]);
}

#[test]
/// ECMA-262 sec-error.iserror and sec-suppressederror-constructor.
fn error_brand_and_suppressed() {
    super::run::cases(&[
        ("let e=Error('x'),p=Proxy.revocable(e,{});p.revoke();print(Error.isError(e),Error.isError(TypeError()),Error.isError(Object.create(e)),Error.isError(p.proxy),Error.isError(null)); Object.setPrototypeOf(e,null);print(Error.isError(e))",
         "true true false false false\ntrue\n"),
        ("let e=SuppressedError(1,2,'boom',{get cause(){throw 7}}); print(Error.isError(e),e+'' ,e.error,e.suppressed,'cause' in e,Object.keys(e).length);print(Object.getOwnPropertyNames(e));print(Object.getPrototypeOf(SuppressedError)===Error,new SuppressedError() instanceof Error)",
         "true SuppressedError: boom 1 2 false 0\nmessage,error,suppressed\ntrue true\n"),
    ]);
}

/// Moves within an array: `shift`, `unshift`, `splice` and `copyWithin`
/// give a dense one what they give one whose elements are ordinary
/// properties, and holes, prototypes with indices, fixed lengths and
/// non-extensible arrays what the object's own steps do.
#[test]
fn dense_moves_match_the_objects_steps() {
    cases(&[
        (
            "function sparse(a) { Object.defineProperty(a, 0, {value: a[0], writable: true, enumerable: false, configurable: true}); return a }
             var n = 0;
             for (var op of [a => a.shift(), a => a.unshift(7), a => a.unshift(7, 8, 9, 10, 11, 12), a => a.splice(1, 2), a => a.splice(2, 1, 'x', 'y', 'z'),
                             a => a.splice(0, 1, 'x'), a => a.splice(-1), a => a.splice(5, 0, 1), a => a.copyWithin(1, 0), a => a.copyWithin(0, 2), a => a.copyWithin(3, 1, 3)]) {
               var a = [1, 2, 3, 4, 5], b = sparse([1, 2, 3, 4, 5]);
               var r = String(op(a)), s = String(op(b));
               if (r !== s || a.join() !== b.join() || a.length !== b.length) print(op, r, s, a, b);
               n++;
             }
             print(n)",
            "11\n",
        ),
        (
            "Array.prototype[1] = 'p'; var a = [0, , 2]; print(a.shift(), a, a.hasOwnProperty(0)); delete Array.prototype[1]; a = [0, , 2]; a.shift(); print(a.hasOwnProperty(0))",
            "0 p,2 true\nfalse\n",
        ),
        (
            "var log = ''; Object.defineProperty(Object.prototype, 3, {set(v) { log += v }, configurable: true}); var a = [1, 2, 3]; a.unshift(0); print(log, a.length, 3 in a, a.hasOwnProperty(3)); delete Object.prototype[3]",
            "3 4 true false\n",
        ),
        (
            "function t(f) { try { f(); print('ok') } catch (e) { print(e.name) } }
             var a = [1, 2, 3]; Object.defineProperty(a, 'length', {writable: false}); t(() => a.shift()); print(a);
             a = Object.freeze([1, 2, 3]); t(() => a.shift()); print(a);
             a = Object.seal([1, 2, 3]); t(() => a.shift()); print(a);
             a = Object.preventExtensions([1, 2, 3]); t(() => a.shift()); print(a); t(() => a.unshift(9)); print(a)",
            "TypeError\n2,3,\nTypeError\n1,2,3\nTypeError\n2,3,3\nok\n2,3\nTypeError\n2,3\n",
        ),
        (
            "var log = []; var p = new Proxy([1, 2, 3], {set(t, k, v) { log.push(k); t[k] = v; return true }}); p.shift(); print(log)",
            "0,1,length\n",
        ),
        (
            "class A extends Array {} var a = A.from([1, 2, 3]); a.shift(); a.unshift(8, 9); print(a, a instanceof A)",
            "8,9,2,3 true\n",
        ),
    ]);
}

/// Emptying a dense queue costs a sixteenth of an element's step for each
/// element moved, not two.
#[test]
fn shifting_a_dense_array_moves_its_storage() {
    let spent = |n: usize| {
        let (_b, mut e) = engine(Opts::default());
        let mut host = TestHost::default();
        let make = format!("var a = new Array({n}).fill(1), s = 0");
        assert_eq!(
            e.run_script(&mut host, make.as_bytes(), u64::MAX / 4),
            Ok(Outcome::Normal)
        );
        let before = i64::MAX / 4;
        let drain = b"while (a.length) s += a.shift(); s";
        assert_eq!(
            e.run_script(&mut host, drain, before as u64),
            Ok(Outcome::Normal)
        );
        assert_eq!(super::run::display(&e, e.result().unwrap()), n.to_string());
        usize::try_from(before - e.fuel_left()).unwrap()
    };
    let costs = [250, 500, 1000, 2000].map(|n| (n, spent(n)));
    println!("shifted: {costs:?} fuel");
    for (n, spent) in costs {
        assert!(spent < n * n / 32 + 64 * n, "{n}: {spent}");
    }
}
