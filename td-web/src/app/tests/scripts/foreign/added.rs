//! Script-created external sources use the site trial.
use super::*;

fn trial(table: Table, isolated: bool) -> (App, Arc<Table>) {
    let table = Arc::new(table);
    let mut app = app_over(table.clone());
    if isolated {
        app.storage.isolate(app.renderer.budget());
    }
    trial_load(&mut app, HERE);
    assert_eq!(table.urls(), [HERE]);
    trial_toggle(&mut app, false);
    wait(&mut app, |a| {
        a.current.task.is_none()
            && a.current
                .doc
                .script
                .as_ref()
                .is_none_or(|s| s.request.is_none())
    });
    (app, table)
}

fn loader(set: &str, source: &str) -> String {
    format!(
        r#"<p>ok</p><script nonce=A>
        const p=document.querySelector('p'), s=document.createElement('script');
        s.onload=e=>{{if(e.target===s && !e.bubbles && e.isTrusted && document.currentScript===null)p.textContent+='+'}};
        s.onerror=e=>{{if(e.target===s && !e.bubbles && e.isTrusted && !e.message && !e.error)p.textContent+='-'}};
        s.src='{source}'; {set}; document.head.append(s);
    </script>"#
    )
}

#[test]
fn inserted_classic_runs_once_with_its_original_node_and_source() {
    let markup = format!(
        r#"<p>ok</p><script id=parser>
        const p=document.querySelector("p");
        if(document.currentScript===document.getElementById("parser"))p.textContent+="p";
        const s=document.createElement('script');
        s.src='{SCRIPT}';
        s.onload=e=>{{if(e.target===s && e.isTrusted && !e.bubbles && document.currentScript===null)p.textContent+='+'}};
        const section=document.createElement('section');
        section.append(s);
        document.body.append(section);
        s.src='/changed'; s.type='module'; s.integrity='bad';
        document.head.append(s);
        s.remove();
        for(let i=0;i<120;i++)document.createElement('b');
        Promise.resolve().then(()=>{{if(document.currentScript===null)p.textContent+='m'}});
    </script>"#
    );
    let body = b"if(document.currentScript===s)p.textContent+='!';
        Promise.resolve().then(()=>{if(document.currentScript===null)p.textContent+='m'});";
    for isolated in [false, true] {
        let (app, table) = trial(
            under("", &markup).reply(SCRIPT, 200, &[JS, COOKIE], body),
            isolated,
        );
        assert_eq!(page_text(&app).trim(), "okpm!m+");
        assert_eq!(table.urls(), [HERE, HERE, SCRIPT]);
        assert!(table.origins.lock().unwrap().is_empty());
        assert!(table
            .sent()
            .iter()
            .filter(|(u, _)| u == SCRIPT)
            .all(|(_, s)| s.is_empty()));
        assert!(table
            .reach()
            .iter()
            .filter(|(u, _)| u == SCRIPT)
            .all(|(_, p)| *p));
    }
}

#[test]
fn added_modules_need_cors_and_cannot_inherit_a_nonce() {
    let dep = "https://cdn.other.test/dep.js";
    let markup = loader("s.type='module'", SCRIPT);
    let body = b"import './dep.js'; if(document.currentScript===null)p.textContent+='!'";
    for (policy, granted, expected, count) in [
        ("script-src 'nonce-A' *.other.test", true, "ok!!+", 2),
        ("script-src 'nonce-A' *.other.test", false, "ok-", 1),
        ("script-src 'nonce-A' cdn.other.test/a.js", true, "ok-", 1),
        // Only the entry has proof of creation. Its import does not.
        ("script-src 'nonce-A' 'strict-dynamic' *", true, "ok-", 1),
    ] {
        let grant = if granted {
            GRANT
        } else {
            ("access-control-allow-origin", "null")
        };
        let (app, table) = trial(
            under(policy, &markup)
                .reply(SCRIPT, 200, &[JS, grant], body)
                .reply(dep, 200, &[JS, GRANT], RUN.as_bytes()),
            true,
        );
        assert_eq!(page_text(&app).trim(), expected);
        assert_eq!(table.urls().len(), count + 2, "{policy}");
        assert_eq!(table.origins.lock().unwrap().len(), count);
    }
}

const STRICT: &str = "script-src 'nonce-A' 'strict-dynamic'";

