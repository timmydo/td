use super::*;
use crate::script::{check_response, classify, Kind, Mode, Refusal};

#[test]
fn element_classification_keeps_execution_separate_from_policy() {
    let doc = td_html::document::parse(
        r#"
        <script></script>
        <script type='' language=vbscript async></script>
        <script type=' TEXT/JavaScript1.5 ' src=' a ' async></script>
        <script language='JavaScript' src='b' crossorigin></script>
        <script src='c' crossorigin='USE-CREDENTIALS'></script>
        <script type='MODULE' nomodule async></script>
        <script type=module src='d' nomodule for=other event=bad></script>
        <script type=module src='e' crossorigin='unknown'></script>
        <script type=module src='f' crossorigin=use-credentials></script>
        <script type=' MODULE '></script>
        <script type=' '></script>
        <script src='&#11;'></script>
        <script src='x' nomodule></script>
        <script language='javascript '></script>
        <script language=' javascript'></script>
        <math><script src='m'></script></math>
        <script type='text/javascript;charset=utf-8'></script>
        <script src=' '></script>
        <script type=module src=''></script>
        <script language=vbscript></script>
        <script nomodule></script>
        <script type=importmap></script>
        <script type=application/json></script>
        <svg><script src='g'/></svg>
        <template><script>0</script></template>
    "#,
    )
    .unwrap();
    let elements: Vec<_> = dom::descendants(&doc, doc.root())
        .filter_map(|(_, node)| classify(node.element()?))
        .map(|s| (s.kind, s.src, s.mode, s.asynchronous))
        .collect();
    use Kind::{Classic, Module};
    use Mode::{Anonymous, NoCors, UseCredentials};
    assert_eq!(
        elements,
        [
            (Classic, None, NoCors, false),
            (Classic, None, NoCors, false),
            (Classic, Some("a"), NoCors, true),
            (Classic, Some("b"), Anonymous, false),
            (Classic, Some("c"), UseCredentials, false),
            (Module, None, Anonymous, true),
            (Module, Some("d"), Anonymous, false),
            (Module, Some("e"), Anonymous, false),
            (Module, Some("f"), UseCredentials, false),
        ]
    );
}

