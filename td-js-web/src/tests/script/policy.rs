use super::*;
use crate::script::Policy;

fn digest(text: &[u8], out: &mut crate::script::InlineHash) -> bool {
    let crate::script::InlineHash::Sha256(out) = out else {
        return false;
    };
    if text != b"void 0" {
        return false;
    }
    out.fill(b'+');
    true
}

fn prepare(html: &str, fields: &[&str]) -> Option<Prepared> {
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
fn separate_image_and_font_grants_still_require_a_connection() {
    let source = "<script>1</script>";
    for (policy, images, fonts) in [
        ("img-src 'none'; img-src *", false, true),
        ("font-src *; style-src 'none'", true, false),
        (
            "connect-src 'none'; img-src https:; font-src 'self'",
            false,
            false,
        ),
        (
            "default-src 'none'; script-src 'unsafe-inline'; connect-src *; img-src https:",
            true,
            false,
        ),
    ] {
        let page = prepare(source, &[policy]).unwrap();
        assert_eq!(
            (page.image_requests(), page.font_requests()),
            (images, fonts)
        );
    }
}

#[test]
fn sheet_requests_need_the_style_and_connection_grants() {
    let source = "<script>1</script>";
    let page = prepare(source, &[]).unwrap();
    assert!(page.stylesheet_requests() && page.inline_style_imports());
    let page = prepare(source, &["style-src 'none'; style-src-elem 'self'"]).unwrap();
    assert!(page.stylesheet_requests() && !page.inline_style_imports());
    for policy in [
        "style-src 'none'",
        "style-src-elem 'none'; style-src 'self'",
        "connect-src 'none'",
        "default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'",
    ] {
        let page = prepare(source, &["style-src 'self'", policy]).unwrap();
        assert!(
            !page.stylesheet_requests() && !page.inline_style_imports(),
            "{policy}"
        );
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
        "form-action 'none'",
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
        assert!(prepare(html, &[&hash, extra]).is_none(), "{extra}");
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
    for value in [
        "x".repeat(65537),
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
    assert_eq!(req.base(), Some("/pkg/"));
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
fn unsupported_cdn_sources_do_not_charge_origin_keys() {
    let field = format!("script-src 'self' {}", "https://cdn.test/path ".repeat(257));
    let mut page = prepare("<script src='/a.js'></script>", &[&field]).unwrap();
    assert_eq!(page.next_source().unwrap().1, "/a.js");
}
