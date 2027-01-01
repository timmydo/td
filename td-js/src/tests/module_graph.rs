use super::run::{engine, Opts, TestHost};
use crate::{Begun, ModuleLoader, Outcome, Termination};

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
fn compiler_and_installed_code_stay_under_the_enclosing_limit() {
    let realm = td_alloc::Budget::new(12 << 20).unwrap();
    let baseline = realm.used();
    {
        let heap = realm.child(4 << 20).unwrap();
        let mut vm = crate::Engine::with_compiler_budget(
            &heap,
            &realm,
            super::run::options(Opts::default()),
        )
        .unwrap();
        let mut h = TestHost::default();
        let before = realm.used() - heap.used();
        let script = format!("function digit(){{{}return 42}}", ";".repeat(20000));
        assert_eq!(
            vm.run_script(&mut h, script.as_bytes(), 1_000_000),
            Ok(Outcome::Normal)
        );
        // The large syntax tree was discarded. Source stays with the closure.
        let retained = realm.used() - heap.used() - before;
        assert!(
            retained >= script.len() && retained < 256 << 10,
            "{retained}"
        );
        let pressure = heap
            .charge(heap.limit() - heap.used() - (512 << 10))
            .unwrap();
        let source = format!("{}print(digit())", ";".repeat(20000));
        let graph = Graph(&[("main", &source)]);
        assert_eq!(
            vm.run_module(&mut h, &graph, 0, 1_000_000),
            Ok(Outcome::Normal)
        );
        assert_eq!(h.out, "42\n");
        drop(pressure);

        let _full = realm.charge(realm.limit() - realm.used()).unwrap();
        assert_eq!(
            vm.run_script(&mut h, script.as_bytes(), 1_000_000),
            Err(Termination::OutOfMemory)
        );
    }
    assert_eq!(realm.used(), baseline);
}

#[test]
fn pressure_from_large_script_buffers_ends_at_installation() {
    for source in [
        format!("{}function f(){{return 42}}", ";".repeat(40000)),
        format!("eval('{}function f(){{return 42}}')", ";".repeat(40000)),
        format!("var f=Function('{}return 42')", ";".repeat(40000)),
    ] {
        let (b, mut vm) = engine(Opts {
            budget: 16 << 20,
            ..Opts::default()
        });
        let before = b.used();
        let mut h = TestHost::default();
        assert_eq!(
            vm.run_script(&mut h, source.as_bytes(), 1_000_000),
            Ok(Outcome::Normal)
        );
        assert!(
            b.used() < before + (1 << 20),
            "retained {} bytes",
            b.used() - before
        );
        assert_eq!(
            vm.run_script(&mut h, b"f()===42", 1000),
            Ok(Outcome::Normal)
        );
        assert_eq!(vm.result().unwrap().as_bool(), Some(true));
    }
}

