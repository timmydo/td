//! `upgrade-insecure-requests`, `base-uri` and `form-action` on a page
//! with script.
use super::*;

const CSP: &str = "content-security-policy";
const PNG: (&str, &str) = ("content-type", "image/png");
const CSS: (&str, &str) = ("content-type", "text/css");
const BLOCKED: &str = "form blocked by content security policy";

fn load(from: &str, policy: &str, markup: &str, table: Table) -> (App, Arc<Table>) {
    let table = Arc::new(table.reply(from, 200, &[HTML[0], (CSP, policy)], markup.as_bytes()));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(from);
    settle(&mut app);
    relaid(&mut app);
    pictured(&mut app);
    assert!(app.current.doc.script.is_some(), "{policy}");
    (app, table)
}

fn asked(table: &Table) -> Vec<String> {
    table.urls().into_iter().skip(1).collect()
}

#[test]
fn a_form_goes_where_its_list_lets_it_and_so_does_each_redirect() {
    const PAY: &str = "https://pay.test/go";
    const DONE: &str = "https://done.test/";
    for method in ["get", "post"] {
        for (policy, action, hops, blocked) in [
            ("form-action 'none'", "/go", 0, true),
            ("form-action 'self'", PAY, 0, true),
            ("form-action 'self' done.test", PAY, 0, true),
            ("form-action pay.test", "/go", 0, true),
            ("form-action *.pay.test", PAY, 0, true),
            ("form-action pay.test", PAY, 1, true),
            // A redirect is judged without the list's paths.
            ("form-action pay.test/go done.test/x", PAY, 2, false),
            ("form-action https:", PAY, 2, false),
            ("form-action *, form-action pay.test", PAY, 1, true),
            (
                "img-src 'none'; default-src 'none'; script-src 'unsafe-inline'",
                PAY,
                2,
                false,
            ),
        ] {
            let html = format!(
                "<form method={method} id=f action='{action}'><button>go</button></form>
                <script>1</script>"
            );
            let table = Table::default()
                .redirect(PAY, DONE)
                .redirect(&format!("{PAY}?"), DONE)
                .page(DONE, "text/html", "<p>done");
            let (mut app, table) = load(HERE, policy, &html, table);
            app.submit_form(by_id(&app, "f"), None);
            settle(&mut app);
            let said = format!("{method} {policy} {action}");
            let asked = asked(&table);
            assert_eq!(asked.len(), hops, "{said} {asked:?}");
            assert_eq!(page_text(&app).contains("done"), !blocked, "{said}");
            if hops == 0 {
                assert_eq!(app.message.as_deref(), Some(BLOCKED), "{said}");
            } else if blocked {
                assert!(
                    page_text(&app).contains("redirect blocked by content security policy"),
                    "{said}"
                );
                app.reload();
                settle(&mut app);
                assert!(!table.urls().iter().any(|url| url == DONE), "{said}");
            }
        }
    }
}

#[test]
fn an_upgrading_page_asks_nothing_over_http() {
    let html = "<link rel=stylesheet href='http://css.other.test/a.css'>
        <p class=hidden>extra</p><p id=t>.</p><img src='http://img.other.test/a.png'>
        <script src='http://example.org/a.js'></script>
        <script>fetch('http://example.org/b').then(r=>r.text())
            .then(text=>{document.getElementById('t').textContent=text})</script>";
    let table = || {
        Table::default()
            .reply(
                "https://css.other.test/a.css",
                200,
                &[CSS],
                b".hidden{display:none}",
            )
            // Every hop is.
            .redirect("https://img.other.test/a.png", "http://cdn.test/a.png")
            .reply(
                "https://cdn.test/a.png",
                200,
                &[PNG],
                &png(23, 16, [1, 2, 3]),
            )
            .page("https://example.org/a.js", "text/javascript", "1")
            .page("https://example.org/b", "text/plain", "fetched")
    };
    let (mut app, asks) = load(HERE, "upgrade-insecure-requests", html, table());
    wait(&mut app, |app| page_text(app).contains("fetched"));
    let mut urls = asked(&asks);
    urls.sort_unstable();
    assert_eq!(
        urls,
        [
            "https://cdn.test/a.png",
            "https://css.other.test/a.css",
            "https://example.org/a.js",
            "https://example.org/b",
            "https://img.other.test/a.png",
        ]
    );
    assert_eq!(fits(&app).len(), 1);
    assert!(!page_text(&app).contains("extra"));
    // Without it nothing is asked, over `http` or `https`.
    let (app, asks) = load(HERE, "img-src *", html, table());
    assert_eq!(asked(&asks), [""; 0]);
    assert!(page_text(&app).contains("extra"));
}