#[test]
fn classification_never_adds_automatic_requests_or_module_evaluation() {
    let mut h = Clock::default();
    let mut s = load(
        r#"<p id=x>.</p>
       <script type=module>throw 1</script>
       <script src=x>throw 2</script>
       <script src=''>throw 3</script>
       <script nomodule>throw 4</script>
       <script for=other event=onload>throw 5</script>
       <script for=window event=onclick>throw 6</script>
       <script for=' Window ' event=' Onload() '>let loaded=true</script>
       <script for=window event=onload>if (!loaded) throw 7</script>
       <script type=' text/javascript '>document.getElementById('x').textContent='ran'</script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    assert!(s.take_fetch().is_none());
    assert_timer_text(&mut s, "ran");
}

#[test]
fn external_mime_checks_preserve_the_classic_exception_only() {
    for kind in [Kind::Classic, Kind::Module] {
        for value in [
            "TeXt/JaVaScRiPt",
            "application/x-javascript; charset=utf-8",
            "\tTEXT/JSCRIPT \t; foo=1",
        ] {
            assert_eq!(
                check_response(
                    kind,
                    200,
                    [
                        ("Content-Type", value),
                        ("X-Content-Type-Options", "NOSNIFF")
                    ]
                ),
                Ok(())
            );
        }
        for value in [
            "image/svg+xml; charset=us-ascii",
            "VIDEO/quicktime",
            "audio/wav",
            "text/Csv",
        ] {
            assert_eq!(
                check_response(kind, 200, [("content-type", value)]),
                Err(Refusal::DisallowedType)
            );
        }
        for option in ["nosniff", "Nosniff, other", "", "unknown"] {
            assert_eq!(
                check_response(
                    kind,
                    200,
                    [
                        ("content-type", "text/plain"),
                        ("x-content-type-options", option)
                    ]
                ),
                Err(Refusal::DisallowedType)
            );
            assert_eq!(
                check_response(kind, 200, [("X-Content-Type-Options", option)]),
                Err(Refusal::DisallowedType)
            );
        }
        let expected = if kind == Kind::Classic {
            Ok(())
        } else {
            Err(Refusal::DisallowedType)
        };
        assert_eq!(check_response(kind, 200, []), expected);
        assert_eq!(
            check_response(kind, 200, [("content-type", "text/plain")]),
            expected
        );
    }
}

#[test]
fn ambiguous_and_partial_responses_fail_closed() {
    let script = ("content-type", "text/javascript");
    for kind in [Kind::Classic, Kind::Module] {
        for status in [204, 206, 302, 304, 400, 500] {
            assert_eq!(
                check_response(kind, status, [script]),
                Err(Refusal::Incomplete)
            );
        }
        assert_eq!(
            check_response(kind, 200, [script, ("Content-Range", "bytes 0-1/3")]),
            Err(Refusal::Incomplete)
        );
        for field in [
            script,
            ("CONTENT-TYPE", "image/png"),
            ("content-type ", "text/plain"),
            ("X-Test", "x\ny"),
        ] {
            assert_eq!(
                check_response(kind, 200, [script, field]),
                Err(Refusal::AmbiguousHeaders)
            );
        }
        for value in [
            "",
            "text/javascript,text/plain",
            "text/javascript; x=y, image/png",
            "text /javascript",
            "audio",
            "text/",
            "/js",
            "*/*",
            "text/*",
            "*/javascript",
            "text/javascript/other",
            "text/\u{000b}javascript",
        ] {
            assert_eq!(
                check_response(kind, 200, [("content-type", value)]),
                Err(Refusal::AmbiguousHeaders)
            );
        }
    }
}

#[test]
fn prepared_classics_accept_only_the_current_source_once() {
    let mut h = Clock::default();
    let memory = Budget::new(32 << 20).unwrap();
    let html = r#"<p id=x>.</p><base href='/a/'><base href='/b/'>
        <script>
            const x=document.getElementById('x');
            document.getElementById('a').addEventListener('error',()=>x.textContent='a');
        </script>
        <script id=a src=missing>throw 1</script>
        <script src=' supplied '></script>
        <script>x.textContent+='d'</script>"#;
    let mut prepared = Session::prepare_classics(html, &memory, &mut h, true)
        .unwrap()
        .unwrap();
    // It has no address to join one to.
    assert!(prepared.base().is_none());
    let (failed, reference) = prepared.next_source().unwrap();
    assert_eq!(reference, "missing");
    let expected = {
        let mut pending = prepared.pending_classics();
        let (node, src, pin, access) = pending.next().unwrap();
        assert!(access.is_none());
        assert_eq!((src, pin), ("supplied", None));
        assert!(pending.next().is_none());
        node
    };
    let (current, reference) = prepared.next_source().unwrap();
    assert_eq!(reference, "supplied");
    assert_eq!(current, expected);
    assert!(prepared.pending_classics().next().is_none());
    assert!(!prepared.supply(failed, "throw 2"));
    assert!(prepared.supply(
        current,
        "x.textContent+='b';Promise.resolve().then(()=>x.textContent+='c')"
    ));
    assert!(!prepared.supply(current, "throw 3"));
    assert!(prepared.next_source().is_none());
    let options = || EngineOptions {
        hash_key: [3, 4],
        stress: false,
        verify: true,
        print: false,
    };
    let mut session = prepared.start(options(), &mut h).unwrap();
    assert_eq!(session.errors(), 0);
    assert!(session.take_fetch().is_none());
    assert_timer_text(&mut session, "abcd");
    let stopped = Session::prepare_classics(html, &memory, &mut h, true)
        .unwrap()
        .unwrap();
    h.stop = true;
    assert!(matches!(
        stopped.start(options(), &mut h),
        Err(Termination::Cancelled)
    ));
}

#[test]
fn resource_errors_use_capture_and_target_only() {
    let mut host = Clock::default();
    let memory = Budget::new(32 << 20).unwrap();
    let html = r#"<p id=x>.</p>
        <script>
            const x=document.getElementById('x');
            window.addEventListener('error',()=>x.textContent+='c',true);
            document.addEventListener('error',()=>x.textContent+='oops');
            window.addEventListener('error',()=>x.textContent+='oops');
            for(const id of ['a','b']){
                const elem=document.getElementById(id);
                elem.addEventListener('error',e=>{
                    if(!e.isTrusted || e.composed || (id==='b' && e.composedPath().length!==1))throw 2;
                    if(!e.bubbles && !e.cancelable && e.target===elem) x.textContent+=id;
                });
                if(id==='b')elem.parentNode.removeChild(elem);
            }
        </script>
        <script id=a src=missing></script>
        <script id=b src=detached></script>"#;
    let mut queue = Session::prepare_classics(html, &memory, &mut host, true)
        .unwrap()
        .unwrap();
    let (id, _) = queue.next_source().unwrap();
    let hold = memory.charge(memory.limit() - memory.used()).unwrap();
    assert!(!queue.supply(id, "throw 1"));
    drop(hold);
    let mut session = queue
        .start(
            EngineOptions {
                hash_key: [5, 6],
                stress: false,
                verify: false,
                print: false,
            },
            &mut host,
        )
        .unwrap();
    assert_eq!(session.errors(), 0);
    assert_timer_text(&mut session, ".cab");
}

#[test]
fn inline_modules_and_classics_share_a_document() {
    let mut host = Clock::default();
    let memory = Budget::new(32 << 20).unwrap();
    let html = r#"<p id=x></p>
      <script>const output=document.getElementById('x');output.textContent='a'</script>
      <script type=module>
        if(this!==undefined || import.meta.url!=='https://app.test/path') throw 1;
        const hidden=await Promise.resolve('b');
        export function add(){output.textContent+=hidden}
        add();
        document.addEventListener('DOMContentLoaded',add);
      </script>
      <script type=module>import './refused';output.textContent+='no'</script>
      <script type=module>await 0;throw 1</script>
      <script type=module>const hidden='c';output.textContent+=hidden</script>
      <script>if(typeof hidden==='undefined')output.textContent+='d'</script>"#;
    let prepared =
        Session::prepare_scripts(html, &memory, &mut host, true, "https://app.test/path")
            .unwrap()
            .unwrap();
    assert!(!prepared.has_external());
    let mut session = prepared
        .start(
            EngineOptions {
                hash_key: [7, 8],
                stress: false,
                verify: true,
                print: false,
            },
            &mut host,
        )
        .unwrap();
    assert_eq!(session.errors(), 2);
    assert_timer_text(&mut session, "abcdb");
}

#[test]
fn pending_module_does_not_hold_load_or_own_later_errors() {
    let mut host = Clock::default();
    assert!(host.allow_dynamic_import());
    let memory = Budget::new(32 << 20).unwrap();
    let html = r#"<p id=x></p>
        <script type=module>
          const x=document.getElementById('x');
          import('./later').catch(()=>x.textContent+='a');
          document.addEventListener('DOMContentLoaded',()=>x.textContent+='c');
          await new Promise((_,reject)=>setTimeout(()=>reject(1),0))
            .finally(()=>x.textContent+='d')
        </script>
        <script>document.getElementById('x').textContent+='b'</script>"#;
    let mut session =
        Session::prepare_scripts(html, &memory, &mut host, false, "https://app.test/")
            .unwrap()
            .unwrap()
            .start(
                EngineOptions {
                    hash_key: [7, 8],
                    stress: false,
                    verify: true,
                    print: false,
                },
                &mut host,
            )
            .unwrap();
    assert_eq!(session.errors(), 0);
    assert_timer_text(&mut session, "abc");
    host.ms = 100;
    assert!(session.run_due_timer(&mut host).unwrap());
    assert_timer_text(&mut session, "abcd");
    assert_eq!(session.errors(), 0);
}

#[test]
fn module_queue_requires_explicit_admission() {
    let mut h = Clock::default();
    let memory = Budget::new(32 << 20).unwrap();
    for html in [
        "<script type=module src=x>throw 1</script>",
        "<script type=module async>throw 1</script>",
        "<template><script type=module>throw 1</script></template>",
        "<script type=module>throw 1</script><meta http-equiv=content-security-policy>",
    ] {
        assert!(
            Session::prepare_scripts(html, &memory, &mut h, true, "https://app.test/")
                .unwrap()
                .is_none()
        );
    }
    let html = "<script type=module>throw 1</script>";
    assert!(Session::prepare_classics(html, &memory, &mut h, true)
        .unwrap()
        .is_none());
}

#[test]
fn page_module_graph_survives_loader_drop() {
    struct Graph([std::string::String; 2]);
    impl td_js::ModuleLoader for Graph {
        fn url(&self, _: usize) -> Option<&str> {
            None
        }
        fn source(&self, id: usize) -> Option<&[u8]> {
            self.0.get(id).map(|s| s.as_bytes())
        }
        fn resolve(&self, id: usize, request: &[u16]) -> Option<usize> {
            (id == 0 && request.iter().copied().eq("row".encode_utf16())).then_some(1)
        }
    }
    let mut p = page("<p id=x>before</p>", true);
    let mut h = Clock::default();
    let graph = Graph([
        "import {label} from 'row';document.getElementById('x').textContent=label".into(),
        "export const label=await new Promise(r=>globalThis.done=r)".into(),
    ]);
    let out = p.run_module(&mut h, &graph, 0, 1).unwrap();
    drop(graph);
    assert_eq!(out, Outcome::Suspended);
    assert_eq!(finish(&mut p, &mut h, out), Outcome::Normal);
    let id = by_id(p.document(), "x");
    assert_eq!(first(p.document(), id), "before");
    run(&mut p, "done('after')");
    assert_eq!(first(p.document(), id), "after");
}

#[derive(Default)]
struct Modules {
    requests: Vec<std::string::String>,
    cancel_after: Option<usize>,
}

use crate::script::Loss;
impl crate::script::ModuleSource for Modules {
    fn resolve(
        &mut self,
        from: Option<&str>,
        name: &str,
        entry: bool,
        url: &mut td_alloc::BudgetString,
    ) -> Result<(), Loss> {
        if entry {
            assert!(from.is_none());
        } else {
            assert!(name.starts_with("./"));
        }
        if name == "./from-classic" {
            assert_eq!(from, Some("https://app.test/pkg/classic"));
        }
        if name == "./main" && from.is_some() {
            assert!(matches!(
                from,
                Some("https://app.test/assets/leaf" | "https://app.test/assets/from-classic")
            ));
        }
        if name == "./leaf" {
            assert_eq!(from, Some("https://app.test/assets/main"));
        }
        url.try_push_str(name.trim_start_matches("./")).unwrap();
        Ok(())
    }
    fn fetch(
        &mut self,
        name: &str,
        url: &mut td_alloc::BudgetString,
        body: &mut td_alloc::BudgetString,
    ) -> Result<(), Loss> {
        self.requests.push(name.into());
        url.try_push_str("https://app.test/assets/").unwrap();
        url.try_push_str(if name == "redirect" { "direct" } else { name })
            .unwrap();
        let text = match name {
            "main" => {
                r#"export {n, inc} from './leaf';
                if (import.meta.url !== 'https://app.test/assets/main') throw 1;
                output.textContent += 'm';"#
            }
            "leaf" => {
                r#"import './main';
                export let n=await Promise.resolve(0);
                export function inc(){++n}
                output.textContent += 'l';"#
            }
            "direct"|"redirect"=>"if(import.meta.url!=='https://app.test/assets/direct')throw 1;output.textContent+='x'",
            "full" | "second" | "third" | "fourth" | "fifth"=>{body.try_push_str(&" ".repeat(4<<20)).unwrap();return Ok(())},
            "large"=>{body.try_push_str(&" ".repeat((4<<20)+1)).unwrap();return Ok(())},
            "from-classic" => {
                r#"const m=await import('./main');
               if(m!==globalThis.ns) throw 2;
               m.inc();
               export const result=m.n"#
            }
            "parent" => "import './child';throw 42",
            "child" => "import './parent';import './absent'",
            "syntax" => "import './unreachable';const =",
            "throws" => "output.textContent+='t';throw 1",
            _ => return Err(Loss::Failed),
        };
        body.try_push_str(text).unwrap();
        Ok(())
    }
    fn fetch_classic(
        &mut self,
        name: &str,
        url: &mut td_alloc::BudgetString,
        body: &mut td_alloc::BudgetString,
    ) -> Result<(), Loss> {
        self.requests.push(name.into());
        if name == "lazy" {
            url.try_push_str("https://app.test/pkg/classic").unwrap();
            body.try_push_str(
                "import('./from-classic').catch(()=>output.textContent+='c');throw 1",
            )
            .unwrap();
            return Ok(());
        }
        if name != "classic" {
            return Err(Loss::Failed);
        }
        url.try_push_str("https://app.test/pkg/").unwrap();
        url.try_push_str(name).unwrap();
        body.try_push_str(
            "output.textContent+='a';Promise.resolve().then(()=>output.textContent+='b')",
        )
        .unwrap();
        Ok(())
    }

    fn cancelled(&self) -> bool {
        self.cancel_after.is_some_and(|n| self.requests.len() >= n)
    }
}

fn module_queue(html: &str) -> Prepared {
    let memory = Budget::new(32 << 20).unwrap();
    Session::prepare_module_graph(
        html,
        &memory,
        &mut Clock::default(),
        true,
        "https://app.test/path",
    )
    .unwrap()
    .unwrap()
}

fn start_graph(queue: Prepared) -> Result<Session, Termination> {
    queue.start(
        EngineOptions {
            hash_key: [123, 456],
            stress: false,
            verify: true,
            print: false,
        },
        &mut Clock::default(),
    )
}

#[test]
fn shared_modules_across_static_entries() {
    let mut queue = module_queue(
        r#"<p id=x></p>
        <script>let output=document.getElementById('x')</script>
        <script type=module src=main></script>
        <script type=module>import {inc} from './main'; inc()</script>
        <script type=module src=./main></script>
        <script type=module>import {n} from './ma\u0069n'; output.textContent+=n</script>"#,
    );
    assert!(queue.has_external());
    assert!(queue.next_source().is_none());
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    queue.gather_modules(&mut source).unwrap();
    assert_eq!(source.requests, ["main", "leaf"]);
    let mut session = start_graph(queue).unwrap();
    assert_eq!(session.errors(), 0);
    assert_timer_text(&mut session, "lm1");
}

#[test]
fn failed_dependency_reaches_all_importers_and_only_them() {
    let mut queue = module_queue(
        r#"<p id=x></p>
        <script>
          const output=document.getElementById('x');
          for (const id of ['a','b','c','d']) {
            const node=document.getElementById(id);
            node.addEventListener('error',()=>output.textContent+=id);
            node.remove();
          }
        </script>
        <script type=module id=a src=parent></script>
        <script type=module id=b>import './absent'</script>
        <script type=module id=c>import 'package'</script>
        <script type=module id=d>import './\uD800'</script>
        <script type=module src=syntax></script>
        <script type=module src=throws></script>
        <script type=module src=throws></script>
        <script type=module>output.textContent+='!'</script>"#,
    );
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    assert_eq!(
        source.requests,
        ["parent", "syntax", "throws", "absent", "child"]
    );
    let mut session = start_graph(queue).unwrap();
    assert_eq!(session.errors(), 3);
    assert_timer_text(&mut session, "abcdt!");
}

#[test]
fn cancelled_graph_cannot_resume_or_execute() {
    let mut queue = module_queue("<script>throw 1</script><script type=module src=main></script>");
    let mut source = Modules {
        cancel_after: Some(1),
        ..Default::default()
    };
    assert_eq!(
        queue.gather_modules(&mut source),
        Err(Termination::Cancelled)
    );
    source.cancel_after = None;
    assert_eq!(
        queue.gather_modules(&mut source),
        Err(Termination::Cancelled)
    );
    assert_eq!(source.requests, ["main"]);
    assert!(matches!(start_graph(queue), Err(Termination::Cancelled)));
}

#[test]
fn no_external_authority_from_classics_inline_or_skipped_sources() {
    let memory = Budget::new(32 << 20).unwrap();
    let mut host = Clock::default();
    let mut source = Modules::default();
    let html = r#"<script type=module src=excluded></script>
        <script type=module>import './excluded'</script>
        <script>void 0</script>"#;
    let mut queue = Session::prepare_classics(html, &memory, &mut host, true)
        .unwrap()
        .unwrap();
    queue.gather_modules(&mut source).unwrap();
    assert!(!queue.has_external());
    assert_eq!(start_graph(queue).unwrap().errors(), 0);
    let mut queue = Session::prepare_scripts(html, &memory, &mut host, false, "https://app.test/")
        .unwrap()
        .unwrap();
    queue.gather_modules(&mut source).unwrap();
    assert!(!queue.has_external());
    assert_eq!(start_graph(queue).unwrap().errors(), 1);
    let mut queue = module_queue(
        r#"<script type=module src=excluded integrity=x></script>
        <script type=module src=excluded charset=x></script>
        <script type=module src=excluded async></script>
        <script type=module>import('./excluded').catch(()=>{})</script>"#,
    );
    queue.gather_modules(&mut source).unwrap();
    assert_eq!(start_graph(queue).unwrap().errors(), 0);
    assert!(source.requests.is_empty());
}

#[test]
fn distinct_requests_share_only_the_response_base() {
    let mut queue = module_queue(&format!(
        r#"<p id=x></p>
        <script>let output=document.getElementById('x')</script>
        <script type=module>{}</script>
        <script type=module src=redirect></script>
        <script type=module>import './unneeded'; import 'bare'</script>"#,
        "import './direct';".repeat(257)
    ));
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    assert_eq!(source.requests, ["redirect", "direct"]);
    let mut session = start_graph(queue).unwrap();
    assert_eq!(session.errors(), 0);
    assert_timer_text(&mut session, "xx");
}

#[test]
fn shared_address_limit_holds_the_resolved_script_until_handoff() {
    let budget = Budget::new(256 << 10).unwrap();
    let base = td_url::Url::parse("https://example.org/").unwrap();
    let path = "a".repeat(6000);
    let before = budget.used();
    let target = crate::script::resolve(&budget, &base, &path, false)
        .unwrap()
        .unwrap();
    let small = Budget::new(4096).unwrap();
    assert!(crate::script::resolve(&small, &base, &path, false).is_err());
    assert!(
        crate::script::resolve(&budget, &base, "javascript:a", false)
            .unwrap()
            .is_none()
    );
    assert!(budget.used() >= before + path.len());
    drop(target);
    assert_eq!(budget.used(), before);
}

#[test]
fn shared_address_limit_for_classic_and_module_scripts() {
    let prefix = "https://app.test/";
    let limit = td_url::BROWSER.max_bytes();
    let name = format!("{prefix}{}", "a".repeat(limit - prefix.len()));
    let mut queue = module_queue("<script src=c></script>");
    let (node, _) = queue.next_source().unwrap();
    assert!(!queue.supply_at(node, "", &format!("{name}x")));
    assert!(queue.supply_at(node, "", &name));
    let mut queue = module_queue(&format!("<script type=module src='{name}'></script>"));
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    assert_eq!(source.requests.len(), 1);
    assert_eq!(source.requests.first(), Some(&name));
}

#[test]
fn static_admission_bounds() {
    let b = Budget::new(32 << 20).unwrap();
    assert!(matches!(
        Session::prepare_module_graph(
            &"<script type=module>1</script>".repeat(1025),
            &b,
            &mut Clock::default(),
            true,
            "https://app.test/"
        ),
        Ok(Some(_))
    ));
    let mut html = String::from("<script type=module>");
    for i in 0..257 {
        html.push_str(&format!("import './unused{i}';"))
    }
    html.push_str("</script>");
    html.push_str(&format!(
        "<script type=module src='{}'></script>",
        "x".repeat(crate::address::MAX_URL + 1)
    ));
    for i in 0..129 {
        html.push_str(&format!("<script type=module src='m{i}'></script>"))
    }
    let mut queue = module_queue(&html);
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    assert_eq!(source.requests.len(), 129);
    assert_eq!(source.requests.first().unwrap(), "m0");
    let mut queue = module_queue(
        r#"<p id=x></p><script>document.getElementById('m').addEventListener('error',()=>document.getElementById('x').textContent='limit')</script><script id=m type=module src=large></script>"#,
    );
    queue.gather_modules(&mut source).unwrap();
    assert_timer_text(&mut start_graph(queue).unwrap(), "limit");
    let html = format!(
        "{}<script type=module src=direct></script>",
        "<script type=module src=absent></script>".repeat(4096)
    );
    let mut queue = module_queue(&html);
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    assert_eq!(source.requests, ["absent", "direct"]);
}

#[test]
fn classic_only_queue_cannot_start_after_host_memory_failure() {
    let mut prepared = Session::prepare_classics(
        "<script>1</script><script src=a></script>",
        &Budget::new(32 << 20).unwrap(),
        &mut Clock::default(),
        true,
    )
    .unwrap()
    .unwrap();
    prepared.out_of_memory();
    assert!(matches!(
        start_graph(prepared),
        Err(Termination::OutOfMemory)
    ));
}

#[test]
fn oversized_inline_module_keeps_the_queue_alive_on_both_engines() {
    // NUL replacements expand the body beyond the source limit after HTML parsing.
    let html=format!("<p id=x></p><script type=module>{}</script><script>document.getElementById('x').textContent='after'</script>"," ".repeat((4<<20)-512)+&"\0".repeat(240));
    for isolated in [false, true] {
        let mut queue = module_queue(&html);
        queue.gather_modules(&mut Modules::default()).unwrap();
        if isolated {
            queue.isolate(crate::isolate::Link {
                key: 0xa61,
                call: super::isolate::relay,
            });
        }
        let mut session = start_graph(queue).unwrap();
        let snapshot = session.snapshot(&Budget::new(32 << 20).unwrap()).unwrap();
        assert_eq!(first(&snapshot, by_id(&snapshot, "x")), "after");
        if isolated {
            super::isolate::release(0xa61);
        }
    }
}

#[test]
fn many_inline_importers_share_a_cyclic_failure() {
    let html = "<script type=module>import './parent'</script>".repeat(4097);
    let mut queue = module_queue(&html);
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    assert_eq!(source.requests, ["parent", "child", "absent"]);
}

#[test]
fn isolated_graph_exceeds_one_frame_without_duplicate_charges() {
    let html = ["full", "second", "third", "fourth", "fifth"]
        .map(|name| format!("<script type=module src={name}></script>"))
        .join("");
    let mut queue = module_queue(&html);
    queue.gather_modules(&mut Modules::default()).unwrap();
    assert!(queue.budget().used() > 16 << 20);
    queue.isolate(crate::isolate::Link {
        key: 0x55a1,
        call: super::isolate::relay,
    });
    let session = start_graph(queue).unwrap();
    assert_eq!(session.errors(), 0);
    super::isolate::release(0x55a1);
}

#[test]
fn module_text_is_charged_per_body_to_script_memory() {
    let mut queue = module_queue(
        "<script type=module src=full></script><script type=module src=second></script>",
    );
    let before = queue.budget().used();
    queue.gather_modules(&mut Modules::default()).unwrap();
    assert!(queue.budget().used() >= before + (8 << 20));
}

#[test]
fn dynamic_import_reuses_static_namespace_and_tracks_referrers() {
    for isolate in [false, true] {
        check_dynamic_namespace(isolate);
    }
}
fn check_dynamic_namespace(isolate: bool) {
    let mut queue = module_queue(
        r#"<base href=/base/><p id=x></p>
        <script>let output=document.getElementById('x')</script>
        <script type=module>
           import * as ns from './main'; ns.inc();
           globalThis.ns=ns;
        </script>
        <script src=classic></script>
        <script>start()</script>"#,
    );
    let (node, _) = queue.next_source().unwrap();
    assert!(queue.supply_at(
        node,
        r#"function start(){
        import('./from-classic').then(m=>output.textContent+=m.result);
    }"#,
        "https://app.test/pkg/classic"
    ));
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    queue.enable_dynamic_import(1);
    if isolate {
        queue.isolate(crate::isolate::Link {
            key: 3,
            call: super::isolate::relay,
        });
    }
    let mut session = start_graph(queue).unwrap();
    assert_timer_text(&mut session, "lm");
    let mut host = Clock::default();
    for _ in 0..2 {
        let mut req = session.take_import().unwrap().unwrap();
        assert_eq!(req.base().unwrap().text(), "https://app.test/base/");
        assert!(session.take_import().unwrap().is_none());
        req.gather(&mut source).unwrap();
        req.gather(&mut source).unwrap();
        assert!(session.deliver_import(&mut host, req).unwrap());
    }
    assert_eq!(source.requests, ["main", "leaf", "from-classic"]);
    assert!(session.take_import().unwrap().is_none());
    assert_eq!(session.errors(), 0);
    assert_timer_text(&mut session, "lm2");
    if isolate {
        super::isolate::release(3);
    }
}

