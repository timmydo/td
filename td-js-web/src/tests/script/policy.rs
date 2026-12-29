use super::*;
use crate::script::Policy;

pub(super) fn digest(text: &[u8], out: &mut crate::script::InlineHash) -> bool {
    let crate::script::InlineHash::Sha256(out) = out else {
        return false;
    };
    if text != b"void 0" {
        return false;
    }
    out.fill(b'+');
    true
}

pub(super) fn prepare(html: &str, fields: &[&str]) -> Option<Prepared> {
    let b = Budget::new(32 << 20).unwrap();
    let mut policy = Policy::new(&b).unwrap();
    for value in fields {
        if !policy.header(value) {
            break;
        }
    }
    Session::prepare_with_policy(
        html,
        &b,
        &mut Clock::default(),
        true,
        "https://app.test/",
        Some(&policy),
        digest,
    )
    .unwrap()
}

#[test]
fn shared_address_limit_pinned_script_survives_or_terminates() {
    let url = format!("https://cdn.test/{}", "a".repeat(24000));
    let html =
        format!("<script integrity=sha256-x crossorigin src={url}></script><script>1</script>");
    let mut admitted = false;
    let mut refused = false;
    for kib in (64..257).step_by(4).rev() {
        let memory = Budget::new(kib << 10).unwrap();
        match Session::prepare_with_policy(
            &html,
            &memory,
            &mut Clock::default(),
            true,
            "https://app.test/",
            None,
            digest,
        ) {
            Ok(Some(prepared)) => {
                assert!(
                    prepared.pending_classics().any(|(_, src, _, _)| src == url),
                    "{kib} KiB"
                );
                admitted = true;
            }
            other => {
                assert!(matches!(other, Err(Termination::OutOfMemory)), "{kib} KiB");
                refused = true;
            }
        }
    }
    assert!(admitted && refused);
}

#[test]
fn inline_styles_import_only_without_an_effective_style_directive() {
    let source = "<script>1</script>";
    assert!(prepare(source, &[]).unwrap().inline_style_imports());
    for policy in [
        "style-src 'none'; style-src-elem 'self'",
        "style-src *",
        "default-src 'self'; script-src 'unsafe-inline'",
    ] {
        let page = prepare(source, &["img-src *", policy]).unwrap();
        assert!(!page.inline_style_imports(), "{policy}");
    }
}

#[test]
fn intersect_headers_meta_and_nonce_before_network_or_code() {
    let html = r#"<p id=x></p>
       <script id=s nonce="Ab+" >document.getElementById('x').textContent='['+document.getElementById('s').getAttribute('nonce')+']'</script>
       <script nonce=ab+>throw 1</script>
       <script nonce=Ab+ nonce=Ab+>throw 2</script>
       <script nonce=Ab+ data-other="&lt;ScRiPt">throw 3</script>
       <script>throw 4</script><script src=denied></script>
       <script nonce=Ab+ src=allowed></script>
       <script type=module src=excluded></script>
       <meta http-equiv=Content-Security-Policy content="SCRIPT-SRC 'self' 'nonce-Ab+' 'unsafe-inline'">"#;
    let mut queue = prepare(
        html,
        &[
            "default-src 'none'; script-src-elem 'self' 'nonce-Ab+'",
            "other-directive",
        ],
    )
    .unwrap();
    assert_eq!(queue.next_source().unwrap().1, "denied");
    let mut queue = prepare(
        html,
        &[
            "default-src 'none'; script-src-elem 'self' 'nonce-Ab+'",
            "script-src 'nonce-Ab+' 'strict-dynamic' 'self'",
        ],
    )
    .unwrap();
    let (id, src) = queue.next_source().unwrap();
    assert_eq!(src, "allowed");
    assert!(queue.supply_at(id, "void 0", "https://app.test/allowed"));
    assert!(queue.next_source().is_none());
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    assert!(source.requests.is_empty());
    let mut session = start_graph(queue).unwrap();
    assert_eq!(session.errors(), 0);
    assert_timer_text(&mut session, "[null]");
    let doc = session.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(
        doc.node(by_id(&doc, "s"))
            .unwrap()
            .element()
            .unwrap()
            .attribute("nonce"),
        Some("")
    );
    assert!(prepare("<script nonce=x>1</script><meta http-equiv=content-security-policy content=\"script-src 'none'\">",&["script-src 'nonce-x'"]).is_none());
}

