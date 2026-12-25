//! The interpreter's bounds and its differentials (td-js/DESIGN.md,
//! "Bounded work", "Suspension", "Testing"): fuel slices resumed where
//! they ended, the deadline and the cancel flag, `MAX_FRAMES` and
//! `MAX_NATIVE_DEPTH`, collection at every safepoint with verification,
//! seeded random programs run every way with one result, budget
//! stepping, and the validator refusing corrupted bytecode.

use super::run::{display, engine, options, run, run_opts, Opts, TestHost};
use crate::bytecode::{operand, Op, Operand, REG_CALLEE, REG_NEW_TARGET, REG_THIS};
use crate::compile::Program;
use crate::validate::{validate_program, Invalid};
use crate::{Engine, Outcome, Termination};
use td_alloc::Budget;

const ALL_FUEL: u64 = u64::MAX / 4;

/// Runs `src` in slices of `slice` fuel, resuming until it ends.
/// The last tuple field counts suspensions, excluding the final slice.
fn sliced(src: &str, slice: u64, o: Opts) -> (String, Outcome, String, usize) {
    let (_b, mut e) = engine(o);
    let mut host = TestHost::default();
    let mut outcome = e.run_script(&mut host, src.as_bytes(), slice).unwrap();
    let mut suspensions = 0;
    while outcome == Outcome::Suspended {
        suspensions += 1;
        assert!(suspensions < 10_000_000, "never ends");
        outcome = e.resume(&mut host, slice).unwrap();
    }
    let result = display(&e, e.result().unwrap());
    (host.out, outcome, result, suspensions)
}

#[test]
fn resumed_await_runs_in_slices_before_the_next_job() {
    let src = "
        (async () => {
            await 0;
            let i = 0;
            while (i < 100) i++;
            print(i);
            await 1;
            print(3);
        })();
        Promise.resolve().then(() => print(2));
        throw 'script';
    ";
    let (out, status, result, suspensions) = sliced(src, 1, Opts::default());
    assert!(suspensions >= 100);
    assert_eq!(out, "100\n2\n3\n");
    assert_eq!(status, Outcome::Threw);
    assert_eq!(result, "script");
}

const PROGRAM: &str = "
    function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
    var s = '';
    for (var i = 0; i < 12; i++) { s += fib(i) + ','; }
    print(s);
    var o = {n: 0, get twice() { return this.n * 2 }};
    for (let j = 0; j < 50; j++) { o.n += j; }
    print(o.twice);
    try { (function deep(k) { if (k == 0) throw 'bottom'; deep(k - 1); })(40); } catch (e) { print(e); }
    var fs = []; for (let k = 0; k < 5; k++) fs[k] = () => k * k;
    print(fs[4](), [1, 2, 3] + '');
    'done'
";

/// "Suspension" applies even with no calls or branches. The accessor
/// runs below a native frame and its increment happens exactly once.
#[test]
fn straight_line_suspension() {
    for src in [
        "let x=0; x++; x++; x++; x++; x++; x++; x++; x++; x",
        "let n=0, o={get x(){n++;return n}}; o.x+o.x+o.x; n+o.x+1",
        "let n=0; try{ n++; throw {v:3} }catch(x){ n+=x.v }finally{n+=4} n",
    ] {
        let (out, outcome, result, stops) = sliced(
            src,
            1,
            Opts {
                verify: true,
                stress: true,
                ..Opts::default()
            },
        );
        assert!(stops > 8, "{src} suspended only {stops} times");
        assert_eq!(outcome, Outcome::Normal);
        assert_eq!(out, "");
        assert_eq!(result, "8");
    }
}

/// An overlong native callback completes before suspension, even
/// when its call was the last expression and only the return remains.
#[test]
fn exhausted_callback_yields_before_script_completion() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost::default();
    let src = b"[42].forEach(x=>{for(let i=0;i<1000;i++){} print(x)})";
    assert_eq!(e.run_script(&mut h, src, 500), Ok(Outcome::Suspended));
    assert_eq!(h.out, "42\n");
    assert_eq!(e.resume(&mut h, 100), Ok(Outcome::Normal));
    assert_eq!(h.out, "42\n");
}

/// A host stop on the first slice or between tiny slices takes
/// effect before more script or pending jobs run.
#[test]
fn short_slice_entry_checks_host() {
    for cancel in [true, false] {
        for suspend in [
            None,
            Some("while(true){}"),
            Some("(async()=>{await 0;for(let i=0;i<2000;i++){} print(0)})()"),
        ] {
            let (_, mut e) = engine(Opts::default());
            let mut h = TestHost::default();
            if let Some(source) = suspend {
                assert_eq!(
                    e.run_script(&mut h, source.as_bytes(), 100),
                    Ok(Outcome::Suspended)
                );
            }
            let cause = if cancel {
                h.cancel = true;
                Termination::Cancelled
            } else {
                h.deadline = Some(h.clock + 1);
                Termination::Deadline
            };
            let out = if suspend.is_some() {
                e.resume(&mut h, 1)
            } else {
                e.run_script(&mut h, b"print('unexpected')", 100)
            };
            assert_eq!(out, Err(cause));
            assert!(!e.suspended());
            h.cancel = false;
            h.deadline = None;
            assert_eq!(e.run_script(&mut h, b"print(42)", 100), Ok(Outcome::Normal));
            assert_eq!(h.out, "42\n");
        }
    }
}

/// "Suspension" resumes the task where it stopped, whatever the
/// slice's size, to the same end.
#[test]
fn fuel_slices_resume_to_the_same_result() {
    let whole = run(PROGRAM);
    assert_eq!(whole.outcome, Outcome::Normal, "{}", whole.result);
    for slice in [1, 2, 3, 7, 16, 100, 1000, 12345] {
        let (out, outcome, result, suspensions) = sliced(PROGRAM, slice, Opts::default());
        assert_eq!(
            (out.as_str(), outcome, result.as_str()),
            (whole.out.as_str(), whole.outcome, whole.result.as_str()),
            "slice {slice}"
        );
        if slice < 1000 {
            assert!(suspensions > 10, "slice {slice}: {suspensions}");
        }
    }
}

/// A loop with no call suspends as soon as fuel runs out. The
/// statements before it ran once, not again on resumption.
#[test]
fn loop_resumes_without_repeating_side_effects() {
    let (_b, mut e) = engine(Opts::default());
    let mut host = TestHost::default();
    let src = "print('once'); var n = 0; while (true) { n++; }";
    assert_eq!(
        e.run_script(&mut host, src.as_bytes(), 50).unwrap(),
        Outcome::Suspended
    );
    for _ in 0..20 {
        assert_eq!(e.resume(&mut host, 50).unwrap(), Outcome::Suspended);
    }
    assert_eq!(host.out, "once\n");
    assert!(e.suspended());
    // A task is running: another script is refused until it ends.
    assert!(e.run_script(&mut host, b"1", 10).is_err());
}

/// Calls weigh more than plain instructions: the same iterations with a
/// call each take more slices.
#[test]
fn calls_weigh_more() {
    let plain = sliced(
        "for (var i = 0; i < 2000; i++) { i + 1 }",
        500,
        Opts::default(),
    )
    .3;
    let calls = sliced(
        "function g() {} for (var i = 0; i < 2000; i++) { g() }",
        500,
        Opts::default(),
    )
    .3;
    assert!(calls * 2 > plain * 3, "plain {plain}, calls {calls}");
}