#[test]
fn isolated_oversized_import_rejects_without_a_fetch() {
    // The slash puts the name one unit over the isolated PENDING
    // limit. A longer name can exhaust the child before that check.
    let mut queue = module_queue(&format!(
        r#"<p id=x></p><script>
      import('/'+'a'.repeat({})).catch(e=>document.getElementById('x').textContent=e.name)
    </script>"#,
        crate::session::modules::MAX_URL,
    ));
    queue.enable_dynamic_import(2);
    queue.isolate(crate::isolate::Link {
        key: 4,
        call: super::isolate::relay,
    });
    let mut s = start_graph(queue).unwrap();
    let mut req = s.take_import().unwrap().unwrap();
    let mut source = Modules::default();
    req.gather(&mut source).unwrap();
    assert!(source.requests.is_empty());
    s.deliver_import(&mut Clock::default(), req).unwrap();
    assert_timer_text(&mut s, "TypeError");
    super::isolate::release(4);
}
#[test]
fn dynamic_import_cancellation_does_not_refund_attempts() {
    let mut queue = module_queue(
        r#"<p id=x></p><script>
      const output=document.getElementById('x');
      for (const name of ['./main','./main','./main','package','./\ud800']) {
        import(name).then(()=>output.textContent+='!',()=>output.textContent+='x')
      }
    </script>"#,
    );
    queue.enable_dynamic_import(3);
    let mut session = start_graph(queue).unwrap();
    let mut host = Clock::default();
    let mut source = Modules {
        cancel_after: Some(1),
        ..Default::default()
    };
    for i in 0..5 {
        let mut req = session.take_import().unwrap().unwrap();
        if i == 0 {
            assert_eq!(req.gather(&mut source), Err(Termination::Cancelled));
            source.cancel_after = None;
        } else {
            req.gather(&mut source).unwrap();
            if i == 1 {
                req.reject();
            }
        }
        assert!(session.deliver_import(&mut host, req).unwrap());
    }
    assert_eq!(source.requests, ["main", "main", "leaf"]);
    assert_eq!(session.errors(), 0);
    assert_timer_text(&mut session, "xxxxx");
}

