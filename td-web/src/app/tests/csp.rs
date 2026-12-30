//! Script policies apply before the first source leaves the document.
use super::*;

mod integrity;
mod strings;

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
fn the_last_directive_in_a_long_policy_controls_inline_scripts() {
    for (source, expected) in [("'none'", "."), ("'unsafe-inline'", "ran")] {
        let policy = format!(
            "default-src 'self';{}script-src {source}",
            " ".repeat(80 << 10)
        );
        let headers = [MIME, (CSP, policy.as_str())];
        let (app, table) = visit(Table::default().reply(DOC, 200, &headers, INLINE.as_bytes()));
        assert_eq!(page_text(&app).trim(), expected);
        assert_eq!(table.urls(), [DOC]);
    }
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
fn policy_can_grant_eval_without_connect_or_inline_execution() {
    let html = br#"<p id=x>.</p>
        <script src="/main.js"></script>
        <script type=module src="https://example.org:444/foreign.js"></script>
        <script async src="https://other.example/async.js"></script>
        <script>document.getElementById('x').textContent='inline'</script>"#;
    let policy = "default-src 'none'; script-src 'self' 'unsafe-eval'; connect-src 'none'";
    let main = r#"
        const x=document.getElementById('x');
        x.textContent=typeof fetch;
        x.textContent+=':'+eval('1')
        import('./lib.js').then(m=>x.textContent+=m.value);
    "#;
    let (app, table) = visit(
        Table::default()
            .reply(DOC, 200, &[MIME, (CSP, policy)], html)
            .page(MAIN, JS, main)
            .page(LIB, JS, "export const value=':ok'"),
    );
    assert_eq!(page_text(&app).trim(), "undefined:1:ok");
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
fn forge_policy_blocks_bases_and_foreign_form_destinations() {
    for method in ["get", "post"] {
        for (action, allowed) in [
            ("https://example.org:444/x", false),
            ("http://example.org/x", false),
            ("/hop", true),
        ] {
            let html = format!(
                r#"<base id=earlier href="https://other.example/"><base href="https://changed.example/"><form method={method} id=f action="{action}"><button id=b>send</button></form><p id=x></p>
                <script>const before=document.baseURI;document.getElementById('earlier').remove();if(before===document.baseURI)document.getElementById('x').textContent=document.baseURI;</script>"#
            );
            let (mut app, table) = visit(
                Table::default()
                    .reply(
                        DOC,
                        200,
                        &[MIME, (CSP, "base-uri 'none'; form-action 'self'")],
                        html.as_bytes(),
                    )
                    .redirect("https://example.org/hop", "https://other.example/stolen")
                    .redirect("https://example.org/hop?", "https://other.example/stolen"),
            );
            assert!(app.current.doc.script.is_some());
            assert!(page_text(&app).contains(DOC), "{}", page_text(&app));
            let page = Url::parse(DOC).unwrap();
            let mut scratch = td_alloc::Scratch::new(&app.window_budget).unwrap();
            assert_eq!(*laid(&app).tree().base(&page, &mut scratch).unwrap(), page);
            app.submit_form(by_id(&app, "f"), Some(by_id(&app, "b")));
            assert!(app.current.pending.is_none());
            if allowed {
                assert!(app.loading.as_ref().unwrap().request.forms.is_some());
            }
            settle(&mut app);
            if allowed {
                assert!(app.current.doc.resume.as_ref().unwrap().forms.is_some());
                app.reload();
                settle(&mut app);
                assert_eq!(table.urls().len(), 3);
                assert!(table
                    .urls()
                    .iter()
                    .all(|u| u.starts_with("https://example.org/")));
                continue;
            }
            let urls = table.urls();
            assert_eq!(urls.len(), 1, "{urls:?}");
            assert!(
                urls.iter()
                    .all(|url| url.starts_with("https://example.org/")),
                "{urls:?}"
            );
        }
    }
}

#[test]
fn interrupted_local_form_keeps_its_redirect_rule_across_tabs() {
    let (mut app, table) = visit(
        Table::default()
            .reply(
                DOC,
                200,
                &[MIME, (CSP, "form-action 'self'")],
                b"<form action=/hop id=f><button id=b>go</button></form><script>1</script>",
            )
            .redirect("https://example.org/hop?", "https://other.example/stop"),
    );
    app.submit_form(by_id(&app, "f"), Some(by_id(&app, "b")));
    assert!(app.new_tab(false));
    app.show_tab(0);
    settle(&mut app);
    assert!(app.current.doc.resume.as_ref().unwrap().forms.is_some());
    assert!(table
        .urls()
        .iter()
        .all(|u| u.starts_with("https://example.org/")));
}

#[test]
fn policy_refusal_precedes_any_external_request() {
    let html = br#"<base href="/"><p id=x>.</p><script src="/main.js"></script>
        <script nonce=A>document.getElementById('x').textContent='ran'</script>"#;
    let large = "a".repeat((256 << 10) + 1);
    let many = "script-src *, ".repeat(33);
    for extra in [
        "sandbox allow-scripts",
        "trusted-types",
        "require-sri-for script",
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
        // One refused takes no further field, and its page runs nothing.
        let runs = script::admit(&reply, &refused, grant).is_some_and(|mut grant| {
            let policy = grant.policy.as_mut();
            policy.is_none_or(|policy| policy.header("script-src *"))
        });
        assert_eq!(runs, expected);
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

const CDN: &str = "https://example.org:444/lib.js";
const LIBRARY: &str = "document.getElementById('x').textContent='ready'";
const CORS: (&str, &str) = ("access-control-allow-origin", "https://example.org");
const SCRIPT_TYPE: (&str, &str) = ("content-type", JS);

fn pinned(src: &str, attrs: &str, digest: &[u8]) -> String {
    let mut out = [0; 88];
    let n = td_encoding::base64_into(digest, &mut out).unwrap();
    let hash = std::str::from_utf8(&out[..n]).unwrap();
    format!(
        "<p id=x>.</p><script src='{src}' {attrs} integrity='sha{}-{hash}'></script>",
        digest.len() * 8
    )
}

#[test]
fn pinned_cdn_classics_need_a_public_anonymous_cors_response_and_a_matching_pin() {
    use td_primitives::sha::{Digest, Sha256, Sha384, Sha512};
    for digest in [
        Sha256::digest(LIBRARY.as_bytes()).to_vec(),
        Sha384::digest(LIBRARY.as_bytes()).to_vec(),
        Sha512::digest(LIBRARY.as_bytes()).to_vec(),
    ] {
        let mut html = pinned(CDN, "crossorigin=anonymous defer", &digest);
        html.push_str("<script src='/main.js'></script>");
        let (app, table) = visit(
            Table::default()
                .reply(
                    DOC,
                    200,
                    &[
                        MIME,
                        (CSP, "script-src 'self' https://example.org:444"),
                        ("set-cookie", "page=yes; Secure; Path=/"),
                    ],
                    html.as_bytes(),
                )
                .reply(
                    CDN,
                    200,
                    &[SCRIPT_TYPE, CORS, ("set-cookie", "cdn=no; Secure; Path=/")],
                    LIBRARY.as_bytes(),
                )
                .page(MAIN, JS, "document.getElementById('x').textContent+='!'"),
        );
        assert_eq!(page_text(&app).trim(), "ready!");
        let mut sent = table.sent();
        assert_eq!(sent.remove(0), (DOC.into(), "".into()));
        // The two classic scripts can reach the server in either order.
        sent.sort_unstable();
        assert_eq!(
            sent,
            [(MAIN.into(), "page=yes".into()), (CDN.into(), "".into())]
        );
        assert_eq!(
            table.origins.lock().unwrap().as_slice(),
            ["https://example.org"]
        );
        assert!(table.reach().contains(&(CDN.into(), true)));
    }
}

#[test]
fn pinned_cdn_mime_integrity_and_cors_fail_closed_and_redirects_are_not_followed() {
    use td_primitives::sha::{Digest, Sha384};
    let html = pinned(CDN, "crossorigin", &Sha384::digest(LIBRARY.as_bytes()));
    for (status, fields, body) in [
        (200, vec![SCRIPT_TYPE], LIBRARY),
        (200, vec![SCRIPT_TYPE, CORS, CORS], LIBRARY),
        (
            200,
            vec![SCRIPT_TYPE, CORS],
            "document.getElementById('x').textContent='altered'",
        ),
        (
            200,
            vec![SCRIPT_TYPE, CORS, ("content-range", "bytes 0-7/8")],
            LIBRARY,
        ),
        (200, vec![("content-type", "text/plain"), CORS], LIBRARY),
        (302, vec![SCRIPT_TYPE, CORS, ("location", MAIN)], LIBRARY),
    ] {
        let (app, table) = visit(
            Table::default()
                .reply(DOC, 200, &[MIME], html.as_bytes())
                .reply(CDN, status, &fields, body.as_bytes())
                .page(MAIN, JS, LIBRARY),
        );
        assert_eq!(table.urls(), [DOC, CDN]);
        assert_eq!(page_text(&app).trim(), ".");
    }
}

#[test]
fn pinned_cdn_needs_explicit_opt_in_and_all_document_policies_before_request() {
    use td_primitives::sha::{Digest, Sha256};
    let digest = Sha256::digest(LIBRARY.as_bytes());
    let yes = pinned(CDN, "crossorigin", &digest);
    let meta = "<meta http-equiv=content-security-policy content=\"script-src 'self'\">";
    for (html, policy) in [
        (yes.clone(), "script-src 'self'"),
        (yes.clone(), "script-src https://example.org"),
        (yes.clone(), "script-src https: 'strict-dynamic'"),
        (format!("{yes}{meta}"), "script-src https:"),
        (yes.replace("sha256-", "sha512-"), "script-src *"),
        (yes.replace("https://", "http://"), "script-src *"),
        (yes.replace("sha256-", "unknown-"), "script-src *"),
        (pinned(CDN, "", &digest), "script-src *"),
        (
            pinned(CDN, "crossorigin=use-credentials", &digest),
            "script-src *",
        ),
        (pinned(CDN, "crossorigin=other", &digest), "script-src *"),
        (
            pinned(CDN, "crossorigin type=module", &digest),
            "script-src *",
        ),
        (pinned(CDN, "crossorigin async", &digest), "script-src *"),
        (
            format!("<script crossorigin src='{CDN}'></script>"),
            "script-src *",
        ),
    ] {
        let (_, table) = visit(
            Table::default()
                .reply(DOC, 200, &[MIME, (CSP, policy)], html.as_bytes())
                .reply(CDN, 200, &[SCRIPT_TYPE, CORS], LIBRARY.as_bytes()),
        );
        assert_eq!(table.urls(), [DOC], "{html} with {policy}");
    }
}

#[test]
fn pinned_cdn_obeys_script_disable_and_the_script_blocklist() {
    use td_primitives::sha::{Digest, Sha256};
    let url = "https://cdn.example/lib.js";
    let html = pinned(url, "crossorigin", &Sha256::digest(LIBRARY.as_bytes()));
    for script in [false, true] {
        let table = Arc::new(
            Table::default()
                .reply(DOC, 200, &[MIME], html.as_bytes())
                .reply(url, 200, &[SCRIPT_TYPE, CORS], LIBRARY.as_bytes()),
        );
        let mut app = if script {
            blocking_app(&table, "||cdn.example/lib.js$script\n")
        } else {
            app_over(table.clone())
        };
        app.script = script;
        app.open(DOC);
        settle(&mut app);
        assert_eq!(table.urls(), [DOC]);
        assert_eq!(page_text(&app).trim(), ".");
        if script {
            assert_eq!(app.current.tally.as_ref().unwrap().count(), 1);
        }
    }
}

#[test]
fn pinned_classics_resolve_imports_at_the_cdn_but_load_only_document_origin() {
    use td_primitives::sha::{Digest, Sha256};
    let js = r#"
        const x = document.getElementById('x');
        async function run() {
            try { await import('./module.js'); x.textContent = 'foreign'; }
            catch (_) { x.textContent = 'blocked'; }
            const local = await import('https://example.org/main.js');
            x.textContent += local.result;
        }
        run();
    "#;
    let html = pinned(CDN, "crossorigin", &Sha256::digest(js.as_bytes()));
    let (app, table) = visit(
        Table::default()
            .reply(
                DOC,
                200,
                &[MIME, (CSP, "script-src 'self' https://example.org:444")],
                html.as_bytes(),
            )
            .reply(CDN, 200, &[SCRIPT_TYPE, CORS], js.as_bytes())
            .page(MAIN, JS, "export const result=' and loaded'"),
    );
    assert_eq!(page_text(&app).trim(), "blocked and loaded");
    assert_eq!(table.urls(), [DOC, CDN, MAIN]);
}
