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
    assert_eq!(prepared.base(), Some("/a/"));
    let (failed, reference) = prepared.next_source().unwrap();
    assert_eq!(reference, "missing");
    let (current, reference) = prepared.next_source().unwrap();
    assert_eq!(reference, "supplied");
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
