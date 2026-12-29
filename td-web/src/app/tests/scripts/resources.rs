use super::*;

mod dynamic;

const ONE: &str = "https://example.org/one.png";
const TWO: &str = "https://example.org/two.png";
const FACE: &str = "https://example.org/i.woff";
const PNG: &[(&str, &str)] = &[("content-type", "image/png")];
const WOFF: &[(&str, &str)] = &[("content-type", "font/woff")];

fn replies(table: Table) -> Table {
    table
        .reply(ONE, 200, PNG, &png(23, 16, [1, 2, 3]))
        .reply(TWO, 200, PNG, &png(48, 21, [4, 5, 6]))
        .reply(
            FACE,
            200,
            WOFF,
            &fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900)),
        )
}

fn load(table: Table) -> (App, Arc<Table>) {
    let table = Arc::new(table);
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    pictured(&mut app);
    fonted_ticking(&mut app);
    assert!(app.current.doc.script.is_some());
    (app, table)
}

#[test]
fn the_first_snapshot_gets_its_images_and_fonts_and_edits_keep_them() {
    let html = format!(
        r#"<!DOCTYPE html><p id=t>hello</p>{ICONS}</p>
        <img id=x src="/one.png"><img id=y src="/unused.png">
        <script>
            document.getElementById('y').remove();
            const t=document.getElementById('t'),x=document.getElementById('x');
            document.addEventListener('click',()=>{{
                t.textContent='edit '+x.getBoundingClientRect().width;
            }});
        </script>"#
    );
    let (mut app, table) = load(replies(site().page(HERE, "text/html", &html)));
    assert_eq!(fits(&app).len(), 1);
    assert!(laid(&app).fonts().is_some());
    dispatch(&mut app);
    pictured(&mut app);
    fonted_ticking(&mut app);
    assert!(page_text(&app).contains("edit 23"), "{}", page_text(&app));
    assert_eq!(fits(&app).len(), 1);
    assert!(laid(&app).fonts().is_some());
    assert_eq!(table.urls().len(), 3);
}

#[test]
fn a_changed_source_discards_the_old_picture_and_asks_again() {
    let html = r#"<p>click</p><picture><source id=s srcset="/one.png"><img src="/two.png"></picture>
        <script>document.addEventListener('click',()=>document.getElementById('s').remove())</script>"#;
    let (mut app, table) = load(replies(site().page(HERE, "text/html", html)));
    assert_eq!(table.urls(), [HERE, ONE]);
    dispatch(&mut app);
    pictured(&mut app);
    assert_eq!(table.urls(), [HERE, ONE, TWO]);
    assert_eq!(fits(&app).len(), 1);
}

#[test]
fn image_and_font_directives_only_narrow_requests() {
    let csp = "content-security-policy";
    let markup = format!("{ICONS}<img src=/one.png><script>1</script>");
    for (header, images, fonts) in [
        ("img-src 'none'; font-src 'self'", false, true),
        ("img-src 'self'; font-src 'none'", true, false),
        (
            "img-src 'none'; img-src 'self'; connect-src 'none'",
            false,
            true,
        ),
        ("img-src 'self'; connect-src 'none'", true, true),
        (
            "default-src 'none'; connect-src 'self'; script-src 'unsafe-inline'",
            false,
            false,
        ),
        (
            "default-src 'self'; script-src 'unsafe-inline'",
            true,
            false,
        ),
        ("img-src 'self', img-src 'none'", false, true),
    ] {
        let (app, table) = load(replies(site().reply(
            HERE,
            200,
            &[HTML[0], (csp, header)],
            markup.as_bytes(),
        )));
        let requested = table.urls();
        assert_eq!(requested.iter().any(|url| url == ONE), images, "{header}");
        assert_eq!(requested.iter().any(|url| url == FACE), fonts, "{header}");
        assert_eq!(laid(&app).fonts().is_some(), fonts);
    }
}

