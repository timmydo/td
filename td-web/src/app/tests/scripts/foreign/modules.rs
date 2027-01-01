//! The site trial applies to every module request, including cache hits.
use super::*;

const FINAL: &str = "https://hop.test/v2/app.js";
const NULL: (&str, &str) = ("access-control-allow-origin", "null");

fn idle(app: &mut App) {
    wait(app, |a| {
        a.current.task.is_none()
            && a.current
                .doc
                .script
                .as_ref()
                .is_none_or(|s| s.request.is_none())
    });
}

fn enabled(table: Table) -> (App, Arc<Table>) {
    let table = Arc::new(table);
    let mut app = app_over(table.clone());
    trial_load(&mut app, HERE);
    idle(&mut app);
    assert_eq!(table.urls(), [HERE]);
    trial_toggle(&mut app, false);
    idle(&mut app);
    (app, table)
}

#[cfg(test)]
mod import_map {
    use super::*;
    use td_primitives::sha::Sha256;

    const MAP: &str = r#"{"imports":{"widget/client":"https://hop.test/v2/app.js"}}"#;
    const ENTRY: &[u8] = b"import * as client from 'widget/client';
        import('widget/client').then(m=>{
           if (client === m) document.querySelector('p').textContent=m.chart;
        })";

    fn page(map: &str, hosts: &str, cors: (&str, &str)) -> Table {
        let mut digest = [0; 44];
        td_encoding::base64_into(&Sha256::digest(MAP.as_bytes()), &mut digest).unwrap();
        let hash = std::str::from_utf8(&digest).unwrap();
        let policy = format!("script-src cdn.other.test {hosts} 'sha256-{hash}'");
        let markup = format!(
            "<p>loading</p><script type=importmap>{map}</script>
            <script type=module src='{SCRIPT}'></script>"
        );
        under(&policy, &markup)
            .reply(SCRIPT, 200, &[JS, GRANT], ENTRY)
            .reply(FINAL, 200, &[JS, cors], b"export const chart='ready'")
    }

    #[test]
    fn a_hashed_map_names_a_shared_module_only_after_site_permission() {
        let (app, table) = enabled(page(MAP, "hop.test", GRANT));
        assert_eq!(table.urls(), [HERE, HERE, SCRIPT, FINAL]);
        assert_eq!(page_text(&app).trim(), "ready");
        assert_eq!(*table.origins.lock().unwrap(), [GRANT.1, GRANT.1]);
    }

    #[test]
    fn a_map_does_not_authorize_itself_or_the_dependency() {
        for (map, hosts, cors, fetched) in [
            (format!(" {MAP}"), "hop.test", GRANT, 0),
            (MAP.into(), "", GRANT, 0),
            (MAP.into(), "hop.test", NULL, 1),
        ] {
            let (app, table) = enabled(page(&map, hosts, cors));
            assert_eq!(asked_of(&table, FINAL), fetched);
            assert_eq!(page_text(&app).trim(), "loading");
        }
    }
}

#[test]
fn imports_use_the_response_base_and_cors_for_each_request() {
    let lib = "https://hop.test/v2/lib.js";
    let dynamic = "https://hop.test/v2/extra.js";
    let entry = b"import {v} from './lib.js'; const p=document.querySelector('p');
        p.textContent+=v; import('./extra.js').then(m=>p.textContent+=m.x)";
    for attr in ["", "async"] {
        let markup = format!("<p>ok</p><script type=module {attr} src='{SCRIPT}'></script>");
        let table = Arc::new(
            under("script-src cdn.other.test hop.test", &markup)
                .reply(SCRIPT, 302, &[("location", FINAL), GRANT, COOKIE], b"")
                .reply(FINAL, 200, &[JS, NULL, COOKIE], entry)
                .reply(lib, 200, &[JS, GRANT, COOKIE], b"export const v='+'")
                .reply(dynamic, 200, &[JS, GRANT, COOKIE], b"export const x='!'"),
        );
        let mut app = app_over(table.clone());
        if attr == "async" {
            app.storage.isolate(app.renderer.budget());
        }
        trial_load(&mut app, HERE);
        idle(&mut app);
        assert_eq!(table.urls(), [HERE]);
        trial_toggle(&mut app, false);
        idle(&mut app);
        assert_eq!(table.urls(), [HERE, HERE, SCRIPT, FINAL, lib, dynamic]);
        assert_eq!(page_text(&app).trim(), "ok+!");
        assert_eq!(
            *table.origins.lock().unwrap(),
            [GRANT.1, "null", GRANT.1, GRANT.1]
        );
        assert!(table
            .sent()
            .iter()
            .filter(|(u, _)| u != HERE)
            .all(|(_, s)| s.is_empty()));
        assert!(table
            .reach()
            .iter()
            .filter(|(u, _)| u != HERE)
            .all(|(_, p)| *p));
        for target in [SCRIPT, FINAL] {
            let mut out = app.cookies.header_buffer().unwrap();
            app.cookies.header(
                &Url::parse(target).unwrap(),
                crate::cookies::Context::SameSite,
                &mut out,
            );
            assert_eq!(out.as_str(), "");
        }
    }
}