/// "Bounded work": past the deadline the task ends at once, uncatchably,
/// and the engine runs the next script.
#[test]
fn deadline_ends_the_task() {
    let (_b, mut e) = engine(Opts::default());
    let mut host = TestHost {
        deadline: Some(4),
        ..TestHost::default()
    };
    let src = "try { for (;;) {} } catch (e) { print('caught') } finally { print('finally') }";
    assert_eq!(
        e.run_script(&mut host, src.as_bytes(), ALL_FUEL),
        Err(Termination::Deadline)
    );
    assert_eq!(host.out, "");
    host.deadline = None;
    assert_eq!(
        e.run_script(&mut host, b"print('next'); 1 + 1", ALL_FUEL),
        Ok(Outcome::Normal)
    );
    assert_eq!(host.out, "next\n");
    assert_eq!(display(&e, e.result().unwrap()), "2");
}

/// A cancel the host sets ends the task at the next check, even inside a
/// built-in's callback.
#[test]
fn cancel_ends_the_task() {
    let (_b, mut e) = engine(Opts::default());
    let mut host = TestHost {
        cancel_after_lines: Some(3),
        ..TestHost::default()
    };
    let src = "var o = {toString() { for (;;) {} }}; print(1); print(2); print(3); print('' + o);";
    assert_eq!(
        e.run_script(&mut host, src.as_bytes(), ALL_FUEL),
        Err(Termination::Cancelled)
    );
    assert_eq!(host.out, "1\n2\n3\n");
}

