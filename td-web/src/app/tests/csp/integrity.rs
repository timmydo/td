use super::*;
use td_primitives::sha::{Digest, Sha256, Sha384, Sha512};

fn pin(bytes: &[u8]) -> String {
    let mut out = [0; 88];
    let n = td_encoding::base64_into(bytes, &mut out).unwrap();
    let text = std::str::from_utf8(&out[..n]).unwrap();
    format!("sha{}-{text}", bytes.len() * 8)
}

fn local(attributes: &str) {
    let body = format!("\u{feff}{LIBRARY}");
    let strong = pin(&Sha512::digest(body.as_bytes()));
    let wrong = pin(&Sha512::digest(LIBRARY.as_bytes()));
    let weak = pin(&Sha256::digest(body.as_bytes()));
    for (pins, runs) in [
        (format!("{weak} {wrong}"), false),
        (format!("{wrong} {weak}"), false),
        (format!("{weak} {wrong}\t{strong}"), true),
        (pin(&Sha384::digest(body.as_bytes())), true),
    ] {
        let html =
            format!("<p id=x>.</p><script src=main.js {attributes} integrity='{pins}'></script>");
        let (mut app, table) = visit(
            Table::default()
                .reply(
                    DOC,
                    200,
                    &[MIME, (CSP, "script-src 'self'")],
                    html.as_bytes(),
                )
                .page(MAIN, JS, &body),
        );
        assert_eq!(table.urls(), [DOC, MAIN], "{html}");
        assert_eq!(
            page_text(&app).trim(),
            if runs { "ready" } else { "." },
            "{html}"
        );
        if !runs {
            key(&mut app, "C-i");
            let text = framed_text(&mut app);
            assert!(text.contains("1 did not load or run"), "{text}");
        }
    }
}

#[test]
fn integrity_classic() {
    local("defer");
}

#[test]
fn integrity_async_classic() {
    local("async");
}

#[test]
fn integrity_module() {
    local("type=module");
}

#[test]
fn integrity_async_module() {
    local("type=module async");
}

#[test]
fn integrity_multiple_pins_on_an_anonymous_classic_still_need_cors() {
    let weak = pin(&Sha256::digest(LIBRARY.as_bytes()));
    let strong = pin(&Sha512::digest(LIBRARY.as_bytes()));
    let wrong = pin(&Sha512::digest(b"other"));
    for (pins, cors, runs) in [
        (format!("{weak} {wrong}"), true, false),
        (format!("{wrong} {strong}"), true, true),
        (format!("{wrong} {strong}"), false, false),
    ] {
        let html =
            format!("<p id=x>.</p><script src='{CDN}' crossorigin integrity='{pins}'></script>");
        let mut fields = vec![SCRIPT_TYPE];
        if cors {
            fields.push(CORS);
        }
        let (app, table) = visit(
            Table::default()
                .reply(DOC, 200, &[MIME], html.as_bytes())
                .reply(CDN, 200, &fields, LIBRARY.as_bytes()),
        );
        assert_eq!(table.urls(), [DOC, CDN]);
        assert_eq!(page_text(&app).trim(), if runs { "ready" } else { "." });
    }
}

#[test]
fn integrity_mismatch_never_gathers_dependencies() {
    let wrong = pin(&Sha256::digest(b"other"));
    for mode in ["", "async"] {
        let html = format!(
            "<p id=x>.</p><script type=module {mode} src=/main.js integrity='{wrong}'></script>"
        );
        let (app, table) = visit(
            Table::default()
                .reply(DOC, 200, &[MIME], html.as_bytes())
                .page(MAIN, JS, "import './lib.js'")
                .page(LIB, JS, LIBRARY),
        );
        assert_eq!(table.urls(), [DOC, MAIN]);
        assert_eq!(page_text(&app).trim(), ".");
    }
}

