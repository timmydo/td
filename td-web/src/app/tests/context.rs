use super::*;

fn context(a: &mut App, (x, y): (i64, i64)) {
    a.input(Input::Context { x, y }, &mut Board::default());
}

#[test]
fn right_click_opens_a_link_in_a_new_tab_without_changing_the_source() {
    let table = Arc::new(site());
    let mut a = app_over(table.clone());
    typed(&mut a, "example.org/");
    let link = point(&a, 0, 1);
    context(&mut a, link);
    key(&mut a, "Return");
    settle(&mut a);
    assert_eq!(a.tabs.len(), 2);
    assert_eq!(a.address.text(), "https://example.org/a");
    key(&mut a, "C-1");
    settle(&mut a);
    assert_eq!(a.address.text(), "https://example.org/");
    assert!(a.back.is_empty());
    relaid(&mut a);
    let link = point(&a, 0, 1);
    context(&mut a, link);
    key(&mut a, "Down");
    key(&mut a, "Return");
    assert_eq!(a.tabs.len(), 3);
    assert_eq!(a.tabs.active(), 0);
    assert_eq!(
        table.urls(),
        ["https://example.org/", "https://example.org/a"]
    );
}

fn choose(a: &mut App, row: usize) -> Board {
    let mut board = Board::default();
    for _ in 0..row {
        key(a, "Down");
    }
    a.input(
        Input::Key {
            chord: "Return",
            repeat: false,
        },
        &mut board,
    );
    board
}

#[test]
fn save_link_downloads_without_navigating_or_relaxing_network_reach() {
    let temp = home();
    let url = "https://other.test/export";
    let table = Arc::new(
        Table::default()
            .page(
                "https://example.org/index",
                "text/html",
                "<a href='https://other.test/export'>Download</a>",
            )
            .reply(
                url,
                302,
                &[("location", "https://example.org/result")],
                b"redirect",
            )
            .reply(
                "https://example.org/result",
                200,
                &[("content-disposition", "attachment; filename=report.csv")],
                b"abc",
            ),
    );
    let mut a = app_over(table.clone());
    a.cookies.keep(
        &Url::parse(url).unwrap(),
        &[("set-cookie".into(), "k=v; SameSite=Strict; Secure".into())],
    );
    a.home = Some(temp.to_path_buf());
    typed(&mut a, "example.org/index");
    let link = point(&a, 0, 1);
    context(&mut a, link);
    choose(&mut a, 3);
    assert!(a.saving.is_some());
    assert!(save_done(&mut a).contains("saved 3 bytes"));
    assert_eq!(a.address.text(), "https://example.org/index");
    assert!(a.back.is_empty());
    assert_eq!(
        std::fs::read(temp.join("Downloads/report.csv")).unwrap(),
        b"abc"
    );
    assert_eq!(
        table.reach(),
        [
            ("https://example.org/index".into(), false),
            (url.into(), true),
            ("https://example.org/result".into(), true)
        ]
    );
    assert_eq!(table.sent()[1].1, "");
    assert!(table
        .asked
        .lock()
        .unwrap()
        .iter()
        .skip(1)
        .all(|(_, ask)| ask.limit == u64::MAX && ask.deadline.is_some()));
}

#[test]
fn copying_uses_the_clicked_link_and_includes_fragments() {
    let mut a = app(Table::default().page(
        "https://example.org/index",
        "text/html",
        "<base href='/docs/'><p><a href='page#top'>Guide</a></p><p>More</p>",
    ));
    typed(&mut a, "example.org/index#here");
    let link = point(&a, 0, 1);
    context(&mut a, link);
    assert_eq!(
        choose(&mut a, 2).copies,
        ["https://example.org/docs/page#top"]
    );
    let text = point(&a, 1, 1);
    context(&mut a, text);
    assert_eq!(choose(&mut a, 0).copies, ["https://example.org/index#here"]);
    key(&mut a, "C-a");
    context(&mut a, text);
    let board = choose(&mut a, 0);
    assert_eq!(board.copies.len(), 1);
    assert!(board.copies[0].contains("More"));
}

