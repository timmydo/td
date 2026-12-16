use super::run::{engine, Opts, TestHost};
use crate::{ModuleLoader, Outcome, Termination};

struct Graph<'a>(&'a [(&'a str, &'a str)]);
impl ModuleLoader for Graph<'_> {
    fn source(&self, id: usize) -> Option<&[u8]> {
        self.0.get(id).map(|s| s.1.as_bytes())
    }
    fn url(&self, id: usize) -> Option<&str> {
        self.0.get(id).map(|s| s.0)
    }
    fn resolve(&self, _from: usize, specifier: &[u16]) -> Option<usize> {
        self.0
            .iter()
            .position(|(name, _)| name.encode_utf16().eq(specifier.iter().copied()))
    }
}
fn run(src: &[(&str, &str)], expected: &str, outcome: Outcome) {
    for stress in [false, true] {
        let (_, mut engine) = engine(Opts {
            stress,
            verify: stress,
            ..Opts::default()
        });
        let mut h = TestHost::default();
        let mut result = engine.run_module(&mut h, &Graph(src), 0, 1).unwrap();
        while result == Outcome::Suspended {
            result = engine.resume(&mut h, 2).unwrap();
        }
        assert_eq!(
            result,
            outcome,
            "{src:?} {}",
            super::run::display(&engine, engine.result().unwrap())
        );
        assert_eq!(h.out, expected, "{src:?}");
        if result == Outcome::Normal {
            assert!(engine.result().unwrap().is_undefined());
        }
        assert_eq!(
            engine.run_script(&mut h, b"typeof secret === 'undefined'", 1000),
            Ok(Outcome::Normal)
        );
        assert_eq!(engine.result().unwrap().as_bool(), Some(true));
    }
}

#[test]
fn cyclic_hoisting_and_live_bindings() {
    run(
        &[
            (
                "a",
                r#"import {v,inc} from "b"; import * as ns from 'b';
          export function f(){return 'hoisted'};let secret = 1;
          print(v); inc(); print(v); print(ns.v);
          try{v=8}catch(e){print(e instanceof TypeError)}
          print(this===undefined); print(import.meta.url);print(import.meta===import.meta);
          Promise.resolve().then(()=>print(ns.v));"#,
            ),
            (
                "b",
                r#"import {f} from 'a';print(f());export let v=2;export function inc(){v++}"#,
            ),
        ],
        "hoisted\n2\n3\n3\ntrue\ntrue\na\ntrue\n3\n",
        Outcome::Normal,
    );
    run(
        &[
            ("a", "import 'b'; export const x=1;"),
            ("b", "import {x} from 'a';print(x)"),
        ],
        "",
        Outcome::Threw,
    );
}

#[test]
fn star_resolution_identity_and_order() {
    run(
        &[
            (
                "root",
                r#"import n,{x, ns} from 'mid';import * as other from 'lib'; print(n);print(x);print(ns===other);print(Object.keys(ns).join(','));"#,
            ),
            (
                "mid",
                "export * from 'lib';export {default} from 'lib';export * as ns from 'lib';",
            ),
            ("lib", "print('lib'); export const x=3; export default 4;"),
        ],
        "lib\n4\n3\ntrue\ndefault,x\n",
        Outcome::Normal,
    );
    run(
        &[
            ("a", "import 'b';import 'c';print('a')"),
            ("b", "import 'd';print('b')"),
            ("c", "import 'd';print('c')"),
            ("d", "print('d')"),
        ],
        "d\nb\nc\na\n",
        Outcome::Normal,
    );
}

#[test]
fn linkage_precedes_side_effects() {
    for a in [
        "import 'missing'",
        "import {missing} from 'b'",
        "export {missing} from 'b'",
        "import {x} from 'stars'",
    ] {
        run(
            &[
                ("a", &format!("import 'b';{a}")),
                ("b", "print('before');export const x=1"),
                ("c", "export const x=2"),
                ("stars", "export * from 'b';export * from 'c'"),
            ],
            "",
            Outcome::Threw,
        );
    }
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost {
        cancel: true,
        ..TestHost::default()
    };
    assert_eq!(
        e.run_module(&mut h, &Graph(&[("a", "1")]), 0, 2),
        Err(Termination::Cancelled)
    );
}