#[test]
fn dynamic_import_rejects_foreign_tickets_and_skipped_requests() {
    let open = || {
        let mut queue = module_queue(
            r#"<p id=x></p>
            <script>import('./main').catch(()=>document.getElementById('x').textContent='no')</script>"#,
        );
        queue.enable_dynamic_import(2);
        start_graph(queue).unwrap()
    };
    let mut a = open();
    let mut b = open();
    let mut host = Clock::default();
    let mine = a.take_import().unwrap().unwrap();
    let other = b.take_import().unwrap().unwrap();
    assert!(!a.deliver_import(&mut host, other).unwrap());
    assert!(a.deliver_import(&mut host, mine).unwrap());
    assert_timer_text(&mut a, "no");
}

#[test]
fn dynamic_import_requires_original_storage_grant() {
    let mut queue = module_queue("<script>import('./main').catch(()=>localStorage.x=1)</script>");
    queue.enable_dynamic_import(1);
    let mut storage = Storage::new(&Budget::new(2 << 20).unwrap()).unwrap();
    let mut host = Clock::default();
    let mut session = storage
        .start(
            "https://app.test",
            1,
            queue,
            EngineOptions {
                hash_key: [3, 4],
                stress: false,
                verify: true,
                print: false,
            },
            &mut host,
        )
        .unwrap()
        .unwrap();
    let req = session.take_import().unwrap().unwrap();
    storage.close_tab(1);
    assert!(session
        .deliver_import(&mut storage, &mut host, req)
        .is_err());
    assert!(session.take_import().is_err());
}