#[test]
fn hash_fallback_first_duplicate_and_keyword_rules() {
    let html = "<script>void 0</script>";
    let hash = format!("script-src 'sha256-{}' 'unsafe-inline'", "-".repeat(44));
    assert!(prepare(html, &[&hash]).is_some());
    assert!(prepare("<script> void 0</script>", &[&hash]).is_none());
    for field in [
        "script-src 'none'; SCRIPT-SRC 'unsafe-inline'",
        "default-src 'unsafe-inline';script-src-elem 'self'",
        "script-src 'unsafe-inline' 'sha384-AAA='",
        "script-src 'unsafe-inline' 'STRICT-DYNAMIC'",
        "script-src 'unsafe-inline', script-src 'nonce-xyz'",
        "script-src 'unsafe-inline'; require-trusted-types-for 'script'",
        "sandbox allow-scripts",
        "",
    ] {
        assert!(prepare(html, &[field]).is_none(), "{field}")
    }
    assert!(prepare(html, &["unknown-name; script-src 'UNSAFE-INLINE'"]).is_some());
    for html in [
        "<base href=/><script>1</script>",
        "<svg><foreignObject><base href=/></foreignObject></svg><script>1</script>",
        "<script>document.body.append(document.createElement('base'))</script>",
    ] {
        let q = prepare(html, &["base-uri 'none'"]).unwrap();
        assert!(q.base().is_none());
    }
}

#[test]
fn forge_navigation_policy_is_intersected_before_script_release() {
    let html = r#"<base href="/wrong/"><meta http-equiv=Content-Security-Policy content="FORM-ACTION 'self'"><script>void 0</script>"#;
    let hash = format!(
        "default-src 'none'; script-src 'sha256-{}'; BASE-uri 'NONE'; base-uri *",
        "+".repeat(44)
    );
    let q = prepare(html, &[&hash]).unwrap();
    assert!(q.local_forms());
    assert!(q.base().is_none());
    for extra in [
        "form-action 'self' *",
        "base-uri 'self'",
        "base-uri",
        "form-action https:",
    ] {
        let q = prepare(html, &[&hash, extra]).unwrap();
        assert!(q.local_forms() && q.base().is_none(), "{extra}");
    }
    let q = prepare("<script>void 0</script>", &["form-action 'self' *"]).unwrap();
    assert!(!q.local_forms());
}

#[test]
fn only_the_first_base_counts_and_only_where_the_policy_lets_it() {
    let read = "<p id=x></p><script>const x=document.getElementById('x');
        const said=()=>x.textContent+=' '+document.baseURI;said();
        for(let i=0;i<2;i++){document.querySelector('base').remove();said()}</script>";
    for (policy, href, seen) in [
        (
            "script-src 'unsafe-inline'",
            "https://evil.test/",
            " https://evil.test/ https://app.test/second/ https://cdn.test/own/",
        ),
        (
            "base-uri 'self'; script-src 'unsafe-inline'",
            "https://evil.test/",
            " https://app.test/ https://app.test/second/ https://app.test/",
        ),
        (
            "base-uri 'self' cdn.test; script-src 'unsafe-inline'",
            "https://evil.test/",
            " https://app.test/ https://app.test/second/ https://cdn.test/own/",
        ),
        (
            "base-uri cdn.test/own/; script-src 'unsafe-inline'",
            "/first/",
            " https://app.test/ https://app.test/ https://cdn.test/own/",
        ),
    ] {
        let html = format!(
            "<base href='{href}'><base href=/second/><base href=https://cdn.test/own/>{read}"
        );
        let page = prepare(&html, &[policy]).unwrap();
        let admitted = !seen.starts_with(" https://app.test/ ");
        assert_eq!(page.base().is_some(), admitted, "{policy}");
        let options = EngineOptions {
            hash_key: [1, 2],
            stress: false,
            verify: true,
            print: false,
        };
        let mut session = page.start(options, &mut Clock::default()).unwrap();
        let published = session.snapshot(&Budget::new(8 << 20).unwrap()).unwrap();
        assert_eq!(first(&published, by_id(&published, "x")), seen, "{policy}");
        let last = seen.rsplit(' ').next();
        assert_eq!(
            session.base().unwrap().map(|url| url.text()).as_deref(),
            last,
            "{policy}"
        );
    }
}

#[test]
fn refused_connections_eval_and_dependencies_stay_refused() {
    let html = r#"<p id=x></p>
        <script nonce=y>
          const output=document.getElementById('x');
          output.textContent=typeof fetch;
          try{eval('throw 1')}catch(e){if(e instanceof EvalError)output.textContent+='e'}
          import('./excluded').catch(()=>output.textContent+='i')
        </script>
        <script nonce=y type=module>import './excluded'</script>
        <script async src=excluded></script>"#;
    let mut queue = prepare(html, &["default-src 'none'; script-src 'nonce-y'"]).unwrap();
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    queue.enable_dynamic_import(12);
    let b = Budget::new(32 << 20).unwrap();
    let mut store = Storage::new(&b).unwrap();
    let mut h = Clock {
        strings: true,
        ..Clock::default()
    };
    let mut s = store
        .start_with_fetch(
            "https://app.test",
            1,
            queue,
            EngineOptions {
                hash_key: [5, 6],
                stress: false,
                verify: true,
                print: false,
            },
            &mut h,
            &b,
        )
        .unwrap()
        .unwrap();
    assert!(source.requests.is_empty());
    assert!(s.take_fetch().is_none());
    assert!(s.take_import().unwrap().is_none());
    let doc = s.snapshot(&b).unwrap();
    assert_eq!(first(&doc, by_id(&doc, "x")), "undefinedei");
}

