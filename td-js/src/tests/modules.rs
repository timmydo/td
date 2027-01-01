use super::{budget, options};
use crate::{parse_module, parse_script, Ast, ExportBinding, Kind, ParseErrorKind, Scratch};
fn parse(src: &str) -> Result<Ast, ParseErrorKind> {
    let b = budget();
    let mut ast = Ast::new(&b).unwrap();
    let mut scratch = Scratch::new(&b).unwrap();
    let root = parse_module(src.as_bytes(), &options(false), &mut ast, &mut scratch)
        .map_err(|e| e.kind)?;
    assert!(matches!(
        ast.node(root).unwrap().kind,
        Kind::Script { strict: true, .. }
    ));
    Ok(ast)
}

#[test]
fn a_large_tree_fits_alongside_live_module_sources_and_can_be_reused() {
    let b = td_alloc::Budget::new(2560 << 10).unwrap();
    let before = b.used();
    let mut ast = Ast::new(&b).unwrap();
    let mut scratch = Scratch::new(&b).unwrap();
    let many = ";".repeat(40_000);
    let root = parse_module(many.as_bytes(), &options(false), &mut ast, &mut scratch).unwrap();
    let Kind::Script { body, .. } = ast.node(root).unwrap().kind else {
        panic!()
    };
    assert_eq!(ast.len(), 40_001);
    for (i, &id) in ast.list(body).iter().enumerate() {
        let node = ast.node(id).unwrap();
        assert_eq!(node.span.start as usize, i);
        assert_eq!(node.span.end as usize, i + 1);
    }
    let old = b.used();
    parse_script(b"1", &options(false), &mut ast, &mut scratch).unwrap();
    assert!(ast.node(root).is_none());
    assert_eq!(ast.nodes.iter().count(), ast.len());
    let root2 = parse_module(many.as_bytes(), &options(false), &mut ast, &mut scratch).unwrap();
    assert_eq!(root, root2);
    assert!(b.used() <= old + 4096);
    drop((ast, scratch));
    assert_eq!(b.used(), before);
}

#[test]
fn an_interrupted_parse_can_reuse_both_full_and_partial_node_blocks() {
    let b = td_alloc::Budget::new(2 << 20).unwrap();
    let mut ast = Ast::new(&b).unwrap();
    let mut scratch = Scratch::new(&b).unwrap();
    let source = ";".repeat(8_300);
    let pressure = b.charge(b.limit() - b.used() - (160 << 10)).unwrap();
    let err = parse_module(source.as_bytes(), &options(false), &mut ast, &mut scratch).unwrap_err();
    assert_eq!(err.kind, ParseErrorKind::OutOfMemory);
    assert!(ast.len() > 1024);
    drop(pressure);
    let root = parse_module(source.as_bytes(), &options(false), &mut ast, &mut scratch).unwrap();
    assert_eq!(ast.len(), 8301);
    assert_eq!(ast.node(root).unwrap().span.end as usize, source.len());
    parse_script(b"", &options(false), &mut ast, &mut scratch).unwrap();
    assert_eq!(ast.nodes.iter().count(), 1);
    assert!(ast.nodes.get_mut(1024).is_none());
}

#[test]
fn static_attributes_name_their_feature() {
    let err = parse("import 'a' with {}").err().unwrap();
    assert_eq!(
        err,
        ParseErrorKind::NotSupported(crate::Feature::ImportAttributes)
    );
    assert!(err.message().ends_with("not supported yet"));
}

#[test]
fn static_linkage() {
    let src = r#"import "./effect";
        import main, {x as other, "z-z" as z, default as again} from "./lib";
        import * as ns from "./lib";
        export {later as "new-name", other};
        export {default as via} from "./lib";
        export * as api from "./api"; export * from "./all";
        export const {x,y:[a,...rest]}=ns;
        export async function f(){return await main()}
        export class C{} export var first, second;
        const later = import.meta;
        export default await f();"#;
    let ast = parse(src).unwrap();
    let m = ast.module().unwrap();
    let name = |a| String::from_utf16(ast.atom(a)).unwrap();
    assert_eq!(
        m.requests().iter().copied().map(name).collect::<Vec<_>>(),
        ["./effect", "./lib", "./lib", "./lib", "./api", "./all"]
    );
    assert_eq!(
        m.imports()
            .iter()
            .map(|i| name(i.local))
            .collect::<Vec<_>>(),
        ["main", "other", "z", "again", "ns"]
    );
    assert_eq!(m.imports().last().unwrap().name, None);
    let mut names = m
        .exports()
        .iter()
        .filter_map(|e| e.name.map(name))
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        [
            "C", "a", "api", "default", "f", "first", "new-name", "other", "rest", "second", "via",
            "x"
        ]
    );
    assert!(m
        .exports()
        .iter()
        .any(|e| matches!(e.binding, ExportBinding::Star(_))));
    assert!(ast.nodes.iter().any(|n| matches!(n.kind, Kind::ImportMeta)));
}

#[test]
fn module_errors_and_goals() {
    for src in [
        "import x from 'm'; let x",
        "var x; import { x } from 'm'",
        "import {default} from 'm'",
        "import {'s'} from 'm'",
        "import {x as await} from 'm'",
        "import * from 'm'",
        "export {x}",
        "export {a}; {let a;}",
        r"import.\u006deta",
        "export { 'x' as y }; const x=1",
        "export {x as y}; export {x as 'y'};let x",
        "export default 1; export default 2;",
        "export { '\\ud800' as x } from 'm'",
        "export {x as '\\ud800'} from 'm'",
        "export if(true){}",
        "export async\nfunction f(){}",
        "export let await;",
        "function f(){let await;}",
        "function f(){import 'm'}",
        "{export let a}",
        "return 0",
        "with({}){}",
        "<!-- x",
        "function f(){} function f(){}",
        "function f(){} var f",
        "let x; export default function x(){}",
        "export function f(a,a){}",
        "export default class await{}",
        "import.meta = 1",
        "import.meta++",
        "import.other",
    ] {
        assert!(parse(src).is_err(), "{src}");
    }
    for src in [
        "export {a}; {var a;}",
        "export default function(){}",
        "export default function* g(){} export {g}",
        "export default async function*(){}",
        "export default class {}",
        "export default class C{} export {C}",
        "export default (function named(){})",
        "for await (const x of []){}",
        "import {default as thing} from 'mod'; export {thing as default}",
        "export {} from 'x'; export * from 'x';",
        "import {await as x} from 'y'",
    ] {
        assert!(parse(src).is_ok(), "{src}");
    }
    let b = budget();
    let mut a = Ast::new(&b).unwrap();
    let mut s = Scratch::new(&b).unwrap();
    parse_module(b"export let x;", &options(false), &mut a, &mut s).unwrap();
    assert!(parse_script(b"import 'x';", &options(false), &mut a, &mut s).is_err());
    assert!(a.module().is_none());
    parse_script(b"let await=1;", &options(false), &mut a, &mut s).unwrap();
}