/// `MAX_FRAMES`: past it a call throws RangeError, which script catches;
/// short of it a deep recursion completes, on a small Rust stack, since
/// a JavaScript call is no Rust call.
#[test]
fn recursion_limit() {
    let r = run("function f(n) { return f(n + 1) } f(0)");
    assert_eq!(
        (r.outcome, r.result.as_str()),
        (Outcome::Threw, "RangeError: too much recursion")
    );
    let r = run("function f(n) { return f(n + 1) } try { f(0) } catch (e) { e.message }");
    assert_eq!(r.result, "too much recursion");
    let deep = std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(|| {
            let r = run("function d(n) { return n == 0 ? 0 : 1 + d(n - 1) } d(9990)");
            (r.outcome, r.result)
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(deep, (Outcome::Normal, "9990".to_string()));
}

/// `MAX_NATIVE_DEPTH`: an accessor reading itself re-enters the
/// interpreter at most so deep, then RangeError.
#[test]
fn native_depth_limit() {
    let r = run("var o = { get x() { return this.x } }; o.x");
    assert_eq!(
        (r.outcome, r.result.as_str()),
        (Outcome::Threw, "RangeError: too much recursion")
    );
    let r = run("var n = 0; var o = { valueOf() { n++; return +p } }; var p = { valueOf() { return +o } }; try { +o } catch (e) { n }");
    assert_eq!(r.outcome, Outcome::Normal);
    assert!(r.result.parse::<u32>().unwrap() <= crate::MAX_NATIVE_DEPTH);
}

const STRESS: Opts = Opts {
    stress: true,
    verify: true,
    fuel: ALL_FUEL,
    budget: 256 << 20,
};

/// "Collection": with a collection at every safepoint and the heap
/// verified after each, programs give what they give without.
#[test]
fn gc_stress_programs() {
    let programs = [
        PROGRAM,
        "var s = ''; for (var i = 0; i < 300; i++) { s = s + i; } print(s.length, s[100]);",
        "var a = []; for (var i = 0; i < 200; i++) a[i] = {v: i, s: 'x' + i}; var t = 0; for (var k in a) t += a[k].v; print(t, a[199].s);",
        "function mk(n) { let c = n; return { inc() { return ++c }, get v() { return c } } } var m = mk(5); m.inc(); m.inc(); print(m.v);",
        "var r = []; for (let i = 0; i < 20; i++) { try { if (i % 3) throw {i: i}; r[r.length] = i } catch (e) { r[r.length] = -e.i } finally { r[r.length] = 'f' } } print(r);",
        "var o = {}; for (var i = 0; i < 300; i++) o['k' + i] = i; for (var i = 0; i < 300; i += 2) delete o['k' + i]; var n = 0; for (var k in o) n++; print(n, o.k299);",
        "var x = {valueOf() { return 'v' + 1 }, toString() { return 't' }}; print(x + 1, `${x}`, x == 'v1');",
        "print(typeof undeclared, (function() { return arguments.length })(1, 2, 3));",
        "var o = { get [3 + 4]() { return 1 }, set [40 + 2](v) { this.s = v } }; o[42] = 5; print(o[7], o.s);",
    ];
    for src in programs {
        let normal = run(src);
        let stressed = run_opts(src, STRESS);
        assert_eq!(
            (stressed.out, stressed.outcome, stressed.result),
            (normal.out, normal.outcome, normal.result),
            "{src}"
        );
    }
}

/// "Strings": concatenation builds ropes, flattened when read, a long
/// one included.
#[test]
fn ropes() {
    let r = run("var s = ''; for (var i = 0; i < 20000; i++) s += 'ab'; print(s.length, s[39999], s[0] + s[1]); s === 'ab'.length + ''");
    assert_eq!(r.out, "40000 b ab\n");
    let r = run("var a = 'x'; for (var i = 0; i < 25; i++) a = a + a; a.length");
    assert_eq!(r.result, "33554432");
    let r = run("var a = 'x'; for (var i = 0; i < 27; i++) a = a + a; a.length");
    assert_eq!(r.result, "RangeError: Invalid string length");
    let r = run("var p = 'pre'; var s = p; for (var i = 0; i < 100; i++) s = s + i; var t = p; for (var i = 0; i < 100; i++) t += i; s === t");
    assert_eq!(r.result, "true");
}

// Seeded random programs of the subset.

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const LITERALS: &[&str] = &[
    "0",
    "-0",
    "1",
    "-1",
    "2",
    "7",
    "2147483647",
    "-2147483648",
    "1.5",
    "0.1",
    "1e21",
    "NaN",
    "Infinity",
    "''",
    "'a'",
    "'10'",
    "' 3 '",
    "'0x1F'",
    "true",
    "false",
    "null",
    "undefined",
    "[]",
    "[1, 2]",
    "{}",
    "({a: 1})",
];
const BINARY: &[&str] = &[
    "+", "-", "*", "/", "%", "**", "==", "!=", "===", "!==", "<", ">", "<=", ">=", "&", "|", "^",
    "<<", ">>", ">>>", "&&", "||", "??",
];
const UNARY: &[&str] = &["-", "+", "!", "~", "typeof ", "void "];
/// Calls of the built-ins, `#` an operand.
const BUILTIN_CALLS: &[&str] = &[
    "Object.keys(Object(#)).length",
    "Object.getOwnPropertyNames(Object(#)).length",
    "Object.entries({a: #})[0][1]",
    "Object.assign({}, {k: #}).k",
    "Object.freeze({x: #}).x",
    "Object.is(#, v0)",
    "Object.prototype.toString.call(#)",
    "Object.getPrototypeOf(Object(#)) === Object.prototype",
    "String(#)",
    "Number(#)",
    "Boolean(#)",
    "(#).toString(16)",
    "f0.call(o, #, 1)",
    "f0.apply(null, [#, v1])",
    "f0.bind(null, #)(2)",
    "new Error(#).message",
    "Symbol(#).toString()",
    "Object.defineProperty({}, 'p', {value: #, enumerable: true}).p",
];

struct Gen {
    rng: Rng,
    out: String,
    depth: usize,
}

impl Gen {
    fn expr(&mut self, depth: usize) -> String {
        if depth == 0 || self.rng.below(3) == 0 {
            return match self.rng.below(6) {
                0..=2 => self.rng.pick(LITERALS).to_string(),
                3 => format!("v{}", self.rng.below(4)),
                4 => format!("o.p{}", self.rng.below(3)),
                _ => format!("arr[{}]", self.rng.below(4)),
            };
        }
        match self.rng.below(12) {
            0..=3 => format!(
                "({} {} {})",
                self.expr(depth - 1),
                self.rng.pick(BINARY),
                self.expr(depth - 1)
            ),
            4 => format!("({}{})", self.rng.pick(UNARY), self.expr(depth - 1)),
            5 => format!(
                "({} ? {} : {})",
                self.expr(depth - 1),
                self.expr(depth - 1),
                self.expr(depth - 1)
            ),
            6 => format!(
                "f{}({}, {})",
                self.rng.below(2),
                self.expr(depth - 1),
                self.expr(depth - 1)
            ),
            7 => format!("cl({})", self.expr(depth - 1)),
            8 => format!("`<${{{}}}>`", self.expr(depth - 1)),
            9 | 10 => self
                .rng
                .pick(BUILTIN_CALLS)
                .replace('#', &self.expr(depth - 1)),
            _ => format!(
                "[{}, {}].length",
                self.expr(depth - 1),
                self.expr(depth - 1)
            ),
        }
    }

    fn line(&mut self, s: &str) {
        for _ in 0..self.depth {
            self.out.push_str("  ");
        }
        self.out.push_str(s);
        self.out.push('\n');
    }

    fn stmts(&mut self, n: usize, depth: usize) {
        for _ in 0..n {
            self.stmt(depth);
        }
    }

    fn stmt(&mut self, depth: usize) {
        let k = if depth == 0 {
            self.rng.below(4)
        } else {
            self.rng.below(9)
        };
        match k {
            0 => {
                let e = self.expr(3);
                self.line(&format!("print({e});"));
            }
            1 => {
                let (v, e) = (self.rng.below(4), self.expr(2));
                self.line(&format!("v{v} = {e};"));
            }
            2 => {
                let (p, e) = (self.rng.below(3), self.expr(2));
                self.line(&format!("o.p{p} = {e};"));
            }
            3 => {
                let (i, e) = (self.rng.below(4), self.expr(2));
                self.line(&format!("arr[{i}] = {e};"));
            }
            4 => {
                let c = self.expr(2);
                self.line(&format!("if ({c}) {{"));
                self.depth += 1;
                self.stmts(2, depth - 1);
                self.depth -= 1;
                self.line("} else {");
                self.depth += 1;
                self.stmts(1, depth - 1);
                self.depth -= 1;
                self.line("}");
            }
            5 => {
                let (d, n) = (self.depth, self.rng.below(4));
                self.line(&format!("for (let i{d} = 0; i{d} < {n}; i{d}++) {{"));
                self.depth += 1;
                self.line(&format!("fs[fs.length] = () => i{d};"));
                self.stmts(2, depth - 1);
                self.depth -= 1;
                self.line("}");
            }
            6 => {
                let c = self.expr(2);
                let t = self.expr(1);
                self.line("try {");
                self.depth += 1;
                self.stmts(1, depth - 1);
                self.line(&format!("if ({c}) throw {t};"));
                self.depth -= 1;
                self.line("} catch (e) {");
                self.depth += 1;
                self.line("print('caught', e);");
                self.depth -= 1;
                self.line("} finally {");
                self.depth += 1;
                self.line("print('finally');");
                self.depth -= 1;
                self.line("}");
            }
            7 => {
                let d = self.depth;
                let (n, c) = (self.rng.below(5), self.expr(2));
                self.line(&format!("l{d}: for (var w{d} = 0; w{d} < {n}; w{d}++) {{"));
                self.depth += 1;
                self.line(&format!("if ({c}) continue l{d};"));
                self.stmts(1, depth - 1);
                self.line(&format!("if (w{d} == 2) break l{d};"));
                self.depth -= 1;
                self.line("}");
            }
            _ => {
                let s = self.expr(1);
                self.line(&format!("switch ({s}) {{"));
                self.depth += 1;
                for _ in 0..2 {
                    let c = self.rng.pick(LITERALS);
                    self.line(&format!("case {c}:"));
                    self.stmts(1, depth - 1);
                    self.line("break;");
                }
                self.line("default:");
                self.stmts(1, depth - 1);
                self.depth -= 1;
                self.line("}");
            }
        }
    }
}

fn random_program(seed: u64, statements: usize) -> String {
    let mut g = Gen {
        rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
        out: String::new(),
        depth: 0,
    };
    g.line("var v0 = 1, v1 = 'a', v2 = null, v3 = [3];");
    g.line("var o = {p0: 0, p1: 's', p2: {}}, arr = [1, 'b'], fs = [];");
    g.line("function f0(a, b) { return a + b; }");
    g.line("function f1(a, b) { var t = f0(a, b); return typeof t + (t === t); }");
    g.line(
        "var cl = (function (n) { var c = n; return function (d) { c = c + d; return c; }; })(1);",
    );
    g.stmts(statements, 2);
    g.line("print(v0, v1, v2, v3, o.p0, o.p1, arr, fs.length && fs[fs.length - 1]());");
    g.out
}

/// "Testing", self-differential: seeded random programs give the same
/// output run whole, in slices, and collecting at every safepoint with
/// verification.
#[test]
fn random_programs_self_differential() {
    let mut threw = 0;
    for seed in 0..120u64 {
        let src = random_program(seed, 12);
        let whole = run(&src);
        let (_, mut baseline) = engine(Opts::default());
        baseline.disable_property_cache();
        let mut host = TestHost::default();
        let outcome = baseline
            .run_script(&mut host, src.as_bytes(), ALL_FUEL)
            .unwrap();
        assert_eq!(outcome, whole.outcome, "seed {seed} without caches");
        assert_eq!(host.out, whole.out, "seed {seed} without caches");
        assert_eq!(
            display(&baseline, baseline.result().unwrap()),
            whole.result,
            "seed {seed} without caches"
        );
        if whole.outcome == Outcome::Threw {
            threw += 1;
        }
        let (out, outcome, result, _) = sliced(&src, 37, Opts::default());
        assert_eq!(
            (out.as_str(), outcome, result.as_str()),
            (whole.out.as_str(), whole.outcome, whole.result.as_str()),
            "seed {seed} sliced:\n{src}"
        );
        if seed % 4 == 0 {
            let stressed = run_opts(&src, STRESS);
            assert_eq!(
                (
                    stressed.out.as_str(),
                    stressed.outcome,
                    stressed.result.as_str()
                ),
                (whole.out.as_str(), whole.outcome, whole.result.as_str()),
                "seed {seed} stressed:\n{src}"
            );
        }
    }
    // The programs mostly run to their end.
    assert!(threw < 30, "{threw} threw");
}

// Budget stepping (td-alloc/DESIGN.md, "Reservation admission and failure
// tests").

/// Every refusal of the budget, from the first attempt on, ends in out of
/// memory, never a panic or a fault, until enough is admitted.
#[test]
fn budget_stepping_attempts() {
    let src = "var s = ''; var o = {}; for (let i = 0; i < 30; i++) { o['k' + i] = () => i; s += i; } try { null.x } catch (e) { s += e.message } print(s.length, o.k7())";
    let expected = run(src).out;
    let mut refusals = 0;
    for attempts in 0.. {
        let budget = Budget::with_reservation_limit(64 << 20, attempts).unwrap();
        let mut e = match Engine::new(&budget, options(Opts::default())) {
            Ok(e) => e,
            Err(t) => {
                assert_eq!(t, Termination::OutOfMemory, "attempts {attempts}");
                refusals += 1;
                continue;
            }
        };
        let mut host = TestHost::default();
        match e.run_script(&mut host, src.as_bytes(), ALL_FUEL) {
            Err(t) => {
                assert_eq!(t, Termination::OutOfMemory, "attempts {attempts}");
                refusals += 1;
            }
            Ok(o) => {
                assert_eq!(o, Outcome::Normal, "attempts {attempts}");
                assert_eq!(host.out, expected);
                break;
            }
        }
    }
    assert!(refusals > 50, "{refusals}");
}

/// Byte limits stepped up: each too small ends in out of memory.
#[test]
fn budget_stepping_bytes() {
    let src = "var a = []; for (var i = 0; i < 2000; i++) a[i] = 'v' + i; print(a[1999])";
    let mut limit = 16 << 10;
    loop {
        let budget = Budget::new(limit).unwrap();
        let outcome = Engine::new(&budget, options(Opts::default())).and_then(|mut e| {
            let mut host = TestHost::default();
            let o = e.run_script(&mut host, src.as_bytes(), ALL_FUEL)?;
            Ok((o, host.out))
        });
        match outcome {
            Err(t) => assert_eq!(t, Termination::OutOfMemory, "limit {limit}"),
            Ok((o, out)) => {
                assert_eq!((o, out.as_str()), (Outcome::Normal, "v1999\n"));
                break;
            }
        }
        limit += 8 << 10;
        assert!(limit < 64 << 20);
    }
}

// The validator.

/// The instruction starts of a unit's code.
fn starts(ops: &[u8]) -> Vec<(usize, Op)> {
    let mut out = Vec::new();
    let mut pc = 0;
    while pc < ops.len() {
        let op = Op::from_byte(ops[pc]).unwrap();
        out.push((pc, op));
        pc += op.len();
    }
    out
}

fn set_operand(ops: &mut [u8], pc: usize, i: usize, v: u32) {
    let at = pc + 1 + 4 * i;
    ops[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn fresh(src: &str) -> (Budget, Engine, Program) {
    let (b, mut e) = engine(Opts::default());
    let p = e.compile_for_test(src);
    (b, e, p)
}

#[test]
fn validator_checks_async_registers_and_code_kind() {
    use crate::bytecode::{CodeKind, REG_PARAMS};
    let (_b, _e, mut p) = fresh("async function f(x) { for await (let v of x) break }");
    assert_eq!(validate(&p), Ok(()));
    p.units[1].kind = CodeKind::Normal;
    // Erase each forbidden instruction in turn so validation reaches
    // the next one without shifting any jump or handler offsets.
    for (pc, op) in starts(&p.units[1].ops) {
        if matches!(
            op,
            Op::Await
                | Op::AsyncIterStart
                | Op::AsyncIterNext
                | Op::AsyncIterUnpack
                | Op::AsyncIterReturn
        ) {
            assert_eq!(validate(&p), Err(Invalid::Opcode(pc as u32)));
            p.units[1].ops[pc..pc + op.len()].fill(Op::Nop as u8);
        }
    }
    assert_eq!(validate(&p), Ok(()));
    let (_b, _e, mut p) = fresh("async function f(x) { return await arguments[0] }");
    assert_eq!(validate(&p), Ok(()));
    let args = p.units[1].arguments_reg;
    let promise = REG_PARAMS + p.units[1].nparams;
    p.units[1].arguments_reg = promise;
    assert_eq!(validate(&p), Err(Invalid::Bounds("arguments register")));
    p.units[1].arguments_reg = args;
    p.units[1].kind = CodeKind::Normal;
    assert!(matches!(validate(&p), Err(Invalid::Opcode(_))));
    p.units[1].kind = CodeKind::Async;
    p.units[1].nregs = promise;
    assert_eq!(validate(&p), Err(Invalid::Bounds("registers")));
}

#[test]
fn validator_checks_async_generators() {
    use crate::bytecode::REG_PARAMS;
    let (_b, _e, mut p) = fresh("async function* f(x) { yield* arguments[0] }");
    assert_eq!(validate(&p), Ok(()));
    let incoming = REG_PARAMS + p.units[1].nparams;
    p.units[1].arguments_reg = incoming;
    assert_eq!(validate(&p), Ok(()));
    p.units[1].arguments_reg -= 1;
    assert_eq!(validate(&p), Err(Invalid::Bounds("arguments register")));
    p.units[1].nregs = incoming - 1;
    assert_eq!(validate(&p), Err(Invalid::Bounds("registers")));

    for (src, from, to) in [
        (
            "async function f(){await 1}",
            Op::Await,
            Op::AsyncDelegateResult,
        ),
        ("function* f(){yield 1}", Op::Yield, Op::AsyncDelegateResult),
        ("async function* f(){yield 1}", Op::Yield, Op::YieldResult),
    ] {
        let (_b, _e, mut p) = fresh(src);
        let u = &mut p.units[1];
        let (pc, _) = starts(&u.ops)
            .into_iter()
            .find(|&(_, o)| o == from)
            .unwrap();
        u.ops[pc] = to as u8;
        assert_eq!(validate(&p), Err(Invalid::Opcode(pc as u32)));
    }
}

const VALIDATED: &str = "
    var g = 1;
    function outer(a) {
        let x = a;
        for (let i = 0; i < 2; i++) { try { if (i) throw i } catch (e) { x += e } finally { x++ } }
        return function inner(b) { return x + b + g };
    }
    print(outer(1)(2), [1, 2][1], {k: 'v'}.k, g);
";

/// A breach of the validator's rules: its name, the change, the refusal.
type Breach<'a> = (
    &'static str,
    Box<dyn Fn(&mut Program) + 'a>,
    fn(Invalid) -> bool,
);

fn validate(p: &Program) -> Result<(), Invalid> {
    let budget = Budget::new(64 << 20).unwrap();
    validate_program(p, &budget)
}

#[test]
fn validator_checks_spread() {
    for (op, index) in [(Op::Call, 1), (Op::CopyProps, 0), (Op::CopyProps, 1)] {
        let (_b, _e, mut p) = fresh("f(...[{...x}])");
        let unit = &mut p.units[0];
        let pc = starts(&unit.ops)
            .into_iter()
            .find(|&(_, o)| o == op)
            .unwrap()
            .0;
        let last = unit.nregs - if op == Op::Call { 3 } else { 1 };
        set_operand(&mut unit.ops, pc, index, last);
        assert_eq!(validate(&p), Ok(()));
        set_operand(&mut p.units[0].ops, pc, index, last + 1);
        assert!(matches!(validate(&p), Err(Invalid::Register(_))));
    }
}

#[test]
fn validator_separates_regexp_templates() {
    for (src, from, to) in [
        ("/re/", Op::NewRegExp, Op::LoadConst),
        ("'abc'", Op::LoadConst, Op::NewRegExp),
    ] {
        let (_b, _e, mut p) = fresh(src);
        assert_eq!(validate(&p), Ok(()));
        let unit = &mut p.units[0];
        let pc = starts(&unit.ops)
            .into_iter()
            .find(|&(_, op)| op == from)
            .unwrap()
            .0;
        unit.ops[pc] = to as u8;
        assert!(matches!(validate(&p), Err(Invalid::Constant(_))));
    }
    let (_b, _e, mut p) = fresh("/re/");
    p.regexes.clear();
    assert_eq!(validate(&p), Err(Invalid::Bounds("regexp template")));
}

/// Each rule of "Validation" refuses its breach.
#[test]
fn validator_refuses_each_breach() {
    let (_b, _e, p) = fresh(VALIDATED);
    assert_eq!(validate(&p), Ok(()));
    let find = |p: &Program, unit: usize, want: Op| -> usize {
        starts(&p.units[unit].ops)
            .into_iter()
            .find(|&(_, op)| op == want)
            .map(|(pc, _)| pc)
            .unwrap_or_else(|| panic!("no {want:?} in unit {unit}"))
    };
    let units = p.units.len();
    assert!(units >= 3);
    let inner = (0..units)
        .find(|&u| !p.units[u].outer.is_empty() && find_op(&p.units[u].ops, Op::GetEnv))
        .unwrap();
    let with_env = (0..units).find(|&u| !p.units[u].scopes.is_empty()).unwrap();
    let with_handler = (0..units)
        .find(|&u| !p.units[u].handlers.is_empty())
        .unwrap();
    let mut cases: Vec<Breach<'_>> = Vec::new();
    cases.push((
        "register",
        Box::new(move |p: &mut Program| {
            let pc = find(p, 0, Op::LoadUndef);
            let n = p.units[0].nregs;
            set_operand(&mut p.units[0].ops, pc, 0, n);
        }),
        |e| matches!(e, Invalid::Register(_)),
    ));
    cases.push((
        "constant",
        Box::new(move |p: &mut Program| {
            let pc = find(p, 0, Op::LoadConst);
            let n = p.units[0].consts.len() as u32;
            set_operand(&mut p.units[0].ops, pc, 1, n);
        }),
        |e| matches!(e, Invalid::Constant(_)),
    ));
    for op in [Op::GetGlobal, Op::GetCallee] {
        cases.push((
            "name not a string",
            Box::new(move |p: &mut Program| {
                p.units[0]
                    .consts
                    .try_push(crate::compile::Const::Number(1.0))
                    .unwrap();
                let n = p.units[0].consts.len() as u32 - 1;
                let pc = find(p, 0, op);
                set_operand(&mut p.units[0].ops, pc, 1, n);
            }),
            |e| matches!(e, Invalid::Constant(_)),
        ));
    }
    cases.push((
        "jump into an instruction",
        Box::new(move |p: &mut Program| {
            let pc = find(p, with_handler, Op::Jump);
            let t = operand(&p.units[with_handler].ops, pc, 0).unwrap();
            set_operand(&mut p.units[with_handler].ops, pc, 0, t + 1);
        }),
        |e| matches!(e, Invalid::Jump(_)),
    ));
    cases.push((
        "jump past the end",
        Box::new(move |p: &mut Program| {
            let pc = find(p, with_handler, Op::Jump);
            let n = p.units[with_handler].ops.len() as u32;
            set_operand(&mut p.units[with_handler].ops, pc, 0, n);
        }),
        |e| matches!(e, Invalid::Jump(_)),
    ));
    cases.push((
        "unknown opcode",
        Box::new(|p: &mut Program| {
            p.units[0].ops[0] = 0xFF;
        }),
        |e| matches!(e, Invalid::Opcode(0)),
    ));
    cases.push((
        "falls off the end",
        Box::new(|p: &mut Program| {
            let last = starts(&p.units[0].ops).last().unwrap().0;
            p.units[0].ops.truncate(last);
        }),
        |e| matches!(e, Invalid::FallsOff | Invalid::Bounds(_)),
    ));
    cases.push((
        "truncated operand",
        Box::new(|p: &mut Program| {
            let n = p.units[0].ops.len();
            p.units[0].ops.truncate(n - 1);
        }),
        |e| matches!(e, Invalid::Truncated(_)),
    ));
    cases.push((
        "environment slot",
        Box::new(move |p: &mut Program| {
            let pc = find(p, inner, Op::GetEnv);
            set_operand(&mut p.units[inner].ops, pc, 2, 999);
        }),
        |e| matches!(e, Invalid::Environment(_)),
    ));
    cases.push((
        "environment depth",
        Box::new(move |p: &mut Program| {
            let pc = find(p, inner, Op::GetEnv);
            set_operand(&mut p.units[inner].ops, pc, 1, 99);
        }),
        |e| matches!(e, Invalid::Environment(_)),
    ));
    cases.push((
        "scope's parent",
        Box::new(move |p: &mut Program| {
            let s = &mut p.units[with_env].scopes;
            let last = s.len() - 1;
            s[last].parent = last as u32;
        }),
        |e| matches!(e, Invalid::Scope(_) | Invalid::Environment(_)),
    ));
    cases.push((
        "pop past the entry",
        Box::new(move |p: &mut Program| {
            let pc = find(p, with_env, Op::PushEnv);
            p.units[with_env].ops[pc] = Op::PopEnv as u8;
            for b in &mut p.units[with_env].ops[pc + 1..pc + 5] {
                *b = Op::Nop as u8;
            }
        }),
        |e| matches!(e, Invalid::Environment(_)),
    ));
    cases.push((
        "handler range",
        Box::new(move |p: &mut Program| {
            let n = p.units[with_handler].ops.len() as u32;
            p.units[with_handler].handlers[0].end = n + 4;
        }),
        |e| matches!(e, Invalid::Handler(_)),
    ));
    cases.push((
        "handler target",
        Box::new(move |p: &mut Program| {
            p.units[with_handler].handlers[0].target += 1;
        }),
        |e| matches!(e, Invalid::Handler(_)),
    ));
    cases.push((
        "handler scope",
        Box::new(move |p: &mut Program| {
            p.units[with_handler].handlers[0].scope = 77;
        }),
        |e| matches!(e, Invalid::Handler(_)),
    ));
    cases.push((
        "closure's chain",
        Box::new(move |p: &mut Program| {
            p.units[inner].outer[0] += 1;
        }),
        |e| matches!(e, Invalid::Closure(_)),
    ));
    cases.push((
        "call past the frame",
        Box::new(|p: &mut Program| {
            let pc = find(p, 0, Op::Call);
            let n = p.units[0].nregs;
            set_operand(&mut p.units[0].ops, pc, 2, n);
        }),
        |e| matches!(e, Invalid::Register(_)),
    ));
    cases.push((
        "fixed registers",
        Box::new(|p: &mut Program| {
            p.units[1].nregs = 2;
        }),
        |e| matches!(e, Invalid::Bounds(_) | Invalid::Register(_)),
    ));
    cases.push((
        "child index",
        Box::new(|p: &mut Program| {
            let pc = find(p, 0, Op::MakeClosure);
            let n = p.units[0].children.len() as u32;
            set_operand(&mut p.units[0].ops, pc, 1, n);
        }),
        |e| matches!(e, Invalid::Closure(_)),
    ));
    for fixed in [REG_CALLEE, REG_THIS, REG_NEW_TARGET] {
        cases.push((
            "arguments in a fixed register",
            Box::new(move |p: &mut Program| {
                p.units[1].arguments_reg = fixed;
            }),
            |e| e == Invalid::Bounds("arguments register"),
        ));
    }
    let parent = (1..units)
        .find(|&u| !p.units[u].children.is_empty())
        .unwrap();
    for child in [parent, parent - 1] {
        cases.push((
            "a child at or before its parent",
            Box::new(move |p: &mut Program| {
                p.units[parent].children[0] = child as u32;
            }),
            |e| e == Invalid::Bounds("inner function"),
        ));
    }
    for (what, breach, expected) in cases {
        let (_b, _e, mut p) = fresh(VALIDATED);
        breach(&mut p);
        let got = validate(&p);
        assert!(got.as_ref().is_err_and(|e| expected(*e)), "{what}: {got:?}");
    }
}

#[test]
fn validator_checks_mapped_arguments() {
    let (_b, _e, mut p) = fresh("function f(a) { return arguments[0] }");
    assert_eq!(validate(&p), Ok(()));
    let pc = starts(&p.units[1].ops)
        .into_iter()
        .find(|&(_, op)| op == Op::MapArgument)
        .unwrap()
        .0;
    p.units[1].simple = false;
    assert!(matches!(validate(&p), Err(Invalid::Register(_))));
    p.units[1].simple = true;
    let register = p.units[1].arguments_reg;
    p.units[1].arguments_reg = crate::bytecode::NO_REG;
    assert!(matches!(validate(&p), Err(Invalid::Register(_))));
    p.units[1].arguments_reg = register;
    p.units[1].strict = true;
    assert!(matches!(validate(&p), Err(Invalid::Register(_))));
    p.units[1].strict = false;
    set_operand(&mut p.units[1].ops, pc, 0, 1);
    assert!(matches!(validate(&p), Err(Invalid::Register(_))));
    set_operand(&mut p.units[1].ops, pc, 0, 0);
    set_operand(&mut p.units[1].ops, pc, 1, 1);
    assert!(matches!(validate(&p), Err(Invalid::Environment(_))));
    p.units[1].arguments_reg = crate::bytecode::REG_PARAMS;
    assert_eq!(validate(&p), Err(Invalid::Bounds("arguments register")));
    p.units[1].arguments_reg = register;
    set_operand(&mut p.units[1].ops, pc, 1, 0);
    p.units[1].ops[..pc].fill(Op::Nop as u8);
    assert!(matches!(validate(&p), Err(Invalid::Environment(_))));
}

#[test]
fn arguments_release_environment_on_last_unlink() {
    let (_b, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut host = TestHost::default();
    for (script, expected_links) in [
        ("function f(a,b){return arguments}let r=f(1,2);r", 2),
        ("delete r[0];r", 1),
        ("Object.freeze(r);r", 0),
    ] {
        assert_eq!(
            e.run_script(&mut host, script.as_bytes(), ALL_FUEL)
                .unwrap(),
            Outcome::Normal
        );
        let o = e.result().unwrap().object().unwrap();
        let crate::heap::object::Class::Arguments { links, env, .. } = e.heap().class(o).unwrap()
        else {
            panic!()
        };
        assert_eq!(*links, expected_links);
        assert_eq!(env.is_some(), expected_links != 0);
    }
}

/// The environment rules at their edges: a push whose scope's parent is
/// not the state, the first slot past an environment, a handler whose
/// scope is not around what it covers.
#[test]
fn validator_refuses_environment_edges() {
    let nested = "function f() { let a = 1; { let b = 2; return () => a + b; } } f()";
    let unit_with = |p: &Program, scopes: usize| {
        (0..p.units.len())
            .find(|&u| p.units[u].scopes.len() == scopes)
            .unwrap()
    };
    let (_b, _e, mut p) = fresh(nested);
    assert_eq!(validate(&p), Ok(()));
    let f = unit_with(&p, 2);
    assert_eq!(p.units[f].scopes[1].parent, 0);
    p.units[f].scopes[1].parent = crate::bytecode::ROOT;
    assert!(matches!(validate(&p), Err(Invalid::Environment(_))));

    let (_b, _e, mut p) = fresh(nested);
    let inner = (0..p.units.len())
        .find(|&u| p.units[u].outer.len() == 2)
        .unwrap();
    let pc = starts(&p.units[inner].ops)
        .into_iter()
        .find(|&(_, op)| op == Op::GetEnv)
        .unwrap()
        .0;
    let depth = operand(&p.units[inner].ops, pc, 1).unwrap() as usize;
    let size = p.units[inner].outer[depth];
    set_operand(&mut p.units[inner].ops, pc, 2, size - 1);
    assert_eq!(validate(&p), Ok(()));
    set_operand(&mut p.units[inner].ops, pc, 2, size);
    assert!(matches!(validate(&p), Err(Invalid::Environment(_))));

    let siblings = "function g() { { let a = 1; var f1 = () => a; } try { throw 0 } catch (e) { return 1 } { let b = 2; var f2 = () => b; } } g()";
    let (_b, _e, mut p) = fresh(siblings);
    assert_eq!(validate(&p), Ok(()));
    let g = unit_with(&p, 2);
    assert_eq!(p.units[g].handlers[0].scope, crate::bytecode::ROOT);
    p.units[g].handlers[0].scope = 1;
    assert!(matches!(validate(&p), Err(Invalid::Handler(_))));
}

/// A program with no script unit is refused, not run ("Validation").
#[test]
fn validator_refuses_an_empty_program() {
    let (_b, _e, mut p) = fresh("1");
    assert_eq!(validate(&p), Ok(()));
    p.units.clear();
    assert_eq!(validate(&p), Err(Invalid::Bounds("no script")));
}

/// A handler at or before the instruction that throws is a back edge: a
/// loop made of a throw and its handler alone ends its slice at the fuel
/// check and resumes there, the exception still in flight ("Bounded
/// work" covers backward exception handlers).
#[test]
fn a_backward_handler_meets_the_fuel_check() {
    let (_b, mut e, mut p) = fresh("try { throw 0 } catch (e) {}");
    let h = p.units[0].handlers[0];
    p.units[0].handlers[0].target = h.start;
    assert_eq!(validate(&p), Ok(()));
    let mut host = TestHost {
        deadline: Some(1_000),
        ..TestHost::default()
    };
    assert_eq!(e.run_program(&mut host, p, 1_000), Ok(Outcome::Suspended));
    for _ in 0..3 {
        assert_eq!(e.resume(&mut host, 1_000), Ok(Outcome::Suspended));
    }
}

/// Writes near an array's end keep its elements dense; one far past is
/// an ordinary property (Values and the heap, `DENSE_GAP`).
#[test]
fn arrays_stay_dense() {
    let (_b, mut e) = engine(Opts::default());
    let mut host = TestHost::default();
    let src = "var a = []; a[3] = 1; var b = []; b[5000] = 1; [a, b]";
    assert_eq!(
        e.run_script(&mut host, src.as_bytes(), ALL_FUEL).unwrap(),
        Outcome::Normal
    );
    let pair = e.result().unwrap().object().unwrap();
    let dense = |e: &Engine, i: usize| {
        let crate::heap::object::Class::Array { elements, .. } = e.heap().class(pair).unwrap()
        else {
            panic!()
        };
        let o = elements[i].object().unwrap();
        let crate::heap::object::Class::Array { elements, length } = e.heap().class(o).unwrap()
        else {
            panic!()
        };
        (elements.len(), *length)
    };
    assert_eq!(dense(&e, 0), (4, 4));
    assert_eq!(dense(&e, 1), (0, 5001));
}

/// An array made at its length fills its dense elements too: `map` and
/// the others leave no element an ordinary property, while one with a
/// property of any name keeps to the rule for its end, since an element
/// already kept so would be hidden.
#[test]
fn arrays_made_at_their_length_stay_dense() {
    let of = |src: &str| {
        let (_b, mut e) = engine(Opts::default());
        let mut host = TestHost::default();
        assert_eq!(
            e.run_script(&mut host, src.as_bytes(), ALL_FUEL).unwrap(),
            Outcome::Normal
        );
        let o = e.result().unwrap().object().unwrap();
        let crate::heap::object::Class::Array { elements, length } = e.heap().class(o).unwrap()
        else {
            panic!()
        };
        (elements.len(), *length, e.heap().property_count(o).unwrap())
    };
    let hundred = "var s = []; for (var i = 0; i < 100; i++) s.push(i); ";
    for made in [
        "s.map(x => x)",
        "s.slice()",
        "Array.from({length: 100}, (_, i) => i)",
        "new Array(100).fill(0)",
        "var a = new Array(100); for (var i = 0; i < 100; i++) a[i] = i; a",
        "var a = new Array(100); for (var i = 99; i >= 0; i--) a[i] = i; a",
        "s.toSorted()",
        "s.toReversed()",
        "s.with(3, 4)",
        "s.toSpliced(0, 0)",
        "s.splice(0)",
        "Array.of(...s)",
    ] {
        assert_eq!(of(&format!("{hundred}{made}")), (100, 100, 0), "{made}");
    }
    let far = "var a = new Array(9000); a[8000] = 1; a[0] = 2; a";
    assert_eq!(of(far), (0, 9000, 2), "past the gap");
    let named = "var a = new Array(9); a.x = 1; a[0] = 2; a";
    assert_eq!(of(named), (0, 9, 2), "with a property");
}

fn find_op(ops: &[u8], want: Op) -> bool {
    starts(ops).iter().any(|&(_, op)| op == want)
}

/// Random byte flips never panic: each corrupted program is refused, or
/// runs to some end safely under a fuel bound.
#[test]
fn validator_byte_flips() {
    let sources = [
        VALIDATED,
        PROGRAM,
        "var o = {a: [1, 2], get b() { return this.a }}; for (var k in o) print(k, o[k]);",
    ];
    let mut rng = Rng(0xF11F);
    let (mut refused, mut ran) = (0, 0);
    for round in 0..2000 {
        let src = sources[round % sources.len()];
        let (_b, mut e, mut p) = fresh(src);
        let flips = 1 + rng.below(3);
        for _ in 0..flips {
            let u = rng.below(p.units.len());
            let unit = &mut p.units[u];
            match rng.below(8) {
                0 if !unit.handlers.is_empty() => {
                    let h = rng.below(unit.handlers.len());
                    unit.handlers[h].target ^= 1 << rng.below(8);
                }
                1 if !unit.scopes.is_empty() => {
                    let s = rng.below(unit.scopes.len());
                    unit.scopes[s].size ^= 1 << rng.below(4);
                }
                2 => unit.nregs ^= 1 << rng.below(4),
                _ => {
                    let at = rng.below(unit.ops.len());
                    unit.ops[at] = rng.next() as u8;
                }
            }
        }
        match validate(&p) {
            Err(_) => refused += 1,
            Ok(()) => {
                ran += 1;
                let mut host = TestHost::default();
                let _ = e.run_program(&mut host, p, 20_000);
            }
        }
    }
    assert!(refused > 650 && ran > 50, "refused {refused}, ran {ran}");
}

/// `SLICE_FUEL`'s measurement, in release with `--ignored --nocapture`:
/// time a slice of plain loops, property work and calls on this host.
#[test]
#[ignore]
fn measure_slice() {
    let src = "var o = {n: 0}; function f(x) { return x + 1 }
        for (var i = 0; i < 3e6; i++) { o.n = f(o.n) + (i & 7); }
        print(o.n)";
    let start = std::time::Instant::now();
    let (out, outcome, _, suspensions) = sliced(src, crate::SLICE_FUEL, Opts::default());
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(outcome, Outcome::Normal);
    // Every eight iterations add 1 through 8.
    assert_eq!(out, "13500000\n");
    assert!(suspensions > 0);
    let slices = suspensions + 1;
    eprintln!("{slices} slices, {:.2} ms each", ms / slices as f64);
}

/// A unit's operand kinds cover every opcode (the table is total).
#[test]
fn every_opcode_decodes() {
    for byte in 0..=255u8 {
        if let Some(op) = Op::from_byte(byte) {
            assert_eq!(op as u8, byte);
            assert_eq!(op.len(), 1 + 4 * op.operands().len());
            assert!(op
                .operands()
                .iter()
                .all(|k| *k != Operand::Slot || op.operands().contains(&Operand::Depth)));
        }
    }
}

/// A captured `var`'s `undefined` takes a register only while it is
/// stored, so capturing more of them grows no frame ("Compiler": a
/// captured binding lives in an environment).
#[test]
fn captured_vars_share_one_register() {
    let nregs = |src: &str| {
        let (_b, _e, p) = fresh(src);
        p.units[1].nregs
    };
    let one = nregs("function f() { var a; return () => a; }");
    let five = nregs("function f() { var a, b, c, d, e; return () => a + b + c + d + e; }");
    assert_eq!(one, five);
}

#[test]
fn validator_checks_source_and_spans() {
    let (budget, mut e) = engine(Opts::default());
    let mut p = e.compile_for_test("function f(){}");
    let attach = |s: &[u8]| {
        let mut bytes = td_alloc::BudgetVec::new(&budget).unwrap();
        bytes.try_extend_from_slice(s).unwrap();
        Some(td_alloc::BudgetShared::new(&budget, bytes).unwrap())
    };
    p.source = attach(b"function f(){}");
    validate(&p).unwrap();
    p.units[1].span.end += 1;
    assert_eq!(validate(&p), Err(Invalid::Bounds("source span")));
    p.units[1].span.end -= 1;
    p.source = attach(b"//\xed\xa0\x80         ");
    validate(&p).unwrap();
    p.units[1].span.start = 3;
    assert_eq!(validate(&p), Err(Invalid::Bounds("source span")));
    p.source = attach(&vec![0; crate::MAX_SOURCE + 1]);
    assert_eq!(validate(&p), Err(Invalid::Bounds("source length")));
    p.source = attach(&[0xed, 0x80, 0xff]);
    assert_eq!(validate(&p), Err(Invalid::Bounds("source encoding")));
}

/// §14.7.5.7, §7.4. Close exactly on abrupt exits after a successful
/// step. Suspend on both sides of calls, including iterator operations.
#[test]
fn for_of_closes_on_abrupt_exit() {
    for (src, expected) in [
        (
            "let it=[2,3].values(); it.return=()=>{print('close');return {}};for (let v of it) { if(v===2)continue; print(v);break; }",
            "3\nclose\n",
        ),
        (
            "let it=[2,3].values();it.return=()=>print('bad');for(const x of it){print(x);continue}",
            "2\n3\n",
        ),
        (
            "let it=[1].values();it.return=()=>3;try{for(let x of it)break}catch(e){print(e.name)}",
            "TypeError\n",
        ),
        (
            "let it=[1].values();Object.defineProperty(it,'return',{get(){print('get');throw 9}});try{for(let x of it)throw {v:x}}catch(e){print(e.v)}",
            "get\n1\n",
        ),
        (
            "let it=[1].values();it.return=()=>{print('close');return 0};try{for(let x of it)throw x}catch(e){print(e)}",
            "close\n1\n",
        ),
        (
            "let it=[1].values();it.return=()=>{throw 9};function f(){for(const v of it){try{return v} finally{print('fin')}}}try{f()}catch(e){print(e)}",
            "fin\n9\n",
        ),
        (
            "let it=[1].values();it.return=()=>{print('close');return {}};function f(){try{for(let v of it)return ()=>v}finally{print('outer')}}print(f()())",
            "close\nouter\n1\n",
        ),
        (
            "let it=[1].values();it.return=()=>{print('closed');return {}}; let o={set x(v){throw v}};try{for(o.x of it)print('bad')}catch(e){print(e)}",
            "closed\n1\n",
        ),
        (
            "let it=[1].values();it.return=()=>print('bad');it.next=()=>({get value(){throw 5}});try{for(const v of it)break}catch(e){print(e)}",
            "5\n",
        ),
        (
            "let cs=[];out:for(let a of [1,2]){let it=[a].values();it.return=()=>{print(a);return {}};for(let b of it){cs.push(()=>a+b);try{continue out}finally{print('fin')}}}print(cs[0](),cs[1]())",
            "fin\n1\nfin\n2\n2 4\n",
        ),
        (
            "let f,x=10;for(const x of (f=()=>x,[1,2])){print(x);try{f()}catch(e){print(e.name)}}print(x)",
            "1\nReferenceError\n2\nReferenceError\n10\n",
        ),
        (
            "let it=[1].values();it.return=()=>{print('closed');return {}}; let a=[it];let x=a.values();x.return=()=>{print('outer');return {}}; out: for(let z of x)for(let w of z)break out;",
            "closed\nouter\n",
        ),
    ] {
        let (out, outcome, _, suspensions) = sliced(src, 1, Opts {
            stress: true,
            verify: true,
            ..Opts::default()
        });
        assert!(suspensions > 0);
        assert_eq!((out.as_str(), outcome), (expected, Outcome::Normal), "{src}");
    }
}

/// An elision advances the iterator without reading its result's value.
/// Replace a step with a skip and keep the remaining offsets unchanged.
#[test]
fn iterator_skip_ignores_value() {
    let (_b, mut e, mut p) = fresh(
        "let it=[1].values(); it.next=()=>({get value(){throw 1}});
         it.return=()=>{print('closed');return {}};for(let x of it)break",
    );
    let ops = &mut p.units[0].ops;
    let (pc, _) = starts(ops)
        .into_iter()
        .find(|&(_, op)| op == Op::IterStep)
        .unwrap();
    ops[pc] = Op::IterSkip as u8;
    ops.copy_within(pc + 5..pc + Op::IterStep.len(), pc + 1);
    ops[pc + Op::IterSkip.len()..pc + Op::IterStep.len()].fill(Op::Nop as u8);
    assert_eq!(validate(&p), Ok(()));
    let mut host = TestHost::default();
    assert_eq!(e.run_program(&mut host, p, 10_000), Ok(Outcome::Normal));
    assert_eq!(host.out, "closed\n");
}

#[test]
fn inline_property_guards() {
    let script = r#"
        function read(o) { return o.field; }
        function write(o, v) { 'use strict'; o.field = v; }
        let a={field:1,second:2},b={field:3,second:4};
        for(let i=0;i<8;i++) { write(a,i); print(read(a)+read(b)); }
        Object.freeze(a);
        try { write(a,77) } catch(e) { print(e instanceof TypeError); }
        print(read(a)); delete b.field;
        let proto={field:20};Object.setPrototypeOf(b,proto);
        print(read(b)); write(b,21); print(read(b)); print(proto.field);
        Object.defineProperty(b,'field',{get(){return 30},set(v){print(v)}});
        print(read(b)); write(b,31);
        let p=new Proxy(a,{get(t,k){print(k);return Reflect.get(t,k)}});
        print(read(p));
        let c={get field(){return 40},second:2};print(read(c));
        for (let i=0;i<40;i++) read({field:i,second:i});
        print(read({second:3,field:42}));
        let fixed=Object.defineProperty({},'field',{value:9,writable:false});
        print(read(fixed));print(read(fixed));
        try { write(fixed,11) } catch(e) { print(e instanceof TypeError); }
        fixed.field=12; print(read(fixed));
        let wide={a:1,b:2,c:3,d:4,e:5,field:6};
        for(let i=0;i<8;i++){ write(wide,i);print(read(wide)); }
        print(wide.e);
    "#;
    let (_, mut e) = engine(STRESS);
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(&mut h, script.as_bytes(), ALL_FUEL),
        Ok(Outcome::Normal)
    );
    assert_eq!(
        h.out,
        "3\n4\n5\n6\n7\n8\n9\n10\ntrue\n7\n20\n21\n20\n30\n31\nfield\n7\n40\n42\n9\n9\ntrue\n9\n0\n1\n2\n3\n4\n5\n6\n7\n5\n"
    );
    let (reads, writes) = e.cache_hits();
    assert!(reads >= 8 && writes >= 6, "{reads} {writes}");
    e.disable_property_cache();
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(&mut h, b"write({field:1},42);print(read(a))", ALL_FUEL),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "7\n");
    assert_eq!(e.cache_hits(), (reads, writes));
}

fn field_loop(shapes: usize, extra: usize, rounds: usize) -> String {
    let rest = (0..extra).map(|i| format!(",p{i}:0")).collect::<String>();
    let mut objects = String::new();
    for n in 0..4 {
        let kind = n % shapes;
        objects.push_str(&format!("let o{n}={{field:0,kind{kind}:0{rest}}};"));
    }
    format!(
        "function run(){{{objects}
        for (let i=0;i<{rounds};i++) {{
            const o=i&2?(i&1?o3:o2):(i&1?o1:o0);
            o.field=o.field+1;
        }}
        print(o0.field+o1.field+o2.field+o3.field)
        }}
        run()"
    )
}

