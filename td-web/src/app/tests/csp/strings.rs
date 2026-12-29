//! Compiling page strings needs the effective document policy on every turn.
use super::*;

fn start(isolated: bool, headers: &[(&str, &str)], html: &str) -> App {
    let table = Arc::new(Table::default().reply(DOC, 200, headers, html.as_bytes()));
    let mut app = app_over(table);
    if isolated {
        app.storage.isolate(app.renderer.budget());
    }
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    wait(&mut app, |app| {
        app.current.task.is_none() && app.timer_wait().is_none()
    });
    app
}

fn check(isolated: bool, rules: &[&str], meta: &str, permitted: bool) {
    let mut headers = vec![MIME];
    headers.extend(rules.iter().map(|&rule| (CSP, rule)));
    let html = format!(
        r#"{meta}<p id=out>.</p><input id=p type=password value=secret>
    <script nonce=X>
        const out=document.getElementById('out');
        function report(f) {{ try {{ out.textContent+=f() }} catch(e) {{ out.textContent+=e.name==='EvalError'?'!':e.name }} }}
        report(()=>{{const mine=4;return eval('mine+1')}});
        report(()=>(0,eval)('3+3'));
        report(()=>new Function('return 7')());
        report(()=>Function('return document.getElementById("p").value||8')());
        setTimeout("document.getElementById('out').textContent+='t'",0);
        setTimeout(()=>report(()=>eval("'f'")),0);
    </script>"#
    );
    let app = start(isolated, &headers, &html);
    assert_eq!(
        page_text(&app).trim(),
        if permitted { ".5678tf" } else { ".!!!!!" },
        "isolated={isolated} {rules:?} {meta}"
    );
}

#[test]
fn strings_in_a_page_use_the_document_policy() {
    for isolated in [false, true] {
        check(isolated, &[], "", true);
        check(isolated, &["script-src 'nonce-X' 'unsafe-eval'"], "", true);
        check(
            isolated,
            &["default-src 'unsafe-eval'; script-src-elem 'nonce-X'"],
            "",
            true,
        );
        check(
            isolated,
            &["script-src-elem 'nonce-X'; connect-src 'none'"],
            "",
            true,
        );
    }
}

#[test]
fn every_effective_script_policy_must_permit_strings() {
    for isolated in [false, true] {
        let grant = "script-src 'nonce-X' 'unsafe-eval'";
        let deny = "script-src 'nonce-X'";
        check(isolated, &[deny], "", false);
        check(isolated, &[grant, deny], "", false);
        check(isolated, &[deny, grant], "", false);
        check(
            isolated,
            &["default-src 'none'; script-src-elem 'nonce-X' 'unsafe-eval'"],
            "",
            false,
        );
        check(
            isolated,
            &["default-src 'unsafe-eval'; script-src 'nonce-X'"],
            "",
            false,
        );
        check(
            isolated,
            &[grant],
            r#"<meta http-equiv=content-security-policy content="script-src 'nonce-X'">"#,
            false,
        );
    }
}

#[test]
fn granting_page_strings_does_not_grant_worker_strings() {
    let page = r#"<p id=out>start</p><script>
        const out=document.getElementById('out');
        const w=new Worker('/main.js');
        w.onmessage=e=>out.textContent=eval("'page:'")+e.data;
        w.onerror=()=>out.textContent='worker error';
    </script>"#;
    let worker = r#"try{postMessage(new Function('return 42')())}catch(e){postMessage(e.name)}"#;
    for isolated in [false, true] {
        let table = Arc::new(
            Table::default()
                .page(DOC, "text/html", page)
                .page(MAIN, JS, worker),
        );
        let mut app = app_over(table);
        if isolated {
            app.storage.isolate(app.renderer.budget());
        }
        app.script = true;
        app.open(DOC);
        settle(&mut app);
        wait(&mut app, |app| {
            app.current.task.is_none() && app.timer_wait().is_none()
        });
        assert_eq!(page_text(&app).trim(), "page:EvalError");
    }
}
