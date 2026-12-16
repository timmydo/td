//! Script policies apply before the first source leaves the document.
use super::*;

const DOC: &str = "https://example.org/app";
const MAIN: &str = "https://example.org/main.js";
const LIB: &str = "https://example.org/lib.js";
const JS: &str = "text/javascript";
const MIME: (&str, &str) = ("content-type", "text/html; charset=utf-8");
const CSP: &str = "content-security-policy";
const REPORT_ONLY: &str = "content-security-policy-report-only";
const INLINE: &str = "<p id=x>.</p><script>document.getElementById('x').textContent='ran'</script>";

fn visit(site: Table) -> (App, Arc<Table>) {
    let table = Arc::new(site);
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    wait(&mut app, |app| {
        app.current.task.is_none()
            && app
                .current
                .doc
                .script
                .as_ref()
                .is_none_or(|s| s.request.is_none())
    });
    (app, table)
}

#[test]
fn sha256_authorizes_only_the_exact_utf8_script_text() {
    let headers = [
        MIME,
        (
            CSP,
            "script-src 'unsafe-inline' 'sha256-/QeWAfYBmduW3Ygyv7+vs6XSQBI5TIZqUUNovzs6qJs='",
        ),
    ];
    let html = "<p id=x>.</p>
        <script> document.getElementById('x').textContent='été';</script>
        <script>document.getElementById('x').textContent='été';</script>
        <script>document.getElementById('x').textContent='late';</script>";
    let (app, table) = visit(Table::default().reply(DOC, 200, &headers, html.as_bytes()));
    assert_eq!(page_text(&app).trim(), "été");
    assert_eq!(table.urls(), [DOC]);
    let changed = html.replace("<script>document", "<script> document");
    let (app, _) = visit(Table::default().reply(DOC, 200, &headers, changed.as_bytes()));
    assert_eq!(page_text(&app).trim(), ".");
}

#[test]
fn inline_hashes_must_match_each_algorithm_and_each_enforcing_field() {
    use td_primitives::sha::{Digest, Sha384, Sha512};
    let text = "document.getElementById('x').textContent='été'";
    let mut b384 = [0; 64];
    let mut b512 = [0; 88];
    assert_eq!(
        td_encoding::base64_into(&Sha384::digest(text.as_bytes()), &mut b384),
        Some(64)
    );
    assert_eq!(
        td_encoding::base64_into(&Sha512::digest(text.as_bytes()), &mut b512),
        Some(88)
    );
    let a = format!(
        "script-src 'unsafe-inline' 'sha384-{}'",
        std::str::from_utf8(&b384).unwrap()
    );
    let b = format!(
        "default-src 'sha512-{}'",
        std::str::from_utf8(&b512)
            .unwrap()
            .replace('+', "-")
            .replace('/', "_")
    );
    assert!(b.contains('-') && b.contains('_') && !b.contains(std::str::from_utf8(&b512).unwrap()));
    let wrong_a = a.replace("sha384-5", "sha384-6");
    let wrong_b = b.replace("sha512-4", "sha512-5");
    assert_ne!(a, wrong_a);
    assert_ne!(b, wrong_b);
    let html = format!(
        "<p id=x>.</p><script>{text}</script><script>document.getElementById('x').textContent='late';</script>"
    );
    for (first, second, expected) in [
        (a.as_str(), b.as_str(), "été"),
        (&wrong_a, &b, "."),
        (&a, &wrong_b, "."),
        (&a, "script-src 'sha512-AAA='", "."),
        (&a, "script-src 'none'", "."),
    ] {
        let headers = [MIME, (CSP, first), (CSP, second)];
        let (app, _) = visit(Table::default().reply(DOC, 200, &headers, html.as_bytes()));
        assert_eq!(page_text(&app).trim(), expected);
    }
}

#[test]
fn every_enforced_field_and_late_meta_must_allow_the_script() {
    let html = br#"<p id=x>.</p>
        <script nonce=A>document.getElementById('x').textContent+='A'</script>
        <script nonce=B>document.getElementById('x').textContent+='B'</script>
        <script nonce=C>document.getElementById('x').textContent+='C'</script>
        <script nonce=D>document.getElementById('x').textContent+='D'</script>
        <script src='/main.js'></script>
        <meta http-equiv=Content-Security-Policy content="script-src 'nonce-B' 'nonce-D' 'nonce-A'">"#;
    let (app, table) = visit(Table::default().reply(
        DOC,
        200,
        &[
            MIME,
            (
                CSP,
                "default-src 'none'; script-src 'nonce-A' 'nonce-B' 'nonce-C'",
            ),
            (
                "Content-Security-Policy",
                "script-src-elem 'nonce-B' 'nonce-C' 'nonce-D'",
            ),
            (REPORT_ONLY, "script-src 'none'; report-uri /reports"),
        ],
        html,
    ));
    assert_eq!(page_text(&app).trim(), ".B");
    assert_eq!(table.urls(), [DOC]);
}

#[test]
fn report_only_is_ignored_and_no_report_is_sent() {
    let (app, table) = visit(Table::default().reply(
        DOC,
        200,
        &[
            MIME,
            (REPORT_ONLY, "script-src 'none'; report-uri /reports"),
        ],
        INLINE.as_bytes(),
    ));
    assert_eq!(page_text(&app).trim(), "ran");
    assert_eq!(table.urls(), [DOC]);
}