#[test]
fn named_property_cache_across_shapes_and_slices() {
    let src = r#"
        function run() {
            let o0={field:0,a:10}, o1={a:20,field:0};
            let o2={a:30,b:31,c:32,d:33,field:0};
            let o3={a:40,b:41,c:42,d:43,e:44,field:0};
            for (let i=0;i<32;i++) {
                const o=i&2?(i&1?o3:o2):(i&1?o1:o0);
                o.field=o.field+1;
            }
            print(o0.field,o1.field,o2.field,o3.field);
            print(o0.a,o1.a,o2.d,o3.e);
        }
        run()
    "#;
    for opts in [Opts::default(), STRESS] {
        for enabled in [false, true] {
            let (_, mut e) = engine(opts);
            let mut h = TestHost::default();
            if !enabled {
                e.disable_property_cache();
            }
            let mut result = e.run_script(&mut h, src.as_bytes(), 7).unwrap();
            for _ in 0..1000 {
                if result != Outcome::Suspended {
                    break;
                }
                result = e.resume(&mut h, 7).unwrap();
            }
            assert_eq!(result, Outcome::Normal);
            assert_eq!(h.out, "8 8 8 8\n10 20 33 44\n");
            let (reads, writes) = e.cache_hits();
            if enabled {
                // Four misses, then hits on all writes, repeat reads and
                // the four final reads at separate bytecode offsets.
                assert_eq!((reads, writes), (32, 32));
            } else {
                assert_eq!((reads, writes), (0, 0));
            }
        }
    }
}