#[test]
fn strict_dynamic_only_satisfies_its_own_effective_directive_at_each_hop() {
    let hop = "https://hop.test/b.js";
    for (field, meta, visits, result) in [
        (
            STRICT,
            "script-src 'nonce-A' cdn.other.test hop.test",
            2,
            "ok!+",
        ),
        ("script-src 'nonce-A' cdn.other.test", STRICT, 1, "ok-"),
        (STRICT, "script-src 'nonce-A'", 0, "ok-"),
        (
            STRICT,
            "default-src 'strict-dynamic';script-src-elem 'nonce-A'",
            0,
            "ok-",
        ),
        (
            STRICT,
            "script-src 'none';script-src-elem 'nonce-A' 'STRICT-DYNAMIC'",
            2,
            "ok!+",
        ),
        (STRICT, "default-src 'nonce-A' 'strict-dynamic'", 2, "ok!+"),
    ] {
        let markup = format!(
            r#"<meta http-equiv={CSP} content="{meta}">{}"#,
            loader("", SCRIPT)
        );
        let (app, table) = trial(
            under(field, &markup)
                .redirect(SCRIPT, hop)
                .page(hop, JS.1, RUN),
            true,
        );
        assert_eq!(table.urls().len(), visits + 2, "{field} + {meta}");
        assert_eq!(page_text(&app).trim(), result);
    }
}

