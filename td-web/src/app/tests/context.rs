use super::*;

fn context(a: &mut App, (x, y): (i64, i64)) {
    a.input(Input::Context { x, y }, &mut Board::default());
}

#[test]
fn firefox_browser_menu_keeps_the_address_and_requires_a_person() {
    for scheme in ["http", "https"] {
        let url = format!("{scheme}://example.org/");
        let mut a = app(Table::default().page(&url, "text/html", "<p>page"));
        typed(&mut a, &format!("{url}#before"));
        let (send, seen) = mpsc::channel();
        a.firefox.test_open = Some(Arc::new(move |url| {
            send.send(url.to_owned()).unwrap();
            firefox::Answer::Opened
        }));
        let at = (a.surface.width as i64 - 80, 10 * ROW as i64 + 12);
        for (open, press) in [(true, false), (false, true)] {
            a.driven = open;
            key(&mut a, "F10");
            assert!(a.browser_menu_open());
            let menu = framed_text(&mut a);
            assert!(menu.contains("Open in Firefox"), "{menu}");
            assert!(!menu.contains("Open link in Firefox"));
            a.driven = press;
            a.click_at(at, 100);
            a.driven = false;
            assert!(a.status_text().contains("only you can open"));
            assert!(a.firefox.pending.is_none() && seen.try_recv().is_err());
        }
        a.private = true;
        key(&mut a, "F10");
        a.current.fragment = Some("after".into());
        a.click_at(at, 200);
        assert!(framed_text(&mut a).contains("Firefox keeps URLs in history"));
        assert!(seen.try_recv().is_err());
        choose(&mut a, 1);
        wait(&mut a, |a| a.firefox.pending.is_none());
        assert_eq!(seen.recv_timeout(WAIT).unwrap(), format!("{url}#before"));
    }
}

#[test]
fn firefox_leaving_private_mode_hides_the_outcome_but_keeps_the_slot() {
    let mut a = app(site());
    a.toggle_private();
    assert!(a.private);
    let (complete, reply) = mpsc::channel();
    a.firefox.pending = Some(reply);
    a.firefox.until = Some(Instant::now() + WAIT);
    a.toggle_private();
    assert!(!a.private && a.firefox.pending.is_some());
    let before = a.status_text().to_string();
    complete.send(firefox::Answer::Opened).unwrap();
    a.settle_firefox();
    assert!(a.firefox.pending.is_none());
    assert_eq!(a.status_text(), before);
}

#[test]
fn firefox_browser_menu_omits_local_and_alternate_views() {
    let dir = td_fs::TempDir::new("td-web-firefox-views").unwrap();
    let mut a = app_with_profile(Arc::new(story()), &dir);
    let absent = |a: &mut App| {
        key(a, "F10");
        assert!(a.browser_menu_open());
        assert!(!framed_text(a).contains("Open in Firefox"));
        key(a, "Escape");
    };
    absent(&mut a);
    typed(&mut a, "example.org/story");
    key(&mut a, "C-M-r");
    settle(&mut a);
    assert!(a.reading.is_some());
    absent(&mut a);
    key(&mut a, "C-M-r");
    key(&mut a, "C-u");
    settle(&mut a);
    assert!(a.current.doc.source);
    absent(&mut a);
    a.show_history();
    settle(&mut a);
    assert!(a.current.doc.own_list);
    absent(&mut a);
}

#[test]
fn firefox_browser_menu_is_available_from_the_file_notice() {
    let mut a = app(Table::default().page("https://example.org/file", "application/zip", "data"));
    typed(&mut a, "example.org/file");
    let text = framed_text(&mut a);
    assert!(
        text.contains("F10") && text.contains("Open in Firefox"),
        "{text}"
    );
    assert!(text.contains("Ctrl+S saves it"));
    let (send, seen) = mpsc::channel();
    a.firefox.test_open = Some(Arc::new(move |url| {
        send.send(url.to_owned()).unwrap();
        firefox::Answer::Opened
    }));
    key(&mut a, "F10");
    a.click_at((a.surface.width as i64 - 80, 10 * ROW as i64 + 12), 200);
    wait(&mut a, |a| a.firefox.pending.is_none());
    assert_eq!(seen.recv_timeout(WAIT).unwrap(), "https://example.org/file");
}

#[test]
fn firefox_menu_offers_the_web_page_and_its_http_link() {
    for scheme in ["http", "https"] {
        let url = format!("{scheme}://example.org/");
        let mut a =
            app(Table::default().page(&url, "text/html", "<a href='/a'>link</a><p>text</p>"));
        typed(&mut a, &url);
        let link = point(&a, 0, 1);
        context(&mut a, link);
        let menu = framed_text(&mut a);
        assert!(menu.contains("Open link in Firefox"), "{menu}");
        assert!(menu.contains("Open in Firefox"), "{menu}");
        key(&mut a, "Escape");
        let text = point(&a, 1, 1);
        context(&mut a, text);
        let menu = framed_text(&mut a);
        assert!(!menu.contains("Open link in Firefox"), "{menu}");
        assert!(menu.contains("Open in Firefox"), "{menu}");
        key(&mut a, "Escape");
        key(&mut a, "C-u");
        settle(&mut a);
        assert!(a.current.doc.source);
        context(&mut a, text);
        assert!(!framed_text(&mut a).contains("Firefox"));
    }
}