#[test]
fn classic_referrer_limits_and_import_after_many_elements() {
    let html = "<script src=c></script>".repeat(129);
    let mut queue = module_queue(&html);
    for _ in 0..129 {
        let (node, _) = queue.next_source().unwrap();
        assert!(!queue.supply_at(node, "", ""));
        assert!(!queue.supply_at(node, "", &"a".repeat(crate::address::MAX_URL + 1)));
        assert!(queue.supply_at(node, "", "https://app.test/c"));
    }
    let mut legacy = Session::prepare_classics(
        &html,
        &Budget::new(32 << 20).unwrap(),
        &mut Clock::default(),
        true,
    )
    .unwrap()
    .unwrap();
    let (node, _) = legacy.next_source().unwrap();
    assert!(!legacy.supply_at(node, "", "https://app.test/c"));
    assert!(legacy.supply(node, ""));
    let html = format!(
        "{}<script>import('./main')</script>",
        "<script type=module src=absent></script>".repeat(4096)
    );
    let mut queue = module_queue(&html);
    queue.gather_modules(&mut Modules::default()).unwrap();
    queue.enable_dynamic_import(32);
    assert!(start_graph(queue).unwrap().take_import().unwrap().is_some());
}

fn async_queue(html: &str) -> Prepared {
    Session::prepare_async_scripts(
        html,
        &Budget::new(32 << 20).unwrap(),
        &mut Clock::default(),
        true,
        "https://app.test/",
    )
    .unwrap()
    .unwrap()
}

