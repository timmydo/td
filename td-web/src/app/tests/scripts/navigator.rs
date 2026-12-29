use super::*;

#[test]
fn page_identifies_the_requesting_browser_and_keeps_credentials() {
    let (app, table) = visit(
        true,
        200,
        HTML,
        r#"<p id=t>before</p><script>
        const n=navigator;
        document.getElementById("t").textContent=[n.userAgent,n.language,n.languages.join(","),
            n.onLine,typeof n.credentials.get].join("|");
    </script>"#,
    );
    assert_eq!(
        page_text(&app).trim(),
        format!("{}|en-US|en-US|true|function", crate::fetch::USER_AGENT)
    );
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn real_random_values_and_uuids_are_available_without_a_request() {
    let (app, table) = visit(
        true,
        200,
        HTML,
        r#"<p id=t>before</p><script>
        const bytes=new Uint8Array(64);
        const a=crypto.randomUUID(),b=crypto.randomUUID();
        const same=crypto.getRandomValues(bytes)===bytes;
        let any=false;
        for(const v of bytes)any=any||v!==0;
        document.getElementById("t").textContent=[same,any,a!==b,a.length,a[14],
            "89ab".includes(a[19])].join("|");
    </script>"#,
    );
    assert_eq!(page_text(&app).trim(), "true|true|true|36|4|true");
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn a_secure_base_does_not_grant_uuid_to_an_http_document() {
    let url = "http://example.org/page";
    let markup = r#"<base href="https://example.org/"><p id=t>before</p><script>
        const a=new Int16Array(8);
        document.getElementById("t").textContent=[typeof crypto.randomUUID,crypto.getRandomValues(a)===a].join("|");
    </script>"#;
    let mut app = app_over(Arc::new(site().page(url, "text/html", markup)));
    app.script = true;
    app.open(url);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "undefined|true");
}

#[test]
fn worker_has_the_same_browser_identity_and_its_own_random_values() {
    let source = "https://example.org/user.js";
    let table=Arc::new(site().page(HERE,"text/html",r#"<p id=t>before</p><script>
        const w=new Worker('/user.js'),t=document.getElementById("t");
        w.onmessage=e=>t.textContent=e.data;
        w.onerror=()=>t.textContent="error";
    </script>"#).page(source,"text/javascript",r#"
        try {
            const a=new Uint8Array(16);
            postMessage([navigator.userAgent,navigator.language,navigator.onLine,typeof navigator.credentials,
               crypto.getRandomValues(a)===a,crypto.randomUUID().length].join("|"));
        }catch{postMessage("missing")}
        close();
    "#));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    wait(&mut app, |app| page_text(app).trim() != "before");
    assert_eq!(
        page_text(&app).trim(),
        format!("{}|en-US|true|undefined|true|36", crate::fetch::USER_AGENT)
    );
    assert_eq!(table.urls(), [HERE, source]);
}
