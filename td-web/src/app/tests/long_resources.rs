use super::*;
use crate::address::MAX_URL;

const PAGE: &str = "https://example.org/";

fn address(bytes: usize, suffix: &str) -> String {
    format!(
        "{PAGE}{}{suffix}",
        "a".repeat(bytes - PAGE.len() - suffix.len())
    )
}

#[test]
fn short_redirect_keeps_the_base_for_pictures_and_fonts() {
    let image = "https://example.org/image.png";
    let face = "https://example.org/font.ttf";
    let table = Arc::new(Table::default()
        .redirect("https://example.org/from", PAGE)
        .page(PAGE,"text/html", "<style>@font-face{font-family:Body;src:url(font.ttf)}p{font-family:Body}</style><p>m</p><img src=image.png>")
        .picture(image, &png(8,8,[2,4,6]))
        .reply(face, 200, &[("content-type","font/ttf")], &fonts::tests::ttf(&['m'],600)));
    let mut app = app_over(table.clone());
    typed(&mut app, "example.org/from");
    assert_eq!(app.base().unwrap().text(), PAGE);
    assert_eq!(app.fetched_base().unwrap().text(), PAGE);
    pictured(&mut app);
    fonted(&mut app);
    assert!(table.urls().iter().any(|url| url == image));
    assert!(table.urls().iter().any(|url| url == face));
}

#[test]
fn short_pushed_path_changes_only_the_visible_base() {
    let start = "https://example.org/starting-address";
    let mut app = app(Table::default().page(
        start,
        "text/html",
        "<p>ok</p><script>history.pushState(null,'','/a')</script>",
    ));
    app.script = true;
    app.open(start);
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/a");
    assert_eq!(app.base().unwrap().path_and_query(), "/a");
    assert_eq!(app.fetched_base().unwrap().text(), start);
}

#[test]
fn sheets_ask_the_whole_address_once_and_skip_the_next_byte() {
    for bytes in [6000, MAX_URL] {
        let sheet = address(bytes, ".css");
        let too_long = address(MAX_URL + 1, ".css");
        let html = format!("<link rel=stylesheet href='{sheet}'><link rel=stylesheet href='{too_long}'><span>hidden</span>seen");
        let table = Arc::new(
            Table::default()
                .page(PAGE, "text/html", &html)
                .sheet(&sheet, "span{display:none}"),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org/");
        assert_eq!(page_text(&app).trim(), "seen");
        assert_eq!(table.urls().len(), 2);
        assert!(table.urls().contains(&sheet));
    }
}

#[test]
fn images_do_not_fetch_a_prefix_of_an_overlong_address() {
    let image = address(MAX_URL, ".png");
    let html = format!("<img src='{image}'><img src='{image}z'>");
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html", &html)
            .picture(&image, &png(16, 9, [2, 4, 6])),
    );
    let mut app = app_over(table.clone());
    typed(&mut app, "example.org/");
    pictured(&mut app);
    assert_eq!(fits(&app).len(), 1);
    assert_eq!(table.urls().len(), 2);
    assert!(table.urls().contains(&image));
}

#[test]
fn tab_icons_keep_their_origin_and_body_limit_on_long_addresses() {
    let icon = address(6000, ".png");
    let html = format!(
        "<link rel=icon href='https://other.example/{}'><link rel=icon href='{icon}'>",
        "x".repeat(6000)
    );
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html", &html)
            .picture(&icon, &png(16, 16, [9, 8, 7])),
    );
    let mut app = app_over(table.clone());
    typed(&mut app, "example.org/");
    pictured(&mut app);
    assert!(app.tab_icon(0).is_some());
    let asked = table.asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert!(asked[1].0 == icon);
    assert_eq!(asked[1].1.limit, 64 << 10);
}

#[test]
fn background_and_font_urls_use_the_long_final_sheet_address() {
    let sheet = address(MAX_URL, "/a.css");
    let image = address(MAX_URL, "/b.png");
    let face = address(MAX_URL, "/c.ttf");
    let font = fonts::tests::ttf(&['m'], 600);
    let table = Arc::new(Table::default().page(PAGE,"text/html","<link rel=stylesheet href=/old><p>m")
        .redirect("https://example.org/old", &sheet)
        .sheet(&sheet, "@font-face{font-family:Body;src:url(c.ttf)}p{font-family:Body;background:url(b.png) no-repeat}")
        .picture(&image,&png(8,8,[1,2,3]))
        .reply(&face, 200, &[("content-type","font/ttf")], &font));
    let mut app = app_over(table.clone());
    typed(&mut app, "example.org/");
    pictured(&mut app);
    fonted(&mut app);
    assert!(table.urls().contains(&image));
    assert!(table.urls().contains(&face));
    assert!(laid(&app).fonts().is_some());
    assert_eq!(images(&mut app).len(), 1);
}

#[test]
fn background_addresses_share_the_existing_megabyte_across_a_page() {
    let dir = address(63000, "/");
    let mut html = format!("<base href='{dir}'>");
    for len in 1..=17 {
        html.push_str(&format!(
            "<div style='height:1px;background:url({}.png)'></div>",
            "x".repeat(len)
        ));
    }
    html.push_str("<div style='height:1px;background:url(/short.png)'></div>");
    let table = Arc::new(Table::default().page(PAGE, "text/html", &html));
    let mut app = app_over(table.clone());
    typed(&mut app, "example.org/");
    pictured(&mut app);
    let asked = table.urls();
    assert_eq!(asked.iter().filter(|url| url.starts_with(&dir)).count(), 16);
    assert!(asked
        .iter()
        .any(|url| url == "https://example.org/short.png"));
}

#[test]
fn inline_css_sends_long_font_and_background_addresses() {
    let image = address(6000, ".png");
    let face = address(6000, ".ttf");
    let html = format!("<style>@font-face{{font-family:Body;src:url({face})}}p{{font-family:Body;background:url({image}) no-repeat}}</style><p>m");
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html", &html)
            .picture(&image, &png(8, 8, [1, 2, 3]))
            .reply(
                &face,
                200,
                &[("content-type", "font/ttf")],
                &fonts::tests::ttf(&['m'], 600),
            ),
    );
    let mut app = app_over(table.clone());
    typed(&mut app, "example.org/");
    pictured(&mut app);
    fonted(&mut app);
    assert!(table.urls().contains(&face));
    assert!(table.urls().contains(&image));
    assert!(laid(&app).fonts().is_some());
    assert_eq!(images(&mut app).len(), 1);
}