#[test]
fn detached_async_targets_keep_listeners_until_reply() {
    let mut queue = async_queue(
        r#"<p id=x></p>
       <div id=group><script async id=a src=classic></script>
       <script async id=b type=module src=missing></script></div>
       <script>
          const output=document.getElementById('x');
          document.addEventListener('DOMContentLoaded',()=>output.textContent+='d');
          (()=>{
            let a=document.getElementById('a');
            globalThis.weak=new WeakRef(a);
            a.addEventListener('load',function(e){if(e.target===this && !e.bubbles)output.textContent+='l'});
            let b=document.getElementById('b');
            b.addEventListener('error',function(e){if(e.target===this)output.textContent+='e'});
            document.getElementById('group').remove();
          })();
          for(let i=0;i<1024;i++) document.createElement('div');
          setTimeout(()=>{
            for(let i=0;i<1024;i++)document.createElement('div');
            setTimeout(()=>{if(!weak.deref())output.textContent+='!'},0)
          },0)
       </script>"#,
    );
    queue.enable_dynamic_import(2);
    let mut session = start_graph(queue).unwrap();
    assert_timer_text(&mut session, "d");
    let mut source = Modules::default();
    for _ in 0..2 {
        let mut req = session.take_import().unwrap().unwrap();
        req.gather(&mut source).unwrap();
        assert!(session.deliver_import(&mut Clock::default(), req).unwrap());
    }
    assert_eq!(source.requests, ["classic", "missing"]);
    assert_timer_text(&mut session, "dable");
    let mut h = Clock {
        ms: 100,
        ..Clock::default()
    };
    assert!(session.run_due_timer(&mut h).unwrap());
    h.ms = 200;
    assert!(session.run_due_timer(&mut h).unwrap());
    assert_timer_text(&mut session, "dable!");
    assert_eq!(session.errors(), 0);
}

