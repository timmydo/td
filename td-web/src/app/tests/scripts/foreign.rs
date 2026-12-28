//! Pictures, style sheets and fonts of other sites on a page with script.
use super::*;
use td_primitives::sha::{Digest, Sha384};

const CSP: &str = "content-security-policy";
const PICTURE: &str = "https://img.other.test/a.png";
const SHEET: &str = "https://css.other.test/a.css";
const FACE: &str = "https://font.other.test/i.woff";
const HIDDEN: &str = ".hidden{display:none}";
const PNG: (&str, &str) = ("content-type", "image/png");
const CSS: (&str, &str) = ("content-type", "text/css");
const WOFF: (&str, &str) = ("content-type", "font/woff");
const COOKIE: (&str, &str) = ("set-cookie", "theirs=1; Secure; SameSite=None");
const GRANT: (&str, &str) = ("access-control-allow-origin", "https://example.org");

const PAGE: &str = "<link rel=stylesheet href='https://css.other.test/a.css'>
    <p id=t>click</p><p class=hidden>extra</p>
    <img id=x src='https://img.other.test/a.png'><script>1</script>";

fn font() -> Vec<u8> {
    fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900))
}

fn load(table: Table) -> (App, Arc<Table>) {
    let table = Arc::new(table);
    let app = app_over(table.clone());
    (shown(app), table)
}

fn shown(mut app: App) -> App {
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    relaid(&mut app);
    pictured(&mut app);
    fonted(&mut app);
    assert!(app.current.doc.script.is_some());
    app
}

/// The page at `HERE` under `policy`, and the other sites' answers.
fn under(policy: &str, markup: &str) -> Table {
    let headers = [HTML[0], (CSP, policy), ("set-cookie", "ours=1; Secure")];
    let headers = if policy.is_empty() {
        vec![HTML[0], headers[2]]
    } else {
        headers.to_vec()
    };
    Table::default()
        .reply(HERE, 200, &headers, markup.as_bytes())
        .reply(PICTURE, 200, &[PNG, COOKIE], &png(23, 16, [1, 2, 3]))
        .reply(SHEET, 200, &[CSS, COOKIE], HIDDEN.as_bytes())
        .reply(FACE, 200, &[WOFF, COOKIE, GRANT], &font())
}

fn hidden(app: &App) -> bool {
    !page_text(app).contains("extra")
}

fn asked_of(table: &Table, url: &str) -> usize {
    table.urls().iter().filter(|asked| *asked == url).count()
}

#[test]
fn they_show_and_neither_site_learns_of_the_other() {
    let (app, table) = load(under("", PAGE));
    assert_eq!(fits(&app).len(), 1);
    assert!(hidden(&app));
    assert_eq!(asked_of(&table, PICTURE), 1);
    assert_eq!(asked_of(&table, SHEET), 1);
    // Neither names the page's origin, nor sends or keeps a cookie.
    assert!(table.origins.lock().unwrap().is_empty());
    assert!(table.sent().iter().all(|(_, cookie)| cookie.is_empty()));
    assert!(table.reach().iter().skip(1).all(|(_, public)| *public));
    let again = Url::parse("https://img.other.test/b.png").unwrap();
    let mut out = app.cookies.header_buffer().unwrap();
    app.cookies
        .header(&again, crate::cookies::Context::SameSite, &mut out);
    assert_eq!(out.as_str(), "");
}

#[test]
fn the_pages_policy_decides_for_each_kind() {
    for (policy, picture, sheet) in [
        ("img-src 'self'; style-src 'self'", false, false),
        ("img-src *; style-src 'none'", true, false),
        (
            "default-src 'none'; script-src 'unsafe-inline'; img-src *.other.test; \
             style-src css.other.test/a.css",
            true,
            true,
        ),
        ("img-src *.test; style-src *.css.other.test", true, false),
        ("img-src img.other.test/b/; style-src https:", false, true),
        ("img-src img.other.test:8443; style-src http:", false, true),
        ("connect-src 'none'", true, true),
        (
            "default-src 'self'; script-src 'unsafe-inline'",
            false,
            false,
        ),
        ("img-src *, img-src 'self'", false, true),
    ] {
        let (app, table) = load(under(policy, PAGE));
        assert_eq!(asked_of(&table, PICTURE) == 1, picture, "{policy}");
        assert_eq!(fits(&app).len() == 1, picture, "{policy}");
        assert_eq!(asked_of(&table, SHEET) == 1, sheet, "{policy}");
        assert_eq!(hidden(&app), sheet, "{policy}");
    }
}