#[test]
fn large_module_releases_parse_storage_without_losing_linked_code() {
    let (b, mut vm) = engine(Opts {
        budget: 16 << 20,
        ..Opts::default()
    });
    let before = b.used();
    let source = format!(
        "{}export function digit(){{return /[0-9]/.test('1')}}",
        ";".repeat(40000)
    );
    let graph = Graph(&[
        (
            "main",
            "import {digit} from 'lib';print(digit());print(digit.toString())",
        ),
        ("lib", &source),
    ]);
    let mut h = TestHost::default();
    assert_eq!(
        vm.run_module(&mut h, &graph, 0, 1_000_000),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "true\nfunction digit(){return /[0-9]/.test('1')}\n");
    assert!(
        b.used() < before + (1 << 20),
        "retained {} bytes",
        b.used() - before
    );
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
fn an_engine_says_whether_its_last_script_or_module_began() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost::default();
    assert_eq!(e.begun(), Begun::No);
    for (src, begun) in [
        (&[("a", "1")][..], Begun::Yes),
        (&[("a", "throw 1")], Begun::Yes),
        (&[("a", ")")], Begun::No),
        (&[("a", "import 'b'")], Begun::Unresolved),
        (
            &[("a", "import 'b'"), ("b", "import 'c'")],
            Begun::Unresolved,
        ),
        (&[("a", "import 'b'"), ("b", ")")], Begun::No),
        (&[("a", "import {x} from 'b'"), ("b", "")], Begun::No),
    ] {
        e.run_module(&mut h, &Graph(src), 0, 10000).unwrap();
        assert_eq!(e.begun(), begun, "{src:?}");
    }
    for (src, begun) in [("1", Begun::Yes), (")", Begun::No), ("throw 1", Begun::Yes)] {
        e.run_script(&mut h, src.as_bytes(), 10000).unwrap();
        assert_eq!(e.begun(), begun, "{src}");
    }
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

#[test]
fn import_requests_are_host_tasks() {
    let mut h = TestHost {
        imports: true,
        ..Default::default()
    };
    let graph = Graph(&[
        ("main", "print('main');import('lib').then(m=>print(m.x));"),
        ("lib", "print('lib');export let x=await 42;"),
        ("other", "export {x} from 'lib'"),
    ]);
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Default::default()
    });
    assert_eq!(e.run_module(&mut h, &graph, 0, 10000), Ok(Outcome::Normal));
    assert_eq!(h.out, "main\n");
    let (from, s) = e.pending_import().unwrap().unwrap();
    assert_eq!(from, Some(0));
    assert!(s.units().eq("lib".encode_utf16()));
    assert_eq!(
        e.run_import(&mut h, &graph, Some(1), 10000),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "main\nlib\n42\n");
    let code = br#"import('lib').then(m=>print(m.x));
        import('other').then(m=>print(m.x));
        import('missing').catch(e=>print(e instanceof TypeError));
        import({toString(){throw 7}}).catch(print);"#;
    assert_eq!(e.run_script(&mut h, code, 10000), Ok(Outcome::Normal));
    for id in [Some(1), Some(2), None] {
        assert_eq!(e.run_import(&mut h, &graph, id, 10000), Ok(Outcome::Normal));
    }
    assert!(e.pending_import().unwrap().is_none());
    assert_eq!(h.out, "main\nlib\n42\n7\n42\n42\ntrue\n");
}

#[test]
fn cancelled_import_refusal_skips_reactions() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost {
        imports: true,
        ..Default::default()
    };
    let script = b"import('a').catch(()=>print('unexpected')); import('b').catch(()=>print('b'))";
    assert_eq!(e.run_script(&mut h, script, 1000), Ok(Outcome::Normal));
    h.cancel = true;
    assert_eq!(
        e.run_import(&mut h, &Graph(&[]), None, 1000),
        Err(Termination::Cancelled)
    );
    h.cancel = false;
    assert_eq!(
        e.run_import(&mut h, &Graph(&[]), None, 1000),
        Ok(Outcome::Normal)
    );
    assert!(e.pending_import().unwrap().is_none());
    assert_eq!(h.out, "b\n");
    e.heap().verify().unwrap();
}

#[test]
fn denied_and_failed_imports_settle_once() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost::default();
    let script = b"import('a').catch(e=>print(e instanceof TypeError));";
    assert_eq!(e.run_script(&mut h, script, 10000), Ok(Outcome::Normal));
    assert_eq!(h.out, "true\n");
    assert!(e.pending_import().unwrap().is_none());
    h.imports = true;
    let graph = Graph(&[
        ("broken", "print('broken'); throw 17"),
        ("missing", "import 'absent';"),
        ("badSyntax", "export class"),
        ("async", "print('async');await 1;throw 23"),
    ]);
    for id in [0, 0, 1, 2, 3, 3] {
        let script = b"import('m').catch(e=>print(e instanceof SyntaxError ? 'syntax' : e))";
        assert_eq!(e.run_script(&mut h, script, 10000), Ok(Outcome::Normal));
        let mut out = e.run_import(&mut h, &graph, Some(id), 1).unwrap();
        while out == Outcome::Suspended {
            out = e.resume(&mut h, 1).unwrap();
        }
        assert_eq!(out, Outcome::Normal);
    }
    assert_eq!(
        h.out,
        "true\nbroken\n17\n17\nsyntax\nsyntax\nasync\n23\n23\n"
    );
}

#[test]
fn importing_from_an_exported_function_uses_its_defining_url() {
    let mut h = TestHost {
        imports: true,
        ..Default::default()
    };
    let graph = Graph(&[
        ("main", "import {load} from 'lib';globalThis.load=load"),
        ("lib", "export function load(){return import('later')}"),
        ("later", "export const x = 8;"),
    ]);
    let (_, mut e) = engine(Opts::default());
    assert_eq!(e.run_module(&mut h, &graph, 0, 10000), Ok(Outcome::Normal));
    assert_eq!(
        e.run_script(&mut h, b"load().then(m=>print(m.x))", 10000),
        Ok(Outcome::Normal)
    );
    assert_eq!(e.pending_import().unwrap().unwrap().0, Some(1));
    assert_eq!(
        e.run_import(&mut h, &graph, Some(2), 10000),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "8\n");
}