#[test]
fn firefox_asks_in_private_mode_and_refuses_driven_input() {
    let mut a = app(Table::default().page("https://example.org/", "text/html", "<p>text"));
    a.private = true;
    typed(&mut a, "example.org/");
    let text = point(&a, 0, 1);
    context(&mut a, text);
    choose(&mut a, 1);
    let menu = framed_text(&mut a);
    assert!(menu.contains("Firefox keeps URLs in history"), "{menu}");
    key(&mut a, "Escape");
    context(&mut a, text);
    a.driven = true;
    choose(&mut a, 1);
    a.driven = false;
    assert!(
        a.status_text().contains("only you can open"),
        "{}",
        a.status_text()
    );
    assert!(a.menu.is_none());
}

#[test]
fn firefox_encodes_the_fragment_and_enforces_the_portal_bound() {
    let mut a = app(Table::default().page("https://example.org/", "text/html", "<p>page"));
    typed(&mut a, "example.org/");
    let (send, seen) = mpsc::channel();
    a.firefox.test_open = Some(Arc::new(move |url| {
        send.send(url.to_owned()).unwrap();
        firefox::Answer::Opened
    }));
    let text = point(&a, 0, 1);
    a.current.fragment = Some("section 1%20<é>\n".into());
    context(&mut a, text);
    choose(&mut a, 1);
    wait(&mut a, |a| a.firefox.pending.is_none());
    assert_eq!(a.status_text(), "opened in Firefox");
    assert_eq!(
        seen.recv_timeout(WAIT).unwrap(),
        "https://example.org/#section%201%20%3C%C3%A9%3E%0A"
    );
    let size = crate::links::MAX_URL_BYTES - "https://example.org/#".len();
    a.current.fragment = Some("a".repeat(size));
    context(&mut a, text);
    choose(&mut a, 1);
    wait(&mut a, |a| a.firefox.pending.is_none());
    assert_eq!(
        seen.recv_timeout(WAIT).unwrap().len(),
        crate::links::MAX_URL_BYTES
    );
    a.current.fragment = Some("a".repeat(size - 1) + " ");
    context(&mut a, text);
    choose(&mut a, 1);
    assert_eq!(a.status_text(), "address too long for Firefox");
    assert!(seen.try_recv().is_err());
}

#[test]
fn firefox_refuses_a_hidden_private_warning_or_no_worker_memory() {
    let mut a = app(Table::default().page("https://example.org/", "text/html", "<p>page"));
    a.toggle_private();
    typed(&mut a, "example.org/");
    let text = point(&a, 0, 1);
    context(&mut a, text);
    let surface = a.surface;
    a.surface = Surface::new(800, 4 * ROW, Scale::new(1).unwrap()).unwrap();
    choose(&mut a, 1);
    assert_eq!(
        a.status_text(),
        "enlarge the window for the Firefox warning"
    );
    assert!(a.firefox.pending.is_none() && !a.firefox.confirmed);
    a.surface = surface;
    a.firefox.confirmed = true;
    a.toggle_private();
    a.toggle_private();
    assert!(a.private && !a.firefox.confirmed);
    let url = Url::parse("https://example.org/").unwrap();
    let target = firefox::Target::capture(&a.window_budget, &url, None, false).unwrap();
    let page = a.renderer.budget();
    let _room = page.charge(page.limit() - page.used()).unwrap();
    a.send_firefox(target);
    assert_eq!(a.status_text(), "no memory to ask Firefox");
    assert!(a.firefox.pending.is_none() && !a.firefox.confirmed);
}

#[test]
fn firefox_is_absent_on_reader_view_and_own_pages() {
    let dir = td_fs::TempDir::new("td-web-firefox").unwrap();
    let mut a = app_with_profile(Arc::new(story()), &dir);
    typed(&mut a, "example.org/story");
    key(&mut a, "C-M-r");
    settle(&mut a);
    assert!(a.reading.is_some());
    context(&mut a, (260, 130));
    assert!(a.menu.is_some());
    assert!(!framed_text(&mut a).contains("Firefox"));
    key(&mut a, "Escape");
    key(&mut a, "C-M-r");
    a.show_history();
    settle(&mut a);
    assert!(a.current.doc.own_list);
    context(&mut a, (260, 130));
    assert!(!framed_text(&mut a).contains("Firefox"));
}