#[test]
fn each_redirect_is_judged_and_a_way_back_sends_no_cookie() {
    let hop = "https://hop.test/x";
    let home = "https://example.org/a.png";
    for (policy, target, shows) in [
        ("img-src img.other.test example.org", home, false),
        ("img-src img.other.test hop.test example.org", home, true),
        // A path binds the first address alone.
        ("img-src img.other.test hop.test/y example.org", home, true),
        ("img-src *", "http://example.org/a.png", false),
    ] {
        let headers = [HTML[0], (CSP, policy), ("set-cookie", "ours=1; Secure")];
        let table = Table::default()
            .reply(HERE, 200, &headers, PAGE.as_bytes())
            .redirect(PICTURE, hop)
            .redirect(hop, target)
            .reply(home, 200, &[PNG], &png(23, 16, [1, 2, 3]))
            .reply(target, 200, &[PNG], &png(23, 16, [1, 2, 3]));
        let (app, table) = load(table);
        assert_eq!(asked_of(&table, target) == 1, shows, "{policy}");
        assert_eq!(fits(&app).len() == 1, shows, "{policy}");
        assert!(table.sent().iter().all(|(_, cookie)| cookie.is_empty()));
    }
}

#[test]
fn a_blocked_host_is_asked_at_no_hop() {
    let table = Arc::new(
        Table::default()
            .page(HERE, "text/html", PAGE)
            .redirect(PICTURE, "https://ads.test/a.png")
            .reply("https://ads.test/a.png", 200, &[PNG], &png(9, 9, [1, 2, 3]))
            .reply(SHEET, 200, &[CSS], HIDDEN.as_bytes()),
    );
    let app = shown(blocking_app(&table, "||ads.test^\n||css.other.test^\n"));
    assert_eq!(table.urls(), [HERE, PICTURE]);
    assert!(!hidden(&app));
    assert_eq!(app.current.tally.as_ref().unwrap().count(), 2);
}

#[test]
fn only_a_whole_answer_of_its_kind_is_taken_and_only_if_not_withheld() {
    let withheld = |value| ("cross-origin-resource-policy", value);
    for (headers, picture, sheet) in [
        (&[("content-type", "text/html")][..], false, false),
        (&[("content-type", "application/json")][..], false, false),
        (&[][..], false, false),
        (&[PNG][..], true, false),
        (&[CSS][..], false, true),
        (&[CSS, withheld("same-origin")][..], false, false),
        (&[PNG, withheld("same-origin")][..], false, false),
        (&[PNG, withheld("same-site")][..], false, false),
        (&[PNG, withheld("cross-origin")][..], true, false),
        // Fetch reads two fields as one value, which is none it knows.
        (
            &[PNG, withheld("same-origin"), withheld("same-origin")][..],
            true,
            false,
        ),
    ] {
        let table = Table::default()
            .page(HERE, "text/html", PAGE)
            .reply(PICTURE, 200, headers, &png(23, 16, [1, 2, 3]))
            .reply(SHEET, 200, headers, HIDDEN.as_bytes());
        let (app, _) = load(table);
        assert_eq!(fits(&app).len() == 1, picture, "{headers:?}");
        assert_eq!(hidden(&app), sheet, "{headers:?}");
    }
}

#[test]
fn a_redirect_can_be_withheld_as_an_answer_can() {
    let to = "https://cdn.test/a.png";
    for (value, shows) in [("same-origin", false), ("cross-origin", true)] {
        let headers = [("location", to), ("cross-origin-resource-policy", value)];
        let table = Table::default()
            .page(HERE, "text/html", PAGE)
            .reply(PICTURE, 302, &headers, b"")
            .reply(to, 200, &[PNG], &png(23, 16, [1, 2, 3]));
        let (app, table) = load(table);
        assert_eq!(asked_of(&table, to) == 1, shows, "{value}");
        assert_eq!(fits(&app).len() == 1, shows, "{value}");
    }
}

#[test]
fn a_font_needs_its_servers_leave_and_the_pages() {
    let markup = "<style>@font-face{font-family:Icons;\
        src:url(https://font.other.test/i.woff)}p{font-family:Icons}</style>\
        <p>m\u{e000}</p><script>1</script>";
    for (policy, grant, asked, laid_with) in [
        ("", Some("https://example.org"), true, true),
        ("", Some("*"), true, true),
        ("", Some("https://font.other.test"), true, false),
        ("", None, true, false),
        ("font-src font.other.test", Some("*"), true, true),
        ("font-src 'self'", Some("*"), false, false),
    ] {
        let mut answer = vec![WOFF];
        answer.extend(grant.map(|grant| ("access-control-allow-origin", grant)));
        let mut headers = vec![HTML[0], ("set-cookie", "ours=1; Secure")];
        if !policy.is_empty() {
            headers.push((CSP, policy));
        }
        let table = Table::default()
            .reply(HERE, 200, &headers, markup.as_bytes())
            .reply(FACE, 200, &answer, &font());
        let (app, table) = load(table);
        assert_eq!(asked_of(&table, FACE) == 1, asked, "{policy} {grant:?}");
        assert_eq!(
            laid(&app).fonts().is_some(),
            laid_with,
            "{policy} {grant:?}"
        );
        let origins = table.origins.lock().unwrap().clone();
        assert_eq!(origins.len(), usize::from(asked));
        assert!(origins.iter().all(|origin| origin == "https://example.org"));
        assert!(table.sent().iter().all(|(_, cookie)| cookie.is_empty()));
    }
}