#[test]
fn a_cross_origin_redirect_needs_cors_at_both_ends_and_each_policy() {
    for (list, first, second, visits, expected) in [
        (
            "*.other.test/a.js hop.test/elsewhere/",
            true,
            true,
            2,
            "ok!",
        ),
        ("*.other.test/b.js hop.test", true, true, 0, "ok"),
        ("*.other.test", true, true, 1, "ok"),
        ("https:", false, true, 1, "ok"),
        ("*", true, false, 2, "ok"),
        ("*", true, true, 2, "ok!"),
    ] {
        let markup = format!(
            "<meta http-equiv={CSP} content='script-src {list}'><p>ok</p>
            <script type=module src='{SCRIPT}'></script>"
        );
        let (app, table) = enabled(
            under("script-src *", &markup)
                .reply(
                    SCRIPT,
                    302,
                    &[("location", FINAL), if first { GRANT } else { NULL }],
                    b"",
                )
                .reply(
                    FINAL,
                    200,
                    &[JS, if second { NULL } else { GRANT }],
                    RUN.as_bytes(),
                ),
        );
        assert_eq!(table.urls().len(), 2 + visits, "{list}");
        assert_eq!(page_text(&app).trim(), expected, "{list}");
    }
}

#[test]
fn classic_and_module_lists_match_paths_hosts_ports_and_wildcards() {
    for list in [
        "cdn.other.test/a.js",
        "*.other.test:443/",
        "https://*.test/a.js",
        "cdn.other.test:*/%61.js",
    ] {
        let markup = format!(
            "<p>ok</p><script src='{SCRIPT}'></script>
           <script type=module src='{SCRIPT}'></script>"
        );
        let (app, table) = enabled(under(&format!("script-src {list}"), &markup).reply(
            SCRIPT,
            200,
            &[JS, GRANT],
            RUN.as_bytes(),
        ));
        assert_eq!(page_text(&app).trim(), "ok!!", "{list}");
        assert_eq!(table.urls(), [HERE, HERE, SCRIPT, SCRIPT]);
    }
    for list in [
        "cdn.other.test/other",
        "*.cdn.other.test",
        "*.other.test:444",
        "*.other.test 'strict-dynamic'",
    ] {
        let (app, table) =
            enabled(under(&format!("script-src {list}"), TAG).page(SCRIPT, JS.1, RUN));
        assert_eq!(page_text(&app).trim(), "ok", "{list}");
        assert_eq!(table.urls(), [HERE, HERE]);
    }
}

#[test]
fn imports_without_cors_or_a_url_grant_do_not_run() {
    for (list, grant, visits, expected) in [
        ("*.other.test", true, 1, "ok!"),
        ("*.other.test", false, 1, "ok"),
        ("'self'", true, 0, "ok"),
        ("*.other.test 'strict-dynamic'", true, 0, "ok"),
    ] {
        let policy = format!("script-src 'nonce-X' {list}");
        for body in [
            format!("import '{SCRIPT}'"),
            format!("import('{SCRIPT}').catch(()=>0)"),
        ] {
            let markup = format!("<p>ok</p><script nonce=X type=module>{body}</script>");
            let (app, table) = enabled(under(&policy, &markup).reply(
                SCRIPT,
                200,
                &[JS, if grant { GRANT } else { NULL }],
                RUN.as_bytes(),
            ));
            assert_eq!(asked_of(&table, SCRIPT), visits, "{list} {body}");
            assert_eq!(page_text(&app).trim(), expected, "{list} {body}");
        }
    }
}

#[test]
fn an_entry_nonce_cannot_grant_a_cached_redirect_to_an_import() {
    let hop = "https://hidden.test/path";
    for (extra, expected) in [("hidden.test", "ok!!"), ("", "ok!")] {
        let markup = format!(
            "<p>ok</p><script type=module nonce=A src='{SCRIPT}'></script>
            <script nonce=A type=module>import '{SCRIPT}'; {RUN}</script>"
        );
        let policy = format!("script-src 'nonce-A' cdn.other.test hop.test {extra}");
        let (app, table) = enabled(
            under(&policy, &markup)
                .reply(SCRIPT, 302, &[("location", hop), GRANT], b"")
                .reply(hop, 302, &[("location", FINAL), NULL], b"")
                .reply(FINAL, 200, &[JS, NULL], RUN.as_bytes()),
        );
        assert_eq!(table.urls(), [HERE, HERE, SCRIPT, hop, FINAL]);
        assert_eq!(page_text(&app).trim(), expected, "{extra}");
    }
}