#[test]
fn cached_failures_and_ambiguous_stars() {
    let graph = Graph(&[
        ("bad", "throw 7"),
        ("link", "import {x} from 'bad'"),
        ("effect", "print(1)"),
        ("ordered", "import 'effect';import 'bad';print(2)"),
        ("a", "import 'b';throw 9"),
        ("b", "import 'a'"),
        ("amb", "export * from 'x';export * from 'y'"),
        ("x", "export let k=2"),
        ("y", "export let k=3"),
        ("third", "export * from 'amb';export * from 'x'"),
        ("missing", "import {k} from 'third'"),
    ]);
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Default::default()
    });
    let mut h = TestHost {
        imports: true,
        ..Default::default()
    };
    for id in [0, 1, 3, 3, 4, 5, 6, 10] {
        assert_eq!(
            e.run_script(
                &mut h,
                b"import('m').catch(e=>print(e instanceof SyntaxError ? 'syntax' : e))",
                10000
            ),
            Ok(Outcome::Normal)
        );
        assert_eq!(
            e.run_import(&mut h, &graph, Some(id), 10000),
            Ok(Outcome::Normal)
        );
    }
    assert_eq!(h.out, "7\nsyntax\n1\n7\n7\n9\n9\nsyntax\n");
}

#[test]
fn cancelled_import_owns_only_its_new_requests() {
    for asynchronous in [false, true] {
        let graph = Graph(&[
            ("child", "print('child')"),
            (
                "main",
                if asynchronous {
                    "import 'child';await 1;print('cancel');while(true){}"
                } else {
                    "import 'child';import('discard');print('cancel');while(true){}"
                },
            ),
        ]);
        let (_, mut e) = engine(Opts::default());
        let mut h = TestHost {
            imports: true,
            ..Default::default()
        };
        assert_eq!(
            e.run_script(
                &mut h,
                b"import('main');import('child').then(()=>print('ok'))",
                10000
            ),
            Ok(Outcome::Normal)
        );
        h.cancel_after_lines = Some(2);
        assert_eq!(
            e.run_import(&mut h, &graph, Some(1), 100000),
            Err(Termination::Cancelled)
        );
        h.cancel_after_lines = None;
        h.cancel = false;
        assert!(e.pending_import().unwrap().is_some());
        assert_eq!(
            e.run_import(&mut h, &graph, Some(0), 10000),
            Ok(Outcome::Normal)
        );
        assert!(e.pending_import().unwrap().is_none());
        assert_eq!(
            e.run_script(&mut h, b"import('main').catch(()=>print('failed'))", 10000),
            Ok(Outcome::Normal)
        );
        assert_eq!(
            e.run_import(&mut h, &graph, Some(1), 10000),
            Ok(Outcome::Normal)
        );
        assert_eq!(h.out, "child\ncancel\nok\nfailed\n");
    }
}

#[test]
fn cached_dependencies_remain_available_beyond_a_thousand_modules() {
    let mut sources = vec![("unused", ""); 1025];
    sources[0] = ("async", "await 1");
    sources[1024] = ("extra", "import 'async';print('ran')");
    let graph = Graph(&sources);
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost {
        imports: true,
        ..Default::default()
    };
    for id in 0..1024 {
        assert_eq!(e.run_module(&mut h, &graph, id, 10000), Ok(Outcome::Normal));
    }
    assert_eq!(
        e.run_script(
            &mut h,
            b"import('extra').catch(e=>print(e instanceof RangeError))",
            10000
        ),
        Ok(Outcome::Normal)
    );
    assert_eq!(
        e.run_import(&mut h, &graph, Some(1024), 10000),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "ran\n");
}