#[test]
fn context_menu_dismisses_suggestions_and_closes_on_portal_navigation() {
    let dir = td_fs::TempDir::new("td-web-context").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    typed(&mut a, "example.org/");
    key(&mut a, "C-l");
    key(&mut a, "e");
    key(&mut a, "x");
    context(&mut a, (300, 34));
    assert!(a.suggestions.is_none() && a.menu.is_none());
    key(&mut a, "Escape");
    let link = point(&a, 0, 1);
    context(&mut a, link);
    a.go_by("https://example.org/b", crate::app::Chooser::Elsewhere);
    assert!(a.menu.is_none());
    settle(&mut a);
    assert_eq!(a.tabs.len(), 1);
}

#[test]
fn a_script_overlay_does_not_offer_a_link_underneath() {
    let mut a=app(Table::default().page("https://example.org/","text/html",
    "<div style='position:relative;height:60px'><a href=/a>link</a><div style='position:absolute;inset:0;z-index:1'></div></div><script>document.title='active'</script>"));
    a.script = true;
    typed(&mut a, "example.org/");
    assert!(a.current.doc.script.is_some());
    let link = point(&a, 0, 1);
    context(&mut a, link);
    let board = choose(&mut a, 0);
    assert_eq!(board.copies, ["https://example.org/"]);
    assert_eq!(a.tabs.len(), 1);
}

#[test]
fn a_moved_link_is_not_activated_from_the_menu() {
    let mut a = app(Table::default().page(
        "https://example.org/",
        "text/html",
        "<p><a href=/a>link</a></p><p style='height:3000px'>more</p>",
    ));
    typed(&mut a, "example.org/");
    let link = point(&a, 0, 1);
    context(&mut a, link);
    a.scroll(8);
    key(&mut a, "Return");
    assert_eq!(a.tabs.len(), 1);
    assert!(
        a.status_text().starts_with("link changed"),
        "{}",
        a.status_text()
    );
}

#[test]
fn a_context_press_cancels_only_the_default_of_a_running_click() {
    for toolbar in [false, true] {
        let mut a = app(Table::default().page(
            "https://example.org/",
            "text/html",
            "<a href=/a>link</a><p id=t>.</p><script>document.onclick=()=>document.getElementById('t').textContent='handled'</script>",
        ));
        a.script = true;
        typed(&mut a, "example.org/");
        let link = point(&a, 0, 1);
        a.click_at(link, 5000);
        assert!(a.current.task.is_some());
        context(&mut a, if toolbar { (0, 0) } else { link });
        wait(&mut a, |a| a.current.task.is_none());
        relaid(&mut a);
        assert!(a.loading.is_none());
        assert!(a.current.doc.script.as_ref().unwrap().running());
        assert!(page_text(&a).contains("handled"));
    }
}

#[test]
fn copying_reports_a_lost_selection() {
    let mut a = app(Table::default().page("https://example.org/", "text/html", "<p>chosen</p>"));
    typed(&mut a, "example.org/");
    key(&mut a, "C-a");
    let text = point(&a, 0, 1);
    context(&mut a, text);
    a.current.view.selection = None;
    assert!(choose(&mut a, 0).copies.is_empty());
    assert!(a.status_text().starts_with("selection changed"));
}

#[test]
fn anchor_links_saved_from_the_menu_use_document_authority() {
    let temp = home();
    let (mut a, table) = scripts::script_link(
        "<a href=/b>go</a><script>document.querySelector('a').rel='noopener'</script>",
    );
    a.home = Some(temp.to_path_buf());
    let at = point(&a, 0, 1);
    context(&mut a, at);
    choose(&mut a, 3);
    let _ = save_done(&mut a);
    scripts::assert_script_link(&table);
}