#[test]
fn an_upgrading_page_sends_its_forms_and_its_own_links_over_https() {
    let (page, other) = ("http://example.org/", "http://other.test/x");
    for from in [HERE, page] {
        for method in ["get", "post"] {
            for (action, policy, to) in [
                (
                    other,
                    "upgrade-insecure-requests",
                    Some("https://other.test/x"),
                ),
                (
                    "http://example.org/x",
                    "upgrade-insecure-requests; form-action 'self'",
                    Some("https://example.org/x"),
                ),
                (other, "upgrade-insecure-requests; form-action 'self'", None),
            ] {
                let html = format!(
                    "<form method={method} id=f action='{action}'><input type=password name=p>
                    <button>go</button></form><script>1</script>"
                );
                let (mut app, table) = load(from, policy, &html, Table::default());
                app.submit_form(by_id(&app, "f"), None);
                // Nothing is sent unencrypted, so nothing is asked about.
                assert!(app.current.pending.is_none());
                settle(&mut app);
                let asked = asked(&table);
                let first = asked.first().map(|url| url.split('?').next().unwrap());
                assert_eq!(first, to, "{from} {method} {action} {policy}");
            }
        }
        for (href, to) in [
            ("http://example.org/x", "https://example.org/x"),
            (other, other),
        ] {
            let html = format!("<a href='{href}'>go</a><script>1</script>");
            let (mut app, table) = load(from, "upgrade-insecure-requests", &html, Table::default());
            app.follow_link(0, false);
            settle(&mut app);
            assert_eq!(asked(&table), [to], "{from} {href}");
        }
    }
}

#[test]
fn a_forms_redirect_to_http_is_upgraded_or_not_followed() {
    for (policy, last) in [
        ("upgrade-insecure-requests", "https://example.org/end"),
        ("img-src *", "http://example.org/end"),
    ] {
        let html = "<form id=f action=/go><button>go</button></form><script>1</script>";
        let table = Table::default()
            .redirect("https://example.org/go?", "http://example.org/end")
            .page(last, "text/html", "<p>end");
        let (mut app, table) = load(HERE, policy, html, table);
        app.submit_form(by_id(&app, "f"), None);
        settle(&mut app);
        assert_eq!(asked(&table), ["https://example.org/go?", last]);
    }
}

#[test]
fn links_and_pictures_resolve_against_an_admitted_base_alone() {
    for (policy, base) in [
        ("base-uri 'self'", "https://example.org/"),
        ("base-uri other.test", "https://other.test/d/"),
        ("img-src *", "https://other.test/d/"),
    ] {
        let html = "<base href='https://other.test/d/'><a href=x>go</a><img src=a.png>
            <script>1</script>";
        let (mut app, table) = load(HERE, policy, html, Table::default());
        app.follow_link(0, false);
        settle(&mut app);
        assert_eq!(
            asked(&table),
            [format!("{base}a.png"), format!("{base}x")],
            "{policy}"
        );
    }
}

#[test]
fn no_address_is_too_long_to_upgrade() {
    let to = format!("{:a<2048}", "http://other.test/");
    let policy = "upgrade-insecure-requests";
    for action in [to.as_str(), "/go"] {
        let html = format!(
            "<form method=post id=f action='{action}'><button>go</button></form>
            <script>1</script>"
        );
        let table = Table::default().redirect("https://example.org/go", &to);
        let (mut app, table) = load("http://example.org/", policy, &html, table);
        app.submit_form(by_id(&app, "f"), None);
        settle(&mut app);
        let asked = asked(&table);
        assert!(!asked.is_empty());
        assert!(asked.iter().all(|url| url.starts_with("https://")));
    }
}