#[test]
fn async_entries_share_static_and_dynamic_module_map() {
    let mut queue = async_queue(
        r#"<p id=x></p>
      <script type=module async src=main></script>
      <script async src=classic></script>
      <script type=module async>import {inc} from './main';inc();output.textContent+='i'</script>
      <script>let output=document.getElementById('x');
         window.onload=()=>output.textContent+=document.readyState;
         import('./main').then(m=>output.textContent+=m.n)</script>
      <script type=module>import './main'</script>
      <script async src=excluded integrity=x></script>"#,
    );
    let mut source = Modules::default();
    assert!(queue.next_source().is_none());
    queue.gather_modules(&mut source).unwrap();
    queue.enable_dynamic_import(0);
    let mut session = start_graph(queue).unwrap();
    assert_timer_text(&mut session, "lm");
    for _ in 0..4 {
        let mut req = session.take_import().unwrap().unwrap();
        req.gather(&mut source).unwrap();
        assert!(session.deliver_import(&mut Clock::default(), req).unwrap());
    }
    assert!(session.take_import().unwrap().is_none());
    assert_eq!(source.requests, ["main", "leaf"]);
    assert_timer_text(&mut session, "lmicomplete1");
    assert_eq!(session.errors(), 0);
}

#[test]
fn async_only_admission_and_limits() {
    let one = "<script async src=classic></script>";
    assert!(!async_queue(one).has_external());
    let b = Budget::new(32 << 20).unwrap();
    let mut h = Clock::default();
    assert!(
        Session::prepare_async_scripts(one, &b, &mut h, false, "http://app.test/")
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        Session::prepare_async_scripts(&one.repeat(129), &b, &mut h, true, "https://app.test/"),
        Ok(Some(_))
    ));
    let mut queue = async_queue(&format!("{}{one}", "<script src=x></script>".repeat(128)));
    while let Some((id, _)) = queue.next_source() {
        assert!(queue.supply_at(id, "", "https://app.test/x"));
    }
    queue.enable_dynamic_import(1);
    let mut session = start_graph(queue).unwrap();
    let mut source = Modules::default();
    let mut req = session.take_import().unwrap().unwrap();
    req.gather(&mut source).unwrap();
    assert_eq!(source.requests, ["classic"]);
    assert!(session.deliver_import(&mut h, req).unwrap());
}

#[test]
fn async_element_load_does_not_bubble_or_require_normal_completion() {
    let mut queue = async_queue(
        r#"<p id=x></p>
       <script id=a async src=lazy></script>
       <script id=b async type=module>import './absent'</script>
       <script id=c async type=module>output.textContent+='i'</script>
       <script>
          const output=document.getElementById('x');
          function trap(e){if(e.target!==document)output.textContent+='!'}
          document.addEventListener('load',trap);
          window.addEventListener('load',trap);
          document.getElementById('a').addEventListener('load',()=>output.textContent+='l');
          document.getElementById('b').addEventListener('error',()=>output.textContent+='e');
          document.getElementById('c').addEventListener('load',trap);
       </script>"#,
    );
    queue.enable_dynamic_import(3);
    let mut session = start_graph(queue).unwrap();
    let mut source = Modules::default();
    for _ in 0..4 {
        let mut req = session.take_import().unwrap().unwrap();
        req.gather(&mut source).unwrap();
        assert!(session.deliver_import(&mut Clock::default(), req).unwrap());
    }
    assert_eq!(source.requests, ["lazy", "absent", "from-classic"]);
    let mut request = session.take_import().unwrap().unwrap();
    request.gather(&mut source).unwrap();
    assert!(session
        .deliver_import(&mut Clock::default(), request)
        .unwrap());
    assert!(session.take_import().unwrap().is_none());
    assert_eq!(session.errors(), 1);
    assert_timer_text(&mut session, "leic");
}