#[test]
fn firefox_gets_the_address_at_the_press_and_only_one_at_a_time() {
    use std::sync::Mutex;
    let mut a = app(Table::default().page(
        "https://example.org/index",
        "text/html",
        "<base href='/dir/'><p><a href='first#here'>link</a></p><p style='height:3000px'>more</p>",
    ));
    typed(&mut a, "example.org/index");
    let (sent, seen) = mpsc::channel();
    let (release, go) = mpsc::channel();
    let go = Mutex::new(go);
    a.firefox.test_open = Some(Arc::new(move |url| {
        sent.send(url.to_owned()).unwrap();
        go.lock()
            .unwrap()
            .recv()
            .unwrap_or(firefox::Answer::Refused)
    }));
    let link = point(&a, 0, 1);
    context(&mut a, link);
    a.scroll(8);
    choose(&mut a, 4);
    assert_eq!(
        seen.recv_timeout(WAIT).unwrap(),
        "https://example.org/dir/first#here"
    );
    assert!(a.firefox.pending.is_some());
    a.poll(0);
    assert!(a.status_text().contains("asking Firefox"));
    context(&mut a, (260, 130));
    key(&mut a, "Escape");
    assert!(seen.try_recv().is_err());
    release.send(firefox::Answer::Opened).unwrap();
    wait(&mut a, |a| a.firefox.pending.is_none());
    assert_eq!(a.status_text(), "opened in Firefox");
    assert_eq!(a.address.text(), "https://example.org/index");
}

#[test]
fn firefox_distinguishes_a_closed_browser_a_refusal_and_no_answer() {
    let mut a = app(Table::default().page("https://example.org/", "text/html", "<p>text"));
    typed(&mut a, "example.org/");
    for (answer, message) in [
        (firefox::Answer::Absent, "Firefox is not running"),
        (firefox::Answer::Refused, "Firefox handoff refused"),
        (firefox::Answer::Late, "Firefox did not answer in time"),
    ] {
        a.firefox.test_open = Some(Arc::new(move |_| answer));
        let text = point(&a, 0, 1);
        context(&mut a, text);
        choose(&mut a, 1);
        wait(&mut a, |a| a.firefox.pending.is_none());
        assert_eq!(a.status_text(), message);
    }
}

#[test]
fn firefox_gets_only_the_address_of_a_post_and_requires_private_consent() {
    let mut a = app(Table::default().page(
        "https://example.org/start", "text/html",
        "<form method=post action=/done><input name=x value=secret><input type=submit id=go></form>",
    ).reply("POST https://example.org/done",200,&[("content-type","text/html")],b"<p>Sent"));
    a.private = true;
    let (send, seen) = mpsc::channel();
    a.firefox.test_open = Some(Arc::new(move |url| {
        send.send(url.to_owned()).unwrap();
        firefox::Answer::Opened
    }));
    typed(&mut a, "example.org/start");
    let at = on_control(&a, by_id(&a, "go"));
    a.mouse(PointerPhase::Press, at, false);
    a.mouse(PointerPhase::Release, at, false);
    settle(&mut a);
    let text = point(&a, 0, 1);
    context(&mut a, text);
    choose(&mut a, 1);
    assert!(a.firefox.pending.is_none());
    assert!(seen.try_recv().is_err());
    key(&mut a, "Return"); // Cancel by default.
    assert!(!a.firefox.confirmed);
    context(&mut a, text);
    choose(&mut a, 1);
    choose(&mut a, 1);
    wait(&mut a, |a| a.firefox.pending.is_none());
    assert_eq!(seen.recv_timeout(WAIT).unwrap(), "https://example.org/done");
    assert!(a.firefox.confirmed);
    assert!(a.status_text().contains("without sending the form again"));
    context(&mut a, text);
    choose(&mut a, 1);
    assert!(a.menu.is_none());
    wait(&mut a, |a| a.firefox.pending.is_none());
    assert_eq!(seen.recv_timeout(WAIT).unwrap(), "https://example.org/done");
}

#[test]
fn firefox_never_receives_a_script_click_or_control_menu_action() {
    let mut a = app(Table::default().page(
        "https://example.org/", "text/html",
        "<a href=/x>link</a><script>document.addEventListener('click', e => e.preventDefault())</script>",
    ));
    a.script = true;
    typed(&mut a, "example.org/");
    let (send, seen) = mpsc::channel();
    a.firefox.test_open = Some(Arc::new(move |url| {
        send.send(url.to_owned()).unwrap();
        firefox::Answer::Opened
    }));
    let link = point(&a, 0, 1);
    a.click_at(link, 5000);
    wait(&mut a, |a| a.current.task.is_none());
    assert!(a.menu.is_none());
    a.driven = true;
    context(&mut a, link);
    a.driven = false;
    choose(&mut a, 4);
    assert!(a.firefox.pending.is_none());
    assert!(seen.try_recv().is_err());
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