#[test]
fn meta_and_header_are_intersected_for_downloaded_faces_and_pictures() {
    let html = "<meta http-equiv=content-security-policy content=\"img-src 'none'\">
    <link rel=stylesheet href='/app.css'><p>icon \u{e000}</p><img src=/one.png><script>1</script>";
    let css = "@font-face{font-family:Icons;src:url(i.woff)}p{font-family:Icons}";
    let (app, table) = load(replies(
        site()
            .reply(
                HERE,
                200,
                &[
                    HTML[0],
                    (
                        "content-security-policy",
                        "default-src 'self';script-src 'unsafe-inline'",
                    ),
                ],
                html.as_bytes(),
            )
            .sheet("https://example.org/app.css", css),
    ));
    assert_eq!(table.urls(), [HERE, "https://example.org/app.css", FACE]);
    assert!(laid(&app).fonts().is_some());
}

#[test]
fn never_ask_over_http_or_for_a_data_picture() {
    let html=format!("{ICONS}<img src='/one.png'><img src='https://example.org:8443/two.png'>
        <img src='http://example.org/two.png'><img src='data:image/gif;base64,R0lGODlhAQABAAAAACwAAAAAAQABAAA='>
        <img src='https://cdn.example.org/ok.png'><script>1</script>");
    let (app, table) = load(
        site()
            .page(HERE, "text/html", &html)
            .redirect(ONE, "http://example.org/off.png")
            .redirect(FACE, "http://cdn.example.org/out"),
    );
    assert!(fits(&app).is_empty());
    assert!(laid(&app).fonts().is_none());
    let mut urls = table.urls();
    urls.sort();
    let others = [
        "https://cdn.example.org/ok.png",
        "https://example.org:8443/two.png",
    ];
    assert_eq!(urls, [others[0], FACE, ONE, HERE, others[1]]);
}

#[test]
fn late_answers_never_apply_after_the_base_changes() {
    let icons = ICONS.replace("url(/", "url(");
    let html=format!("<base href='/' id=b><base href='/other/'><p>click</p>{icons}</p>
        <img src='one.png'><script>document.addEventListener('click',()=>document.getElementById('b').remove())</script>");
    let table = site()
        .page(HERE, "text/html", &html)
        .redirect(ONE, "/late.png")
        .redirect(FACE, "/late.woff")
        .reply(
            "https://example.org/other/one.png",
            200,
            PNG,
            &png(34, 9, [1, 2, 3]),
        );
    let (gate, release) = gate(table, &[ONE, FACE]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    asked(&mut app, &gate, ONE);
    asked(&mut app, &gate, FACE);
    dispatch(&mut app);
    release.send(()).unwrap();
    release.send(()).unwrap();
    pictured(&mut app);
    fonted_ticking(&mut app);
    slots_free(&app);
    assert!(!started(&gate).iter().any(|url| url.contains("late.")));
    assert_eq!(fits(&app).len(), 1);
}

#[test]
fn resources_need_complete_typed_responses() {
    for (status, headers) in [
        (206, PNG),
        (200, &[][..]),
        (200, &[PNG[0], ("Content-Type", "text/html")][..]),
        (200, &[PNG[0], ("content-range", "bytes 0-1/42")][..]),
        (200, &[("content-type", "text/html")][..]),
        (200, &[("content-type", "image/svg+xml")][..]),
    ] {
        let (app, table) = load(
            site()
                .page(HERE, "text/html", "<img src=/one.png><script>1</script>")
                .reply(ONE, status, headers, &png(9, 5, [7, 8, 9])),
        );
        assert_eq!(table.urls(), [HERE, ONE]);
        assert!(fits(&app).is_empty());
    }
}

#[test]
fn resource_blocking_still_applies() {
    let html = format!("{ICONS}<img src='/one.png'><script>1</script>");
    let table = Arc::new(replies(site().page(HERE, "text/html", &html)));
    let mut app = blocking_app(
        &table,
        "||example.org/one.png$image\n||example.org/i.woff$font\n",
    );
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    pictured(&mut app);
    fonted_ticking(&mut app);
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn changed_image_sets_continue_after_eight_revisions() {
    let html = "<p id=t>click</p><img id=x src='/one.png'>
        <script>
        const x=document.getElementById('x'), t=document.getElementById('t');
        let i=0;
        document.addEventListener('click',()=>{
            if(x.parentNode)x.remove();
            else document.body.appendChild(x);
            t.textContent='step '+ ++i;
        });
        </script>";
    let (mut app, table) = load(replies(site().page(HERE, "text/html", html)));
    for _ in 0..16 {
        dispatch(&mut app);
        pictured(&mut app);
    }
    assert_eq!(table.urls().iter().filter(|url| *url == ONE).count(), 9);
    assert_eq!(fits(&app).len(), 1);
    assert!(page_text(&app).contains("step 16"));
}

#[test]
fn a_stopped_script_suppresses_a_delayed_picture_redirect() {
    let table = site()
        .page(HERE, "text/html", "<img src=/one.png><script>1</script>")
        .redirect(ONE, TWO);
    let (gate, release) = gate(table, &[ONE]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    asked(&mut app, &gate, ONE);
    app.stop_script();
    release.send(()).unwrap();
    pictured(&mut app);
    slots_free(&app);
    assert_eq!(started(&gate), [HERE, ONE]);
    assert!(fits(&app).is_empty());
}

#[test]
fn a_script_can_reveal_a_skipped_drawing_without_changing_its_subtree() {
    let html = r#"<p>click</p><div id=h style="display:none"><svg width="36" height="40"><rect width="10" height="10"/></svg></div>
        <script>document.addEventListener("click",()=>document.getElementById("h").removeAttribute("style"))</script>"#;
    let (mut app, _) = load(site().page(HERE, "text/html", html));
    assert!(fits(&app).is_empty());
    dispatch(&mut app);
    pictured(&mut app);
    assert_eq!(fits(&app), vec![(picture_nodes(&app)[0], 36, 40)]);
}

#[test]
fn scripted_drawings_need_no_image_grant_and_can_keep_changing() {
    let html = r#"<p>click</p><svg width="36" height="40"><rect id=r width="10" height="10"/></svg>
        <script>let i=0;document.addEventListener("click",()=>document.getElementById("r").setAttribute("width",String(++i)))</script>"#;
    let (blocked, _) = load(site().reply(
        HERE,
        200,
        &[HTML[0], ("content-security-policy", "img-src 'none'")],
        html.as_bytes(),
    ));
    // The page's own markup is no request of an image.
    assert_eq!(fits(&blocked).len(), 1);
    let (mut app, _) = load(site().page(HERE, "text/html", html));
    for _ in 0..8 {
        assert_eq!(fits(&app).len(), 1);
        dispatch(&mut app);
        pictured(&mut app);
    }
    assert_eq!(fits(&app).len(), 1);
}

#[test]
fn a_stopped_script_cannot_wake_a_skipped_drawing() {
    let html = r#"<style>@media(min-width:600px){svg{display:none}}</style><svg width="36" height="40"><rect width="10" height="10"/></svg><script>1</script>"#;
    let (mut app, _) = load(site().page(HERE, "text/html", html));
    assert!(fits(&app).is_empty());
    app.stop_script();
    resize(&mut app, 536);
    relaid(&mut app);
    pictured(&mut app);
    assert!(fits(&app).is_empty());
}

#[test]
fn scripted_drawings_resize_without_enabling_data_images() {
    let html = r#"<p>here</p><svg width="36" height="40"><rect width="10" height="10"/></svg>
        <img src="data:image/gif;base64,R0lGODlhAQABAAAAACwAAAAAAQABAAA="><script>1</script>"#;
    let (mut app, table) = load(site().page(HERE, "text/html", html));
    resize(&mut app, 536);
    pictured(&mut app);
    let nodes = picture_nodes(&app);
    assert_eq!(fits(&app), vec![(nodes[0], 36, 40)]);
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn suppressed_font_edits_are_collected_when_styles_return() {
    let html = r#"<style id=s></style><p>click </p>
    <script>
        let i=0, s=document.getElementById('s');
        document.addEventListener('click',()=>{
          s.textContent=++i===9?
            "@font-face{font-family:Icons;src:url(/i.woff)}p{font-family:Icons}":
            "p{margin-left:"+i+"px}";
        });
    </script>"#;
    let (mut app, table) = load(replies(site().page(HERE, "text/html", html)));
    for _ in 0..8 {
        dispatch(&mut app);
    }
    key(&mut app, "F9");
    relaid(&mut app);
    dispatch(&mut app);
    assert_eq!(table.urls(), [HERE]);
    key(&mut app, "F9");
    relaid(&mut app);
    fonted_ticking(&mut app);
    assert_eq!(table.urls(), [HERE, FACE]);
    assert!(laid(&app).fonts().is_some());
}

#[test]
fn linked_css_backgrounds_and_inline_style_urls_never_request() {
    let html="<link rel=stylesheet href='/theme.css'><p style='background-image:url(/two.png)'>text</p><script>1</script>";
    let css = "body{background-image:url(/one.png)}";
    let url = "https://example.org/theme.css";
    let (mut app, table) = load(replies(
        site().page(HERE, "text/html", html).sheet(url, css),
    ));
    resize(&mut app, 540);
    pictured(&mut app);
    assert_eq!(table.urls(), [HERE, url]);
}

#[test]
fn http_admission_does_not_enable_assets() {
    let here = "http://example.org/welcome";
    let html = format!("{ICONS}<svg width=36 height=40><rect width=10 height=10 /></svg><img src=/one.png><script>1</script>");
    let table = Arc::new(site().page(here, "text/html", &html));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(here);
    settle(&mut app);
    pictured(&mut app);
    fonted_ticking(&mut app);
    assert!(app.current.doc.script.is_some());
    assert!(fits(&app).is_empty());
    assert_eq!(table.urls(), [here]);
}

#[test]
fn cff_opentype_recovers_from_a_broken_source_for_a_scripted_page() {
    let html = concat!(
        "<style>@font-face{font-family:Arch;src:url(/bad.otf),",
        "url(/arch.otf) format('opentype'),url(/last.ttf)} ",
        "p{font-family:Arch}</style><p>A<script>1</script>"
    );
    let mime = &[("content-type", "font/otf")];
    let (mut app, table) = load(
        site()
            .page(HERE, "text/html", html)
            .reply("https://example.org/bad.otf", 200, mime, b"OTTO")
            .reply(
                "https://example.org/arch.otf",
                200,
                mime,
                &fonts::tests::cff_face(),
            ),
    );
    assert_eq!(
        table.urls(),
        [
            HERE,
            "https://example.org/bad.otf",
            "https://example.org/arch.otf"
        ]
    );
    assert!(laid(&app).fonts().unwrap().faces().maps(0, 'A'));
    assert!(!notes(&mut app).contains("Arch"));
}

#[test]
fn a_scripted_page_loads_only_complete_woff2_responses() {
    let html = "<style>@font-face{font-family:Icons;src:url(/i.woff2) format('woff2')}p{font-family:Icons}</style><p>\u{e000}<script>1</script>";
    let bytes = fonts::tests::woff2(&fonts::tests::ttf(&['\u{e000}'], 900));
    let url = "https://example.org/i.woff2";
    let mime = ("content-type", "font/woff2");
    for (status, headers, accepted) in [
        (206, &[mime][..], false),
        (200, &[mime, mime][..], false),
        (200, &[mime][..], true),
    ] {
        let (app, table) = load(
            site()
                .page(HERE, "text/html", html)
                .reply(url, status, headers, &bytes),
        );
        assert_eq!(table.urls(), [HERE, url]);
        assert_eq!(laid(&app).fonts().is_some(), accepted);
    }
}

#[test]
fn a_family_past_the_style_limit_is_named_safely_even_with_no_requests() {
    let css =
        "@font-face{font-family:Other;src:url(/unused)}".repeat(td_css::fonts::MAX_FONT_FACES);
    let html = format!("<style>{css}@font-face{{font-family:'Icons\u{202e}X';src:url(/private)}}p{{font-family:'Icons\u{202e}X'}}</style><p>m<script>1</script>");
    let (mut app, table) = load(site().page(HERE, "text/html", &html));
    assert_eq!(table.urls(), [HERE]);
    let said = notes(&mut app);
    assert!(
        !said.contains('\u{202e}') && !said.contains("/private"),
        "{said}"
    );
    assert!(said.contains("Icons?X"), "{said}");
}

#[test]
fn a_scripted_page_names_faces_past_its_network_allowance() {
    let mut css = String::new();
    let mut table = site();
    for i in 0..17 {
        css += &format!("@font-face{{font-family:Icons;src:url(/{i}.woff)}}");
        table = table.reply(
            &format!("https://example.org/{i}.woff"),
            200,
            WOFF,
            &fonts::tests::woff(&fonts::tests::ttf(&['m'], 500)),
        );
    }
    let html = format!("<style>{css}p{{font-family:Icons}}</style><p>m<script>1</script>");
    let (mut app, table) = load(table.page(HERE, "text/html", &html));
    assert_eq!(table.urls().len(), 17);
    assert_eq!(app.current.fonts.as_ref().unwrap().count(), (16, 17));
    assert!(notes(&mut app).contains("Icons"));
}

#[test]
fn one_request_serves_multiple_rules_and_each_tries_its_own_fallback() {
    let css = "@font-face{font-family:Icons;src:url(/broken),url(/i.woff)}".repeat(20);
    let html = format!("<style>{css}@font-face{{font-family:Icons;src:url(/broken),url(/absent)}}p{{font-family:Icons}}</style><p>\u{e000}<script>1</script>");
    let (app, table) = load(replies(site().page(HERE, "text/html", &html)));
    let mut urls = table.urls();
    urls.sort();
    let mut expected = [
        HERE,
        "https://example.org/broken",
        "https://example.org/absent",
        FACE,
    ];
    expected.sort();
    assert_eq!(urls, expected);
    assert_eq!(app.current.fonts.as_ref().unwrap().count(), (20, 21));
}

#[test]
fn require_complete_font_responses() {
    let html = format!("{ICONS}<script>1</script>");
    let bytes = fonts::tests::woff(&fonts::tests::ttf(&['\u{e000}'], 900));
    for (status, headers) in [
        (206, WOFF),
        (200, &[WOFF[0], WOFF[0]][..]),
        (200, &[("content-type", "text/plain")][..]),
    ] {
        let (app, table) = load(
            site()
                .page(HERE, "text/html", &html)
                .reply(FACE, status, headers, &bytes),
        );
        assert!(laid(&app).fonts().is_none());
        assert_eq!(table.urls(), [HERE, FACE]);
    }
}

#[test]
fn many_images_can_reuse_the_same_slots() {
    let html = format!("{}<script>1</script>", "<img src='/one.png'>".repeat(68));
    let (_, table) = load(replies(site().page(HERE, "text/html", &html)));
    assert_eq!(table.urls().iter().filter(|url| *url == ONE).count(), 68);
}

#[test]
fn edits_share_the_face_and_source_limits() {
    for (src, count) in [
        ("url(/i.woff)", 8),
        ("url(/missing),url(/two),url(/i.woff)", 16),
    ] {
        let html=format!("<style id=s></style><p>click \u{e000}</p><script>
            let i=0;
            document.addEventListener('click',()=>{{
              document.getElementById('s').textContent=
                '@font-face{{font-family:Icons;src:{src}}}p{{font-family:Icons;margin-top:'+ ++i+'px}}';
            }});
        </script>");
        let (mut app, table) = load(replies(site().page(HERE, "text/html", &html)));
        for _ in 0..10 {
            dispatch(&mut app);
            fonted_ticking(&mut app);
        }
        assert_eq!(table.urls().len(), count + 1, "{src}");
    }
}

#[test]
fn a_private_layout_measures_with_the_loaded_font() {
    let html="<style>@font-face{font-family:Icons;src:url(/i.woff)}span{font:16px Icons;font-family:Icons}</style>
        <p id=t>click</p><span id=x>\u{e000}</span>
        <script>document.addEventListener('click',()=>{
           const w=document.getElementById('x').getBoundingClientRect().width;
           document.getElementById('t').textContent='width '+Math.round(w*10);
        })</script>";
    let table = Arc::new(replies(site().page(HERE, "text/html", html)));
    let faces = fonts::tests::prose();
    let surface = Surface::new(800, 600, Scale::new(1).unwrap()).unwrap();
    let mut app = App::new(table, surface, Some(faces.data().clone())).unwrap();
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    fonted_ticking(&mut app);
    assert!(laid(&app).fonts().is_some());
    dispatch(&mut app);
    assert!(page_text(&app).contains("width 144"), "{}", page_text(&app));
}

// A scripted click holds the test clock at the time of input.
fn fonted_ticking(app: &mut App) {
    if app.clock.fixed.is_none() {
        return fonted(app);
    }
    let deadline = Instant::now() + WAIT;
    while app
        .current
        .fonts
        .as_ref()
        .is_some_and(|fonts| fonts.out() || fonts.due(u64::MAX))
        || app.current.relayout.is_some()
        || app.current.again
    {
        assert!(Instant::now() < deadline);
        app.clock.fixed = Some(app.clock.fixed.unwrap_or(0) + fonts::FONT_SETTLE);
        app.poll(0);
        std::thread::sleep(Duration::from_millis(2));
    }
}
