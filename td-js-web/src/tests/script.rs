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
