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
