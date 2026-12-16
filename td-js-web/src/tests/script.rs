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