#[test]
fn namespace_exotic_properties_and_default_name() {
    run(
        &[
            ("a", r#"import * as ns from 'a';
            print('x' in ns);
            try { Object.keys(ns) } catch(e) { print(e instanceof ReferenceError) }
            export let x=1; export {x as "2",x as "10"};
            export default class { static observed = this.name }
            print(ns.default.observed);
            print(Object.getPrototypeOf(ns) === null);
            print(Object.keys(ns).join(','));
            let d = Object.getOwnPropertyDescriptor(ns, 'x');
            print([d.writable,d.enumerable,d.configurable,d.value].join());
            x++;
            print(Reflect.defineProperty(ns, 'x', {value:2}));
            print(Reflect.set(ns,'x',3));
            print(Reflect.set({x:0},'x',3,ns));
            print(ns.x);
            print(eval("this") === undefined && (()=>eval("this"))() === undefined);
            print((0,eval)("this") === globalThis);"#),
        ],
        "true\ntrue\ndefault\ntrue\n10,2,default,x\ntrue,true,false,1\ntrue\nfalse\nfalse\n2\ntrue\ntrue\n",
        Outcome::Normal,
    );
}

#[test]
fn namespace_index_keys_keep_their_identity() {
    run(
        &[(
            "a",
            r#"import * as ns from 'a';
         export { x as '10', x as '2' }; const x=17;
         let proxy = new Proxy(ns,{ ownKeys: Reflect.ownKeys });
         print(Object.keys(proxy).join(','));
         print(Object.assign([],ns).length);
         print(Object.assign(new Uint8Array(11), ns)[2]);
         let child = Object.create(ns, {2:{value:5,enumerable:true}});
         let keys = []; for(let k in child)keys.push(k); print(keys.join(','));"#,
        )],
        "10,2\n11\n17\n2,10\n",
        Outcome::Normal,
    );
}

#[test]
fn large_reverse_ordered_namespace() {
    let mut source = String::from("import * as ns from 'wide';const x=1;");
    for i in (0..1200).rev() {
        source.push_str(&format!("export {{x as value{i:04}}};"));
    }
    source.push_str("let k=Object.keys(ns);print(k.length);print(k[0]);print(k[1199]);");
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost::default();
    let graph = Graph(&[("wide", &source)]);
    assert_eq!(
        e.run_module(&mut h, &graph, 0, 4_000_000),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "1200\nvalue0000\nvalue1199\n");
}

#[test]
fn async_dependencies() {
    run(
        &[
            ("a", "import 'b';import 'c';print('a')"),
            ("b", "print('b');await 1;print('B')"),
            ("c", "print('c');await 2;print('C')"),
        ],
        "b\nc\nB\nC\na\n",
        Outcome::Normal,
    );
    run(
        &[
            ("a", "import 'b';import 'd';print('a')"),
            ("b", "import 'c';print('b');await 0;print('B')"),
            ("c", "import 'b';print('c');await 0;print('C')"),
            ("d", "import 'c';print('d')"),
        ],
        "c\nC\nb\nB\nd\na\n",
        Outcome::Normal,
    );
    run(
        &[
            ("a", "import 'b';import 'c';print('a')"),
            ("c", "await 1;print('c')"),
            ("b", "await Promise.reject(1)"),
        ],
        "c\n",
        Outcome::Threw,
    );
}

#[test]
fn module_can_await_a_later_task() {
    let (_, mut engine) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost::default();
    let src = [
        ("main", "import {x} from 'dep';print(x);"),
        (
            "dep",
            "export let x=await new Promise(r=>{globalThis.finish=r});",
        ),
    ];
    assert_eq!(
        engine.run_module(&mut h, &Graph(&src), 0, 10000),
        Ok(Outcome::Normal)
    );
    assert!(engine.result().unwrap().object().is_some());
    assert!(h.out.is_empty());
    assert_eq!(
        engine.run_script(&mut h, b"finish(42)", 10000),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "42\n");
}

#[test]
fn abrupt_modules_stop_unvisited_importers() {
    run(
        &[
            ("entry", "import 'a';import 'c';print('entry')"),
            ("a", "import 'b';await 1"),
            ("b", "throw 1"),
            ("c", "print('c')"),
        ],
        "",
        Outcome::Threw,
    );
    run(
        &[
            ("entry", "import 'a';import 'b';print('entry')"),
            ("a", "await 1;print('a')"),
            ("b", "throw 1"),
        ],
        "a\n",
        Outcome::Threw,
    );
}

#[test]
fn ready_ancestors_run_in_postorder() {
    run(
        &[
            ("entry", "import 'a';import 'b';print('entry')"),
            ("a", "import 'c';print('a')"),
            (
                "c",
                "import 'leaf';print('c');Promise.resolve().then(()=>print('job'))",
            ),
            ("b", "import 'leaf';print('b')"),
            ("leaf", "await 0;print('leaf')"),
        ],
        "leaf\nc\na\nb\nentry\njob\n",
        Outcome::Normal,
    );
}

#[test]
fn external_resolution_does_not_restart_aborted_importers() {
    for cancel in [false, true] {
        let (_, mut e) = engine(Opts::default());
        let mut h = TestHost::default();
        let graph = Graph(&[
            ("entry", "import 'a';import 'b';print('entry')"),
            ("a", "await new Promise(r=>{ globalThis.finish=r });"),
            (
                "b",
                if cancel {
                    "print('cancel');while(true){}"
                } else {
                    "throw 1"
                },
            ),
        ]);
        h.cancel_after_lines = cancel.then_some(1);
        let mut out = e.run_module(&mut h, &graph, 0, 100000);
        while out == Ok(Outcome::Suspended) {
            out = e.resume(&mut h, 10000);
        }
        assert_eq!(
            out,
            if cancel {
                Err(Termination::Cancelled)
            } else {
                Ok(Outcome::Threw)
            }
        );
        h.cancel_after_lines = None;
        h.cancel = false;
        h.out.clear();
        assert_eq!(
            e.run_script(&mut h, b"finish()", 10000),
            Ok(Outcome::Normal)
        );
        assert!(h.out.is_empty());
    }
}

#[test]
fn early_synchronous_failure_wins_over_pending_sibling() {
    run(
        &[
            ("entry", "import 'a';import 'b';print('entry')"),
            ("a", "import 'leaf';throw 1"),
            ("leaf", "await 0"),
            ("b", "await new Promise(()=>{})"),
        ],
        "",
        Outcome::Threw,
    );
}

#[test]
fn cancelling_during_jobs_after_throw_drops_earlier_waiters() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost {
        cancel_after_lines: Some(1),
        ..TestHost::default()
    };
    let graph = Graph(&[
        ("entry", "import 'c';import 'x';import 'b'"),
        ("c", "import 'a';print('c')"),
        ("a", "await new Promise(r=>{globalThis.finish=r})"),
        ("x", "await 0;print('cancel');while(true){}"),
        ("b", "throw 1"),
    ]);
    let mut out = e.run_module(&mut h, &graph, 0, 10000);
    while out == Ok(Outcome::Suspended) {
        out = e.resume(&mut h, 10000);
    }
    assert_eq!(out, Err(Termination::Cancelled));
    h.cancel_after_lines = None;
    h.cancel = false;
    h.out.clear();
    assert_eq!(
        e.run_script(&mut h, b"finish()", 10000),
        Ok(Outcome::Normal)
    );
    assert!(h.out.is_empty());
}