#[test]
#[ignore = "release-mode cache measurement"]
fn measure_named_property_cache() {
    use std::time::{Duration, Instant};
    for (shapes, extra) in [(1, 2), (2, 2), (4, 24), (4, 96)] {
        let src = field_loop(shapes, extra, 50_000);
        let mut elapsed = [[Duration::ZERO; 2]; 9];
        let mut hits = (0, 0);
        for (trial, pair) in elapsed.iter_mut().enumerate() {
            for order in [trial % 2, 1 - trial % 2] {
                let (_, mut e) = engine(Opts::default());
                let mut h = TestHost::default();
                if order == 0 {
                    e.disable_property_cache();
                }
                let start = Instant::now();
                assert_eq!(
                    e.run_script(&mut h, src.as_bytes(), ALL_FUEL),
                    Ok(Outcome::Normal)
                );
                pair[order] = start.elapsed();
                assert_eq!(h.out, "50000\n");
                if order == 1 {
                    hits = e.cache_hits();
                }
            }
        }
        let median = |mode: usize| {
            let mut times = elapsed.map(|row| row[mode]);
            times.sort_unstable();
            times[4]
        };
        eprintln!(
            "{shapes} shapes, {} fields, uncached {:?}, cached {:?}, hits {hits:?}",
            extra + 2,
            median(0),
            median(1)
        );
    }
}