#[test]
fn a_form_cut_short_is_upgraded_again_and_not_saved() {
    for method in ["get", "post"] {
        let html = format!(
            "<form method={method} id=f action=/go><button>go</button></form><script>1</script>"
        );
        let table = Table::default()
            .redirect("https://example.org/go", "http://other.test/")
            .redirect("https://example.org/go?", "http://other.test/");
        let (mut app, table) = load(HERE, "upgrade-insecure-requests", &html, table);
        app.submit_form(by_id(&app, "f"), None);
        settle(&mut app);
        for _ in 0..2 {
            let asked = asked(&table);
            assert!(!asked.is_empty());
            assert!(
                asked.iter().all(|url| url.starts_with("https://")),
                "{method} {asked:?}"
            );
            let mut buffer = [0; td_url::MAX_URL];
            for at in 0..app.tabs.len() {
                let saved = app.session_row(at, &mut buffer);
                assert!(
                    saved.is_none_or(|(_, text)| !text.contains("/go")),
                    "{method}"
                );
            }
            app.reload();
            settle(&mut app);
        }
    }
}

/// One reference of each kind, all relative.
const EACH: &str = "<link rel=icon href=i.png><link rel=stylesheet href=s.css>
    <style>@font-face{font-family:Icons;src:url(f.woff)}p{font-family:Icons}</style>
    <p id=t>.</p><p>icon \u{e000}</p><a href=link>go</a><img id=x src=p.png>
    <form id=f action=form><button>go</button></form>";
const LOADED: &[&str] = &["f.woff", "i.png", "p.png", "s.css"];

fn based(from: &str) -> Vec<String> {
    LOADED.iter().map(|name| format!("{from}{name}")).collect()
}

/// Follow the link, or send the form, and give the address asked.
fn left_by(app: &mut App, table: &Table, form: bool) -> String {
    let before = table.urls().len();
    if form {
        app.submit_form(by_id(app, "f"), None);
    } else {
        app.follow_link(0, false);
    }
    settle(app);
    table.urls().get(before).cloned().unwrap_or_default()
}

#[test]
fn whatever_a_page_names_is_joined_to_the_base_that_was_judged() {
    let own = "https://example.org/";
    for (href, base) in [
        (
            "\u{a0}https://other.test/d/",
            "https://example.org/%C2%A0https://other.test/d/",
        ),
        (
            "\u{3000}https://other.test/d/",
            "https://example.org/%E3%80%80https://other.test/d/",
        ),
        ("ht\ttps://oth\ner.test/d/", own),
        ("//other.test/d/", own),
        (" \n/d/\t", "https://example.org/d/"),
    ] {
        for form in [false, true] {
            let html = format!(
                "<base href='{href}'>{EACH}<script>
                document.getElementById('t').textContent='['+document.baseURI+']'</script>"
            );
            let (mut app, table) = load(HERE, "base-uri 'self'", &html, Table::default());
            fonted(&mut app);
            let said = format!("{href:?} {form}");
            let mut loaded = asked(&table);
            loaded.sort_unstable();
            assert_eq!(loaded, based(base), "{said}");
            let text: String = page_text(&app).split_whitespace().collect();
            let read = if base == own { HERE } else { base };
            assert!(text.contains(&format!("[{read}]")), "{said} {text}");
            let to = left_by(&mut app, &table, form);
            let name = if form { "form?" } else { "link" };
            assert_eq!(to, format!("{base}{name}"), "{said}");
        }
    }
}