#[test]
fn policy_may_narrow_both_connect_and_script_without_enabling_eval() {
    let html = br#"<p id=x>.</p>
        <script src="/main.js"></script>
        <script type=module src="https://example.org:444/foreign.js"></script>
        <script async src="https://other.example/async.js"></script>
        <script>document.getElementById('x').textContent='inline'</script>"#;
    let policy = "default-src 'none'; script-src 'self' 'unsafe-eval'; connect-src 'none'";
    let main = r#"
        const x=document.getElementById('x');
        x.textContent=typeof fetch;
        try{eval('1')}catch(e){x.textContent+=':'+e.name}
        import('./lib.js').then(m=>x.textContent+=m.value);
    "#;
    let (app, table) = visit(
        Table::default()
            .reply(DOC, 200, &[MIME, (CSP, policy)], html)
            .page(MAIN, JS, main)
            .page(LIB, JS, "export const value=':ok'"),
    );
    assert_eq!(page_text(&app).trim(), "undefined:EvalError:ok");
    assert_eq!(table.urls(), [DOC, MAIN, LIB]);
}

#[test]
fn nonce_on_an_entry_cannot_authorize_an_unlisted_dependency() {
    let html = br#"<p id=x>.</p>
        <script src="/main.js" nonce="valid"></script>
        <script type=module async src="/forbidden.js"></script>
        <script src="/forbidden.js"></script>"#;
    let (app, table) = visit(
        Table::default()
            .reply(DOC, 200, &[MIME, (CSP, "script-src 'nonce-valid'")], html)
            .page(
                MAIN,
                JS,
                "import('./lib.js').catch(()=>document.getElementById('x').textContent='denied')",
            ),
    );
    assert_eq!(page_text(&app).trim(), "denied");
    assert_eq!(table.urls(), [DOC, MAIN]);
}

#[test]
fn nonce_only_async_still_resolves_against_the_original_base() {
    let source = "https://example.org/assets/main.js";
    for (base, expected) in [("/assets/", true), ("https://elsewhere.example/", false)] {
        let markup = format!(
            "<base href='{base}'><p id=x>.</p><script async nonce=valid src='main.js'></script>"
        );
        let (app, table) = visit(
            Table::default()
                .reply(
                    DOC,
                    200,
                    &[MIME, (CSP, "script-src 'nonce-valid'")],
                    markup.as_bytes(),
                )
                .page(source, JS, "document.getElementById('x').textContent='ran'"),
        );
        if expected {
            assert_eq!(table.urls(), [DOC, source]);
            assert_eq!(page_text(&app).trim(), "ran");
        } else {
            assert_eq!(table.urls(), [DOC]);
            assert_eq!(page_text(&app).trim(), ".");
        }
    }
}

#[test]
fn policy_refusal_precedes_any_external_request() {
    let html = br#"<base href="/"><p id=x>.</p><script src="/main.js"></script>
        <script nonce=A>document.getElementById('x').textContent='ran'</script>"#;
    let large = "a".repeat((64 << 10) + 1);
    let many = "script-src *, ".repeat(33);
    for extra in [
        "sandbox allow-scripts",
        "base-uri 'none'",
        "trusted-types",
        "form-action 'none'",
        "",
        large.as_str(),
        many.as_str(),
    ] {
        let headers = [MIME, (CSP, "script-src 'self' 'nonce-A'"), (CSP, extra)];
        let (app, table) = visit(Table::default().reply(DOC, 200, &headers, html));
        assert!(app.current.doc.script.is_none());
        assert_eq!(page_text(&app).trim(), ".");
        assert_eq!(table.urls(), [DOC]);
    }
}

#[test]
fn a_refused_header_allocation_cannot_restore_script_access() {
    let mut app = app_over(Arc::new(Table::default()));
    let refused = Budget::new(4096)
        .unwrap()
        .child_with_reservation_limit(1024, 0)
        .unwrap();
    for (header, expected) in [(REPORT_ONLY, true), (CSP, false)] {
        let grant = app
            .storage
            .grant(
                app.renderer.budget(),
                &mut app.tab,
                &app.cookies,
                app.clock.epoch,
            )
            .unwrap();
        let reply = Table::default()
            .reply(
                DOC,
                200,
                &[MIME, (header, "script-src 'nonce-allowed'")],
                INLINE.as_bytes(),
            )
            .get(DOC, Ask::navigation(true), "")
            .unwrap();
        assert_eq!(script::admit(&reply, &refused, grant).is_some(), expected);
    }
}

#[test]
fn a_permitted_graph_still_uses_the_script_filter_and_origin_checks() {
    let html = br#"<p id=x>.</p><script type=module src="/main.js"></script>
        <script type=module async src="/blocked.js"></script>
        <script async src="/away.js"></script>"#;
    let table = Arc::new(
        Table::default()
            .reply(
                DOC,
                200,
                &[MIME, (CSP, "default-src 'none'; script-src-elem 'self'")],
                html,
            )
            .page(
                MAIN,
                JS,
                "import { text } from './lib.js';document.getElementById('x').textContent=text",
            )
            .page(LIB, JS, "export const text='ready'")
            .redirect(
                "https://example.org/away.js",
                "https://other.example/blocked",
            ),
    );
    let mut app = blocking_app(&table, "||example.org/blocked.js$script\n");
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    wait(&mut app, |app| {
        app.current.task.is_none()
            && app
                .current
                .doc
                .script
                .as_ref()
                .is_none_or(|s| s.request.is_none())
    });
    assert_eq!(page_text(&app).trim(), "ready");
    assert_eq!(
        table.urls(),
        [DOC, MAIN, LIB, "https://example.org/away.js"]
    );
    assert_eq!(app.current.tally.as_ref().unwrap().count(), 1);
}