#[test]
fn strict_dynamic_uses_all_policy_slots_and_no_more() {
    for (last, headers, result) in [
        (STRICT, 32, "ok!+"),
        ("script-src 'nonce-A'", 32, "ok-"),
        (STRICT, 33, "ok"),
    ] {
        let field = vec![STRICT; headers].join(",");
        let prefix = format!(r#"<meta http-equiv={CSP} content="{STRICT}">"#).repeat(31);
        let markup = format!(
            r#"{prefix}<meta http-equiv={CSP} content="{last}">{}"#,
            loader("", SCRIPT)
        );
        let (app, table) = trial(under(&field, &markup).page(SCRIPT, JS.1, RUN), false);
        assert_eq!(page_text(&app).trim(), result);
        assert_eq!(asked_of(&table, SCRIPT), usize::from(result == "ok!+"));
    }
}

#[test]
fn created_modules_still_need_cors_under_strict_dynamic() {
    for (grant, expected) in [
        (GRANT, "ok!+"),
        (("access-control-allow-origin", "null"), "ok-"),
    ] {
        let markup = loader("s.type='module'", SCRIPT);
        let (app, table) = trial(
            under(STRICT, &markup).reply(SCRIPT, 200, &[JS, grant], RUN.as_bytes()),
            true,
        );
        assert_eq!(table.urls(), [HERE, HERE, SCRIPT]);
        assert_eq!(page_text(&app).trim(), expected);
    }
}

#[test]
fn a_created_module_cannot_borrow_a_nonce_for_a_cached_redirect() {
    let hop = "https://hop.test/b.js";
    for (other, expected) in [("hop.test", "ok!+"), ("", "ok!-")] {
        let policy = format!("{STRICT},script-src 'nonce-A' cdn.other.test {other}");
        let markup = format!(
            "<script nonce=A type=module src='{SCRIPT}'></script>{}",
            loader("s.type='module'", SCRIPT)
        );
        let (app, table) = trial(
            under(&policy, &markup)
                .reply(SCRIPT, 302, &[("location", hop), GRANT], b"")
                .reply(
                    hop,
                    200,
                    &[JS, ("access-control-allow-origin", "*")],
                    RUN.as_bytes(),
                ),
            true,
        );
        assert_eq!(table.urls(), [HERE, HERE, SCRIPT, hop]);
        assert_eq!(page_text(&app).trim(), expected);
    }
}

#[test]
fn current_script_uses_the_root_when_execution_begins() {
    for isolated in [false, true] {
        for (before, after, expected) in [
            (
                "document.head.append(s);root.append(s)",
                "document.head.append(s)",
                "null",
            ),
            (
                "root.append(s);document.head.append(s)",
                "root.append(s)",
                "s",
            ),
        ] {
            let markup = loader("", SCRIPT).replace(
                "document.head.append(s);",
                &format!(
                    "const box=document.createElement('div');document.body.append(box);
                const root=box.attachShadow({{mode:'open'}});{before};"
                ),
            );
            let body = format!(
                "if(document.currentScript==={expected})p.textContent+='1';
                {after};if(document.currentScript==={expected})p.textContent+='2'"
            );
            let (app, table) = trial(under("", &markup).page(SCRIPT, JS.1, &body), isolated);
            assert_eq!(table.urls(), [HERE, HERE, SCRIPT]);
            assert_eq!(page_text(&app).trim(), "ok12+", "{before}");
        }
    }
}

#[test]
fn a_parser_classic_moved_into_a_shadow_tree_also_has_no_current_script() {
    let markup = r#"<p>ok</p><div></div><script>
        const box=document.querySelector('div'), p=document.querySelector('p');
        box.attachShadow({mode:'open'}).append(document.getElementById('later'));
    </script><script id=later>if(document.currentScript===null)p.textContent+='!';</script>"#;
    let (app, _) = trial(under("", markup), true);
    assert_eq!(page_text(&app).trim(), "ok!");
}

#[test]
fn added_integrity_uses_the_connected_attribute_values() {
    let pin = |text: &str| {
        let mut out = [0; 64];
        td_encoding::base64_into(&Sha384::digest(text.as_bytes()), &mut out).unwrap();
        format!("sha384-{}", std::str::from_utf8(&out).unwrap())
    };
    for (mode, digest, visits, expected) in [
        ("anonymous", RUN, 1, "ok!+"),
        ("anonymous", "0", 1, "ok-"),
        ("use-credentials", RUN, 0, "ok-"),
        ("", RUN, 0, "ok-"),
    ] {
        let cors = if mode.is_empty() {
            String::new()
        } else {
            format!("s.crossOrigin='{mode}';")
        };
        let markup = loader(&format!("{cors}s.integrity='{}'", pin(digest)), SCRIPT).replace(
            "document.head.append(s);",
            "document.head.append(s);s.integrity='';s.crossOrigin=null;",
        );
        for policy in ["", STRICT] {
            let (app, table) = trial(
                under(policy, &markup).reply(SCRIPT, 200, &[JS, GRANT], RUN.as_bytes()),
                false,
            );
            assert_eq!(page_text(&app).trim(), expected);
            assert_eq!(asked_of(&table, SCRIPT), visits);
        }
    }
}

#[test]
fn only_create_element_can_start_a_script_and_not_from_inline_text() {
    let markup = format!(
        r#"<p>ok</p><div></div><script id=old>
        const p=document.querySelector("p"), d=document.querySelector("div");
        d.innerHTML="<script>p.textContent='bad'<\/script>";
        const parsed=d.firstChild;
        const copy=parsed.cloneNode(true);
        parsed.src='{SCRIPT}';
        document.head.append(parsed);
        copy.src='{SCRIPT}';document.body.append(copy);
        const inline=document.createElement('script');
        inline.textContent="p.textContent='bad'";
        document.body.append(inline);
        const old=document.getElementById("old");
        old.src='{SCRIPT}';document.head.append(old);
        const s=document.createElement('script');
        for(const cloned of [s.cloneNode(true), document.importNode(s,true)]) {{
            cloned.src='{SCRIPT}';
            document.body.append(cloned);
        }}
        document.head.append(s);
        s.onload=()=>p.textContent+='+';
        s.src='{SCRIPT}';
        s.src='/again';
    </script>"#
    );
    let (app, table) = trial(under("", &markup).page(SCRIPT, JS.1, RUN), false);
    assert_eq!(page_text(&app).trim(), "ok!+");
    assert_eq!(table.urls(), [HERE, HERE, SCRIPT]);
}

#[test]
fn added_scripts_follow_the_live_base_and_can_enqueue_more() {
    let markup = r#"<base href='https://cdn.other.test/'><p>ok</p><script>
        const p=document.querySelector('p');
        window.addEventListener('load',()=>p.textContent+='w');
        const s=document.createElement('script');
        s.src='a.js';s.onload=()=>p.textContent+='1';
        document.head.append(s);
        document.querySelector('base').remove();
    </script>"#;
    let next = "https://example.org/b.js";
    let body = "const next=document.createElement('script');
        next.onload=()=>p.textContent+='2';next.src='/b.js';document.body.append(next)";
    let (app, table) = trial(
        under("", markup)
            .page(SCRIPT, JS.1, body)
            .page(next, JS.1, RUN),
        false,
    );
    assert_eq!(page_text(&app).trim(), "okw1!2");
    assert_eq!(table.urls(), [HERE, HERE, SCRIPT, next]);
}

#[test]
fn added_sources_check_every_hop_and_never_expose_foreign_errors() {
    let hop = "https://hop.test/secret";
    let markup = loader("", SCRIPT);
    for (policy, mime, asked, expected) in [
        ("script-src 'nonce-A' *", JS.1, 1, "ok!+"),
        ("script-src 'nonce-A' *", "text/html", 1, "ok-"),
        ("script-src 'nonce-A' cdn.other.test", JS.1, 0, "ok-"),
    ] {
        let (app, table) = trial(
            under(policy, &markup).redirect(SCRIPT, hop).page(
                hop,
                mime,
                "p.textContent+='!'; throw new Error('secret')",
            ),
            true,
        );
        assert_eq!(page_text(&app).trim(), expected);
        assert_eq!(asked_of(&table, hop), asked);
    }
    let table = Arc::new(
        under("", &markup)
            .redirect(SCRIPT, hop)
            .page(hop, JS.1, RUN),
    );
    let mut app = blocking_app(&table, "||hop.test^$script\n");
    trial_load(&mut app, HERE);
    trial_toggle(&mut app, false);
    await_text(&mut app, "ok-");
    assert_eq!(table.urls(), [HERE, HERE, SCRIPT]);
}

#[test]
fn added_sources_have_the_same_redirect_and_byte_limits() {
    let markup = loader("", SCRIPT);
    for (hops, bytes, expected) in [
        (20, 4 << 20, "ok!+"),
        (21, 200, "ok-"),
        (20, (4 << 20) + 1, "ok-"),
    ] {
        let mut table = under("", &markup);
        let mut at = SCRIPT.to_string();
        for i in 0..hops {
            let next = format!("https://other.test/{i}");
            table = table.redirect(&at, &next);
            at = next;
        }
        let body = format!("{RUN}{}", " ".repeat(bytes - RUN.len()));
        let (app, table) = trial(table.page(&at, JS.1, &body), false);
        assert_eq!(page_text(&app).trim(), expected);
        assert_eq!(table.urls().len(), 2 + 21);
    }
}

#[test]
fn added_scripts_keep_the_fragment_refusal_before_the_module_map() {
    let markup = format!(
        r#"<p>ok</p><script>
        const p=document.querySelector('p');
        for(const type of ["","module"]) {{
            for(const fragment of ['#','#first','#second']) {{
                const s=document.createElement('script');
                s.type=type;
                s.src='{SCRIPT}'+fragment;
                s.onerror=()=>p.textContent+='-';
                document.head.append(s);
            }}
        }}
    </script>"#
    );
    let (app, table) = trial(
        under("", &markup).reply(SCRIPT, 200, &[JS, GRANT], RUN.as_bytes()),
        true,
    );
    assert_eq!(table.urls(), [HERE, HERE]);
    assert_eq!(page_text(&app).trim(), "ok------");
}

#[test]
fn only_a_classics_own_task_has_a_current_script() {
    let markup = r#"<p>ok</p><script id=s>
        const p=document.querySelector('p');
        if(document.currentScript===document.getElementById('s'))p.textContent+='s';
        Promise.resolve().then(()=>{if(document.currentScript===null)p.textContent+='m'});
    </script><script type=module>if(document.currentScript===null)p.textContent+='n'</script>
    <script async id=a src=/a></script>"#;
    let body = "if(document.currentScript===document.getElementById('a'))p.textContent+='a'";
    for isolated in [false, true] {
        let table = Arc::new(under("", markup).page("https://example.org/a", JS.1, body));
        let mut app = app_over(table.clone());
        if isolated {
            app.storage.isolate(app.renderer.budget());
        }
        trial_load(&mut app, HERE);
        wait(&mut app, |a| {
            a.current.task.is_none()
                && a.current
                    .doc
                    .script
                    .as_ref()
                    .is_none_or(|s| s.request.is_none())
        });
        assert_eq!(page_text(&app).trim(), "oksmna");
    }
}