#[test]
fn policy_bounds_are_sticky() {
    let b = Budget::new(4 << 20).unwrap();
    let mut p = Policy::new(&b).unwrap();
    for _ in 0..32 {
        assert!(p.header("script-src 'self'"))
    }
    assert!(!p.header("script-src 'none'"));
    assert!(!p.header("default-src *"));
    assert!(!p.valid());
    assert!(!p.external(None));
    let mut policy = Policy::new(&b).unwrap();
    assert!(policy.header(&"x".repeat(256 << 10)));
    assert!(!policy.header("x"));
    let mut meta = Policy::new(&b).unwrap();
    assert!(meta.meta(&"x".repeat(64 << 10)));
    assert!(!meta.meta("x"));
    for value in [
        "x".repeat((256 << 10) + 1),
        format!("script-src {}", "'nonce-allow' ".repeat(257)),
        String::from("script-src 'self'\r\n"),
    ] {
        let mut p = Policy::new(&b).unwrap();
        assert!(!p.header(&value));
        assert!(!p.valid());
    }
}

#[test]
fn nonce_admitted_async_entry_keeps_base_without_granting_imports() {
    let mut q = prepare(
        "<base href='/pkg/'><script async nonce=z src=classic></script>",
        &["script-src 'nonce-z'"],
    )
    .unwrap();
    q.enable_dynamic_import(1);
    let mut s = start_graph(q).unwrap();
    let mut req = s.take_import().unwrap().unwrap();
    assert_eq!(req.base().unwrap().text(), "https://app.test/pkg/");
    req.reject();
    assert!(s.deliver_import(&mut Clock::default(), req).unwrap());
}

#[test]
fn meta_is_one_policy_with_html_whitespace_and_no_sandbox() {
    let mut p = Policy::new(&Budget::new(1 << 20).unwrap()).unwrap();
    assert!(!p.meta("script-src 'self',unknown"));
    assert!(!p.external(None));
    let mut p = Policy::new(&Budget::new(1 << 20).unwrap()).unwrap();
    assert!(p.meta("sandbox;\nscript-src-elem\r'self';\x0cdefault-src 'unsafe-eval'"));
    assert!(p.strings());
    assert!(p.external(None));
    assert!(p.header("script-src 'unsafe-eval'; script-src-elem 'none'"));
    assert!(p.strings());
    assert!(!p.external(None));
    assert!(!p.header(" ; ; "));
}

#[test]
fn anonymous_pins_are_offered_only_to_the_integrity_aware_host() {
    let src = "https://cdn.test/a.js";
    let html =
        format!("<script integrity=unverified src='{src}' crossorigin=anonymous nonce=A></script>");
    let mut legacy = prepare(&html, &[]).unwrap();
    assert!(legacy.next_source().is_none());
    for field in [
        "script-src https://cdn.test",
        "script-src-elem https://cdn.test/; default-src 'none'",
        "default-src https:",
        "script-src *",
        "script-src 'strict-dynamic' 'nonce-A'",
    ] {
        let mut admitted = prepare(&html, &[field]).unwrap();
        let (_, url, metadata) = admitted.next_with_integrity().unwrap();
        assert_eq!((url, metadata), (src, Some("unverified")));
    }
    for deny in [
        "script-src 'self'",
        "script-src https://cdn.test:123",
        "script-src https://cdn.test/other",
        "script-src https://cdn.test.invalid",
        "script-src 'strict-dynamic' https://cdn.test",
    ] {
        assert!(prepare(&html, &["script-src https:", deny]).is_none());
    }
}

#[test]
fn local_integrity_needs_a_host_that_checks_it() {
    let html = "<script integrity=x src=/main></script>
        <script type=module integrity=x src=main></script>
        <script async integrity=x src=classic></script>";
    let mut queue = prepare(html, &["script-src 'self'"]).unwrap();
    assert!(queue.next_source().is_none());
    let mut source = Modules::default();
    queue.gather_modules(&mut source).unwrap();
    queue.enable_dynamic_import(2);
    let mut session = start_graph(queue).unwrap();
    let mut import = session.take_import().unwrap().unwrap();
    import.gather(&mut source).unwrap();
    assert!(import.unsupplied());
    assert!(source.requests.is_empty());
}

#[test]
fn unsupported_cdn_sources_do_not_charge_origin_keys() {
    let field = format!("script-src 'self' {}", "https://cdn.test/path ".repeat(257));
    let mut page = prepare("<script src='/a.js'></script>", &[&field]).unwrap();
    assert_eq!(page.next_source().unwrap().1, "/a.js");
}