#[test]
fn a_sheet_that_names_a_digest_must_be_shared_and_must_fit_it() {
    let digest = |text: &str| {
        let mut out = [0; 64];
        td_encoding::base64_into(&Sha384::digest(text.as_bytes()), &mut out).unwrap();
        format!("sha384-{}", std::str::from_utf8(&out).unwrap())
    };
    let (fits, wrong) = (digest(HIDDEN), digest("p{}"));
    for (url, attributes, granted, asked, applied) in [
        (SHEET, format!("integrity='{fits}'"), true, true, true),
        (SHEET, format!("integrity='{fits}'"), false, true, false),
        (SHEET, format!("integrity='{wrong}'"), true, true, false),
        (SHEET, "integrity='md5-x'".into(), true, false, false),
        (SHEET, "integrity=''".into(), false, true, true),
        (SHEET, "crossorigin".into(), false, true, false),
        (SHEET, "crossorigin=anonymous".into(), true, true, true),
        (
            "https://example.org/a.css",
            format!("integrity='{fits}'"),
            false,
            true,
            true,
        ),
        (
            "https://example.org/a.css",
            format!("integrity='{wrong}'"),
            false,
            true,
            false,
        ),
    ] {
        let markup = format!(
            "<link rel=stylesheet href='{url}' {attributes}><p>shown</p>\
             <p class=hidden>extra</p><script>1</script>"
        );
        let mut headers = vec![CSS];
        headers.extend(granted.then_some(GRANT));
        let table = Table::default().page(HERE, "text/html", &markup).reply(
            url,
            200,
            &headers,
            HIDDEN.as_bytes(),
        );
        let (app, table) = load(table);
        assert_eq!(asked_of(&table, url) == 1, asked, "{url} {attributes}");
        assert_eq!(hidden(&app), applied, "{url} {attributes} {granted}");
    }
}

/// What a page could read a picture's bytes, a sheet's text or the fate of
/// either through. Sizes and computed styles it can read, as in every
/// browser: both sites answered as they answer anyone.
#[test]
fn a_script_has_no_way_to_the_bytes_or_the_text() {
    let markup = PAGE.replace(
        "<script>1</script>",
        "<link id=l rel=stylesheet href='https://css.other.test/a.css'><canvas id=c></canvas>
        <script>
        const t=document.getElementById('t'),x=document.getElementById('x'),
            l=document.getElementById('l'),c=document.getElementById('c').getContext('2d');
        let told='';
        for(const el of [x,l,window,document])
            for(const type of ['load','error'])
                el.addEventListener(type,e=>{if(e.target===x||e.target===l)told+=type},true);
        document.addEventListener('click',()=>{
            const seen=[];
            try{c.drawImage(x,0,0);seen.push('drawn')}catch(e){}
            try{c.createPattern(x,'repeat');seen.push('pattern')}catch(e){}
            for(const name of ['complete','naturalWidth','currentSrc','decode'])
                if(x[name]!==undefined)seen.push(name);
            if(l.sheet!=null)seen.push('sheet');
            if(document.styleSheets!=null)seen.push('sheets');
            if(typeof createImageBitmap!=='undefined')seen.push('bitmap');
            const own=performance.mark('own');
            const entries=performance.getEntries();
            if(entries.length!==1 || entries[0]!==own ||
                performance.getEntriesByType('resource').length ||
                performance.getEntriesByName(l.getAttribute('href')).length ||
                performance.getEntriesByName(x.getAttribute('src')).length)seen.push('entries');
            t.textContent='seen '+seen+told+' width '+x.getBoundingClientRect().width;
        });</script>",
    );
    let (mut app, table) = load(under("", &markup));
    assert_eq!(fits(&app).len(), 1);
    dispatch(&mut app);
    assert!(
        page_text(&app).contains("seen width 23"),
        "{}",
        page_text(&app)
    );
    // A script's own request is refused what the page shows.
    let fetching = PAGE.replace(
        "<script>1</script>",
        "<script>const t=document.getElementById('t');
        fetch('https://css.other.test/a.css').then(r=>r.text()).then(
            text=>{t.textContent='read '+text},()=>{t.textContent='refused'})</script>",
    );
    drop((app, table));
    let table = Arc::new(under("", &fetching));
    let mut app = shown(app_over(table.clone()));
    wait(&mut app, |app| page_text(app).contains("refused"));
    assert!(hidden(&app));
}