#[test]
fn failed_cycle_aborts_earlier_waiters_and_keeps_original_throw() {
    for cached in [false, true] {
        let graph = Graph(&[
            ("slow", "await new Promise(r=>globalThis.finish=r)"),
            ("entry", "import 'a';import 'bad';print('entry')"),
            ("a", "import 'slow';import 'entry';print('a')"),
            ("bad", "throw 9"),
        ]);
        let (_, mut e) = engine(Opts::default());
        let mut h = TestHost {
            imports: true,
            ..Default::default()
        };
        assert_eq!(e.run_module(&mut h, &graph, 0, 10000), Ok(Outcome::Normal));
        if cached {
            assert_eq!(e.run_module(&mut h, &graph, 3, 10000), Ok(Outcome::Threw));
        }
        for entry in [1, 1, 2] {
            assert_eq!(
                e.run_module(&mut h, &graph, entry, 10000),
                Ok(Outcome::Threw)
            );
            assert_eq!(e.result().unwrap().as_number(), Some(9.0));
        }
        assert_eq!(
            e.run_script(&mut h, b"finish()", 10000),
            Ok(Outcome::Normal)
        );
        assert!(h.out.is_empty());
    }
}

#[test]
fn realm_cache_can_be_released_without_enabling_dynamic_imports() {
    struct Shared;
    impl ModuleLoader for Shared {
        fn source(&self, _: usize) -> Option<&[u8]> {
            Some(b"print('body');import('./refused').catch(()=>print('denied'))")
        }
        fn url(&self, _: usize) -> Option<&str> {
            None
        }
        fn resolve(&self, _: usize, _: &[u16]) -> Option<usize> {
            None
        }
        fn shared(&self) -> bool {
            true
        }
    }
    let (_, mut e) = engine(Opts::default());
    let mut host = TestHost::default();
    for id in [0, 1, 0] {
        assert_eq!(
            e.run_module(&mut host, &Shared, id, u64::MAX),
            Ok(Outcome::Normal)
        );
        assert!(e.pending_import().unwrap().is_none());
    }
    assert_eq!(host.out, "body\ndenied\nbody\ndenied\n");
    e.retain_modules(|id| id == 1).unwrap();
    host.out.clear();
    assert_eq!(
        e.run_module(&mut host, &Shared, 1, u64::MAX),
        Ok(Outcome::Normal)
    );
    assert!(host.out.is_empty());
    assert_eq!(
        e.run_module(&mut host, &Shared, 0, u64::MAX),
        Ok(Outcome::Normal)
    );
    assert_eq!(host.out, "body\ndenied\n");
}

#[test]
fn classic_dynamic_import_keeps_the_defining_script_referrer() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost {
        imports: true,
        ..Default::default()
    };
    assert_eq!(
        e.run_script_at(
            &mut h,
            b"function get(){eval(\"import('item')\")}",
            Some(123),
            u64::MAX
        ),
        Ok(Outcome::Normal)
    );
    assert_eq!(
        e.run_script_at(&mut h, b"get()", Some(456), u64::MAX),
        Ok(Outcome::Normal)
    );
    let (id, name) = e.pending_import().unwrap().unwrap();
    assert_eq!(id, Some(123));
    assert!(name.units().eq("item".encode_utf16()));
}

#[test]
/// ECMA-262 sec-evaluate-import-call, including source-phase imports
/// and deferred evaluation proposals under the JavaScript-only host.
fn dynamic_import_options_and_phases() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost {
        imports: true,
        ..Default::default()
    };
    let script = br#"
        let src={toString(){print('spec');return 'lib'}};
        function opts(){print('options');return {get with(){print('get');return {}}}}
        import(src,opts(),).then(m=>print(m.x));
        import.source('fresh').catch(e=>print(e.name));
        import.defer('lib').catch(e=>print(e.name));
        import.defer({toString(){throw 'defer'}}).catch(print);
        import('lib',{with:{get bad(){throw 7}}}).catch(print);
        import('lib',{with:{type:'text'}}).catch(e=>print(e.name));
    "#;
    assert_eq!(e.run_script(&mut h, script, 10000), Ok(Outcome::Normal));
    assert_eq!(
        h.out,
        "options\nspec\nget\nSyntaxError\nTypeError\ndefer\n7\nTypeError\n"
    );
    let graph = Graph(&[
        ("lib", "print('body'); export let x=3;"),
        ("fresh", "print('unexpected')"),
    ]);
    let (_, name) = e.pending_import().unwrap().unwrap();
    assert!(name.units().eq("lib".encode_utf16()));
    assert_eq!(
        e.run_import(&mut h, &graph, Some(0), 10000),
        Ok(Outcome::Normal)
    );
    assert!(e.pending_import().unwrap().is_none());
    assert!(h.out.ends_with("body\n3\n"));
}