#[test]
fn async_elements_delay_window_load_and_imports_do_not() {
    let mut queue = async_queue(
        r#"
        <p id=x></p>
        <script async id=a src=classic></script>
        <script async id=b type=module src=missing></script>
        <script>
            const output=document.getElementById("x");
            document.addEventListener("DOMContentLoaded",()=>output.textContent+="D");
            document.onreadystatechange=()=>output.textContent+=document.readyState;
            window.onload=()=>output.textContent+="L";
            document.getElementById("a").onload=e=>{
                if(e.target.id!=="a" || e.bubbles || document.readyState!=="interactive")throw 1;
                output.textContent+="A";
            };
            document.getElementById("b").onerror=e=>{
                if(e.target.id!=="b" || e.bubbles || document.readyState!=="interactive")throw 2;
                queueMicrotask(()=>output.textContent+="E");
            };
            import("./direct").then(()=>output.textContent+="I");
        </script>
    "#,
    );
    queue.enable_dynamic_import(3);
    let mut session = start_graph(queue).unwrap();
    assert_timer_text(&mut session, "D");
    let mut source = Modules::default();
    for expected in ["DabA", "DabAEcompleteL", "DabAEcompleteLxI"] {
        let mut req = session.take_import().unwrap().unwrap();
        req.gather(&mut source).unwrap();
        assert!(session.deliver_import(&mut Clock::default(), req).unwrap());
        assert_eq!(session.errors(), 0);
        assert_timer_text(&mut session, expected);
    }
    assert!(session.take_import().unwrap().is_none());
}

pub(super) mod left_out;
mod policy;
mod sources;

#[test]
fn worker_waits_for_an_import_and_uses_the_remaining_attempts() {
    let mut queue = module_queue(
        r#"<p id=x></p><script>
            const output=document.getElementById('x');
            import('./direct');
            new Worker('first.js');
            const second=new Worker('last.js');
            second.onerror=()=>output.textContent+='!';
        </script>"#,
    );
    queue.enable_dynamic_import(2);
    assert!(queue.enable_worker_requests().unwrap());
    let mut session = start_graph(queue).unwrap();
    let mut source = Modules::default();
    let mut host = Clock::default();
    let mut import = session.take_import().unwrap().unwrap();
    assert!(session.take_worker().is_none());
    import.gather(&mut source).unwrap();
    assert_eq!(source.requests, ["direct"]);
    assert!(session.deliver_import(&mut host, import).unwrap());
    let first = session.take_worker().unwrap();
    assert_eq!(first.url(), "https://app.test/first.js");
    assert!(session.take_worker().is_none());
    assert!(session.run_worker_slice(&mut host).unwrap());
    assert_timer_text(&mut session, "x!");
}

#[test]
fn added_elements_need_a_trial_host_and_a_record_of_each_module_fetch() {
    use crate::script::{ModuleSource, ScriptAccess};
    use td_alloc::BudgetString;

    #[derive(Default)]
    struct Untracked {
        requests: usize,
    }
    impl ModuleSource for Untracked {
        fn begin_script(&mut self, _: ScriptAccess) -> Result<(), Loss> {
            Ok(())
        }
        fn resolve(
            &mut self,
            _: Option<&str>,
            name: &str,
            _: bool,
            url: &mut BudgetString,
        ) -> Result<(), Loss> {
            url.try_push_str(name).unwrap();
            Ok(())
        }
        fn fetch(
            &mut self,
            name: &str,
            url: &mut BudgetString,
            body: &mut BudgetString,
        ) -> Result<(), Loss> {
            self.requests += 1;
            url.try_push_str(name).unwrap();
            body.try_push_str("output.textContent='wrong'").unwrap();
            Ok(())
        }
        fn cancelled(&self) -> bool {
            false
        }
    }

    let markup = r#"<p id=x>ok</p><script>
        const output=document.getElementById('x');
        for(let i=0;i<100;i++){
            const s=document.createElement('script');
            s.type='module';
            s.src='https://other.test/'+i;
            s.onerror=()=>output.textContent+=i+',';
            document.head.append(s);
            s.remove();
        }
    </script><script type=module>1</script>"#;
    let mut host = Clock::default();
    let mut queue = Session::prepare_cross_site(
        markup,
        &Budget::new(32 << 20).unwrap(),
        &mut host,
        true,
        "https://app.test/",
        None,
        |_, _| false,
    )
    .unwrap()
    .unwrap();
    queue.enable_dynamic_import(None);
    let mut session = queue
        .start(
            EngineOptions {
                hash_key: [123, 456],
                stress: false,
                verify: true,
                print: false,
            },
            &mut host,
        )
        .unwrap();
    use crate::script::Step;
    assert_eq!(
        host.steps.iter().find(|s| matches!(s, Step::Waiting(_))),
        Some(&Step::Waiting(100))
    );
    let mut denied = Modules::default();
    let mut untracked = Untracked::default();
    let mut expected = String::from("ok");
    for i in 0..100 {
        let mut request = session.take_import().unwrap().unwrap();
        if i % 2 == 0 {
            request.gather(&mut denied).unwrap();
        } else {
            request.gather(&mut untracked).unwrap();
        }
        assert!(request.unsupplied());
        assert!(session.deliver_import(&mut host, request).unwrap());
        expected.push_str(&format!("{i},"));
    }
    assert!(session.take_import().unwrap().is_none());
    assert!(denied.requests.is_empty());
    assert_eq!(untracked.requests, 50);
    assert_timer_text(&mut session, &expected);
}