#[test]
fn integrity_checked_on_cache_hits_from_the_original_element() {
    let body = format!("\u{feff}{LIBRARY}");
    let right = pin(&Sha384::digest(body.as_bytes()));
    let wrong = pin(&Sha384::digest(LIBRARY.as_bytes()));
    let html = format!(
        r#"<p id=x>.</p>
        <script type=module src=/main.js></script>
        <script type=module async id=a src=/main.js integrity='{wrong}'></script>
        <script type=module async id=b src=/main.js integrity='{right}'></script>
        <script>
        const t=document.getElementById('x');
        const a1=document.getElementById('a'), b1=document.getElementById('b');
        a1.addEventListener('error',()=>t.textContent+='!');
        b1.addEventListener('load',()=>t.textContent+='+');
        a1.integrity='{right}';
        b1.integrity='{wrong}';
        </script>"#
    );
    let (app, table) = visit(
        Table::default()
            .reply(DOC, 200, &[MIME], html.as_bytes())
            .page(MAIN, JS, &body),
    );
    assert_eq!(table.urls(), [DOC, MAIN]);
    assert_eq!(page_text(&app).trim(), "ready!+");
}

#[test]
fn integrity_mismatch_does_not_poison_an_independent_module_entry() {
    let body = format!("\u{feff}{LIBRARY}");
    let right = pin(&Sha512::digest(body.as_bytes()));
    let wrong = pin(&Sha256::digest(LIBRARY.as_bytes()));
    let html = format!(
        r#"<p id=x>.</p>
        <script type=module src=main.js integrity='{wrong}'></script>
        <script type=module src=main.js integrity='{right}'></script>
        <script type=module src=main.js integrity='{wrong}'></script>"#
    );
    let table = Arc::new(
        Table::default()
            .reply(DOC, 200, &[MIME], html.as_bytes())
            .page(MAIN, JS, &body),
    );
    let mut app = app_over(table.clone());
    app.storage.isolate(app.renderer.budget());
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    assert_eq!(table.urls(), [DOC, MAIN, MAIN]);
    assert_eq!(page_text(&app).trim(), "ready");
    key(&mut app, "C-i");
    let text = framed_text(&mut app);
    assert!(text.contains("2 did not load or run"), "{text}");
}

#[test]
fn integrity_never_overrides_source_policy() {
    let right = pin(&Sha256::digest(LIBRARY.as_bytes()));
    let invalid_strong = format!("{right} sha512-short");
    for mode in ["", "async", "type=module", "type=module async"] {
        for (url, pin, policy) in [
            (MAIN, right.as_str(), "script-src 'none'"),
            (MAIN, invalid_strong.as_str(), "script-src *"),
            (MAIN, "sha256-short", "script-src *"),
            (MAIN, "unknown-abc", "script-src *"),
            (MAIN, "", "script-src *"),
            (CDN, right.as_str(), "script-src *"),
        ] {
            let html =
                format!("<p id=x>.</p><script {mode} src='{url}' integrity='{pin}'></script>");
            let (app, table) = visit(
                Table::default()
                    .reply(DOC, 200, &[MIME, (CSP, policy)], html.as_bytes())
                    .reply(url, 200, &[SCRIPT_TYPE, CORS], LIBRARY.as_bytes()),
            );
            assert_eq!(table.urls(), [DOC], "{html} with {policy}");
            assert_eq!(page_text(&app).trim(), ".");
        }
    }
}

#[test]
fn integrity_cannot_authorize_inline_code() {
    let wrong = pin(&Sha256::digest(b"other"));
    for mode in ["", "type=module", "type=module async"] {
        let html = format!("<p id=x>.</p><script {mode} integrity='{wrong}'>{LIBRARY}</script>");
        let (mut app, _) = visit(Table::default().reply(DOC, 200, &[MIME], html.as_bytes()));
        assert_eq!(page_text(&app).trim(), ".");
        key(&mut app, "C-i");
        let text = framed_text(&mut app);
        assert!(
            text.contains("1 with an attribute td-web does not support"),
            "{text}"
        );
    }
}

#[test]
fn integrity_checks_the_four_mib_file_boundary_including_the_bom() {
    let mut body = format!("\u{feff}{LIBRARY}//");
    body.push_str(&" ".repeat((4 << 20) - body.len()));
    for expected in ["ready", "."] {
        let html = pinned(MAIN, "type=module", &Sha256::digest(body.as_bytes()));
        let (app, table) = visit(
            Table::default()
                .reply(DOC, 200, &[MIME], html.as_bytes())
                .page(MAIN, JS, &body),
        );
        assert_eq!(table.urls(), [DOC, MAIN]);
        assert_eq!(page_text(&app).trim(), expected);
        body.push(' ');
    }
}