/// A move loads nothing again. With the element all have the base it had
/// before, admitted or not; without it links and forms have the address
/// now, and what loads the one the page came from.
#[test]
fn a_move_in_the_history_leaves_the_base_of_all_a_page_names() {
    let (home, sub) = ("https://example.org/", "https://example.org/sub/");
    for (policy, element, first, left) in [
        (
            "base-uri https://example.org/ok/",
            "<base href=sub/>",
            home,
            home,
        ),
        ("base-uri 'self'", "<base href=sub/>", sub, sub),
        ("img-src *", "<base href=sub/>", sub, sub),
        ("img-src *", "", home, "https://example.org/ok/"),
    ] {
        for form in [false, true] {
            let html = format!(
                "{element}<link id=j rel=icon href=j.png>{EACH}<img src=q.png>
                <script>let n=0;document.addEventListener('click',()=>{{
                    if(!n++) return history.pushState({{}},'','/ok/page');
                    for(const id of ['j','x']) document.getElementById(id).remove();
                    const r=document.createElement('img');
                    r.src='r.png'; document.body.appendChild(r)}})</script>"
            );
            let table = Table::default().sheet(&format!("{first}s.css"), "p{color:red}");
            let (mut app, table) = load(HERE, policy, &html, table);
            fonted(&mut app);
            let said = format!("{policy} {element} {form}");
            let mut loaded = asked(&table);
            loaded.sort_unstable();
            let at = |name| format!("{first}{name}");
            let names = ["f.woff", "j.png", "p.png", "q.png", "s.css"];
            assert_eq!(loaded, names.map(at), "{said}");
            for asks in [
                vec![],
                // q.png survives. Only the fallback icon and the new image load.
                vec![format!("{first}i.png"), format!("{first}r.png")],
            ] {
                let before = asked(&table).len();
                dispatch(&mut app);
                let enough = before + asks.len();
                wait(&mut app, |_| asked(&table).len() >= enough);
                assert_eq!(app.address.text(), "https://example.org/ok/page");
                pictured(&mut app);
                fonted(&mut app);
                let mut again = asked(&table).split_off(before);
                again.sort_unstable();
                assert_eq!(again, asks, "{said}");
            }
            let to = left_by(&mut app, &table, form);
            let name = if form { "form?" } else { "link" };
            assert_eq!(to, format!("{left}{name}"), "{said}");
        }
    }
}

/// Two bases of one text, joined at two addresses: the sheet of the one
/// goes, as when a link changes, and the rest is asked of the other.
#[test]
fn another_base_of_the_same_text_keeps_nothing_that_was_loaded() {
    let sub = "https://example.org/sub/";
    for (policy, then) in [
        ("img-src *", "https://example.org/ok/sub/"),
        (
            "base-uri https://example.org/sub/",
            "https://example.org/ok/",
        ),
    ] {
        let html = format!(
            "<base id=b href=sub/><base href=sub/>{EACH}<p id=s>styled</p><script>
                document.addEventListener('click',()=>{{
                    history.pushState({{}},'','/ok/page');
                    document.getElementById('b').remove()}})</script>"
        );
        let table = Table::default().sheet(&format!("{sub}s.css"), "#s{display:none}");
        let (mut app, table) = load(HERE, policy, &html, table);
        fonted(&mut app);
        let mut loaded = asked(&table);
        loaded.sort_unstable();
        assert_eq!(loaded, based(sub), "{policy}");
        assert!(!page_text(&app).contains("styled"), "{policy}");
        dispatch(&mut app);
        let picture = format!("{then}p.png");
        wait(&mut app, |_| asked(&table).contains(&picture));
        pictured(&mut app);
        fonted(&mut app);
        let mut again = asked(&table).split_off(LOADED.len());
        again.sort_unstable();
        let names = ["f.woff", "i.png", "p.png"];
        assert_eq!(again, names.map(|name| format!("{then}{name}")), "{policy}");
        assert!(page_text(&app).contains("styled"), "{policy}");
    }
}

#[test]
fn an_upgrading_page_shows_its_icon_and_says_where_a_picture_leads() {
    for (policy, at) in [
        ("upgrade-insecure-requests", "https://example.org/i.png"),
        ("img-src *", "http://example.org/i.png"),
    ] {
        let html = "<link rel=icon href='http://example.org/i.png'>
            <img id=x src='http://example.org/i.png'><script>1</script>";
        let table = Table::default().reply(
            "https://example.org/i.png",
            200,
            &[PNG],
            &png(16, 16, [1, 2, 3]),
        );
        let (app, _) = load(HERE, policy, html, table);
        assert_eq!(app.tab_icon(0).is_some(), at.starts_with("https"));
        let Some(ShownAddress::Fetched(url, _, _room)) = app.src_shown(by_id(&app, "x")) else {
            panic!("{policy}");
        };
        assert_eq!(url.text(), at);
    }
}

#[test]
fn a_key_is_offered_only_where_every_policy_lets_its_answer_go() {
    for (policy, offered) in [
        ("form-action 'self'", true),
        ("form-action 'self', form-action https:", true),
        ("form-action 'self', form-action 'none'", false),
        ("form-action 'self', form-action example.org/login", false),
        ("form-action https:", false),
    ] {
        let html = "<p>.</p><script>1</script>";
        let (app, _) = load(HERE, policy, html, Table::default());
        assert_eq!(app.keys_allowed(), offered, "{policy}");
    }
}