#[test]
fn module_integrity_never_enables_opaque_classics_or_credentials() {
    let first = "https://example.org/redirect";
    let pin = |text: &str| {
        let mut out = [0; 64];
        td_encoding::base64_into(&Sha384::digest(text.as_bytes()), &mut out).unwrap();
        format!("sha384-{}", std::str::from_utf8(&out).unwrap())
    };
    for (attrs, value, visits, expected) in [
        ("type=module", RUN, 1, "ok!"),
        ("type=module async", RUN, 1, "ok!"),
        ("type=module", "0", 1, "ok"),
        ("type=module crossorigin=use-credentials", RUN, 0, "ok"),
        ("", RUN, 0, "ok"),
        ("async", RUN, 0, "ok"),
    ] {
        for src in [SCRIPT, first] {
            let markup = format!(
                "<p>ok</p><script {attrs} src='{src}' integrity='{}'></script>",
                pin(value)
            );
            let table = Arc::new(under("", &markup).redirect(first, SCRIPT).reply(
                SCRIPT,
                200,
                &[JS, GRANT],
                RUN.as_bytes(),
            ));
            let mut app = app_over(table.clone());
            trial_load(&mut app, HERE);
            idle(&mut app);
            assert_eq!(asked_of(&table, SCRIPT), 0);
            trial_toggle(&mut app, false);
            idle(&mut app);
            assert_eq!(asked_of(&table, SCRIPT), visits, "{attrs} {src}");
            assert_eq!(page_text(&app).trim(), expected, "{attrs} {src}");
        }
    }
}

#[test]
fn module_redirect_and_source_bounds_apply_per_import() {
    for (hops, bytes, expected) in [
        (20, 4 << 20, "ok!"),
        (21, 200, "ok"),
        (20, (4 << 20) + 1, "ok"),
    ] {
        let markup = format!("<p>ok</p><script type=module>import '{SCRIPT}'</script>");
        let mut table = under("", &markup);
        let mut at = SCRIPT.to_string();
        for i in 0..hops {
            let next = format!("https://other.test/{i}");
            table = table.reply(
                &at,
                302,
                &[("location", &next), if i == 0 { GRANT } else { NULL }],
                b"",
            );
            at = next;
        }
        let body = format!("{RUN}{}", " ".repeat(bytes - RUN.len()));
        let (app, table) = enabled(table.reply(&at, 200, &[JS, NULL], body.as_bytes()));
        assert_eq!(table.urls().len(), 2 + 21);
        assert_eq!(page_text(&app).trim(), expected);
    }
}

#[test]
fn browser_refusals_are_visible_without_a_page_policy() {
    let markup = format!(
        "<p>ok</p><script type=module>import 'http://example.org/lib.js'</script>
        <script src='{SCRIPT}' crossorigin=use-credentials></script>
        <script type=module crossorigin=use-credentials src='{SCRIPT}'></script>"
    );
    let (mut app, table) = enabled(under("", &markup));
    assert_eq!(table.urls(), [HERE, HERE]);
    app.message = None;
    let status = app.status_text().to_string();
    assert!(
        status.contains("3 scripts not run, 2 from other sites"),
        "{status}"
    );
    key(&mut app, "C-i");
    let info = framed_text(&mut app);
    assert!(info.contains("cdn.other.test"), "{info}");
    assert!(info.contains("page or file not over https"), "{info}");
}

#[test]
fn a_redirect_refused_without_a_nonce_can_still_load_with_one() {
    let policy = "script-src 'nonce-A' cdn.other.test";
    for attr in ["", "async"] {
        let markup = format!(
            "<p>ok</p><script type=module src='{SCRIPT}'></script>
            <script {attr} type=module nonce=A src='{SCRIPT}'></script>"
        );
        let (app, table) = enabled(
            under(policy, &markup)
                .reply(SCRIPT, 302, &[("location", FINAL), GRANT], b"")
                .reply(FINAL, 200, &[JS, NULL], RUN.as_bytes()),
        );
        assert_eq!(table.urls(), [HERE, HERE, SCRIPT, SCRIPT, FINAL]);
        assert_eq!(page_text(&app).trim(), "ok!");
    }
}

#[test]
fn an_anonymous_redirect_cannot_be_reused_by_a_credentialed_element() {
    let local = "https://example.org/entry";
    let allowed = "<script type=module src=/entry></script>";
    let refused = "<script type=module src=/entry crossorigin=use-credentials></script>";
    for (first, second, requests) in [(allowed, refused, 1), (refused, allowed, 2)] {
        let markup = format!("<p>ok</p>{first}{second}");
        let table = Arc::new(under("", &markup).redirect(local, SCRIPT).reply(
            SCRIPT,
            200,
            &[JS, GRANT],
            RUN.as_bytes(),
        ));
        let mut app = app_over(table.clone());
        trial_load(&mut app, HERE);
        idle(&mut app);
        assert_eq!(asked_of(&table, SCRIPT), 0);
        let before = asked_of(&table, local);
        trial_toggle(&mut app, false);
        idle(&mut app);
        assert_eq!(asked_of(&table, local), before + requests);
        assert_eq!(asked_of(&table, SCRIPT), 1);
        assert_eq!(page_text(&app).trim(), "ok!");
        app.message = None;
        let status = app.status_text().to_string();
        assert!(
            status.contains("1 script from other sites not run"),
            "{status}"
        );
    }
}
