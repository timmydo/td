use super::*;
use td_ui::window::FrameText;

fn send(app: &mut App, query: &str) -> String {
    let mut out = FrameText::default();
    app.desktop_search(query, &mut out);
    out.as_str().to_owned()
}

#[test]
fn a_plain_search_cannot_control_a_browser() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    assert!(send(&mut app, "1 follow 1").contains("History search unavailable"));
    let reply = send(&mut app, "\u{e000}1 follow 1");
    assert!(reply.contains("Read"), "{reply}");
    assert!(app.loading.is_none());
}

fn describe(app: &mut App) -> String {
    let mut out = FrameText::default();
    app.describe_frame(app.surface, &mut Recorded(Vec::new()), Some(&mut out));
    app.redraw = false;
    out.as_str().to_owned()
}

fn act(app: &mut App, action: &str) -> String {
    let frame = describe(app);
    let view = frame
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Web view ")
        .unwrap();
    send(app, &format!("\u{e000}{view} {action}"))
}

#[test]
fn desktop_find_restores_the_address_and_marks_truncated_counts() {
    let mut app = app(site().page(
        "https://example.org/many",
        "text/html",
        &format!("<p>{}", "a ".repeat(td_page::search::MAX_HITS + 1)),
    ));
    typed(&mut app, "example.org/many");
    app.focus = Focus::Address;
    app.address.set_text("").unwrap();
    let answer = act(&mut app, "find a");
    assert_eq!(
        (app.address.text(), answer.as_str()),
        ("https://example.org/many", "Matches: 10000+")
    );
}

#[test]
fn desktop_actions_survive_polling_an_unchanged_download() {
    let temp = home();
    let (gate, release) = gate(downloads_site(), &["https://example.org/notes.txt"]);
    let mut app = app_over(gate.clone());
    app.home = Some(temp.to_path_buf());
    type_address(&mut app, "example.org/notes.txt");
    release.send(()).unwrap();
    settle(&mut app);
    key(&mut app, "C-s");
    wait(&mut app, |_| out(&gate) == 2);
    let frame = describe(&mut app);
    let serial = frame
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Web view ")
        .unwrap();
    app.poll(0);
    let answer = send(&mut app, &format!("\u{e000}{serial} find a"));
    key(&mut app, "Escape");
    release.send(()).unwrap();
    idle(&app);
    assert!(answer.contains("Matches:"), "{answer}");
}

#[test]
fn reading_a_long_page_advances_without_losing_the_last_line_and_finds_the_boundary() {
    let mut a = article();
    assert!(describe(&mut a).contains("Page tab 1 offset 0\n"));
    assert!(act(&mut a, "scroll down").contains("Scrolled"));
    assert!((1..a.pane().height()).contains(&a.current.view.y));
    assert!(act(&mut a, "scroll up").contains("Scrolled"));
    assert_eq!(a.current.view.y, 0);
    assert!(act(&mut a, "scroll up").contains("top"));
    assert!(act(&mut a, "scroll bottom").contains("Scrolled"));
    assert!(describe(&mut a).contains("offscreen"));
    assert!(act(&mut a, "scroll down").contains("bottom"));
    assert!(act(&mut a, "scroll top").contains("Scrolled"));
    assert!(describe(&mut a).contains("Page tab 1 offset 0\n"));
    assert!(act(&mut a, "scroll diagonal").contains("unavailable"));
}

#[test]
fn a_label_must_name_one_visible_link_and_never_a_prefix() {
    let mut a = app(site().page(
        "https://example.org/labels",
        "text/html",
        "<a href=/a>More</a> <a href=/b>MORE</a> <a href=/a>Read <strong>Now</strong></a>
        <a style='display:none' href=/b>Read Now</a>",
    ));
    typed(&mut a, "example.org/labels");
    for action in ["label More", "label Read", "label Rea", "label Read Later"] {
        assert!(act(&mut a, action).contains("unavailable"));
        assert!(a.loading.is_none());
    }
    assert!(act(&mut a, "label read   now").contains("Navigation"));
    settle(&mut a);
    assert_eq!(a.address.text(), "https://example.org/a");
}

#[test]
fn long_or_incompletely_enumerated_links_decline_label_navigation() {
    let long = "b".repeat(90);
    let html = format!("<a href=/a>{long}x</a>");
    let mut a = app(site().page("https://example.org/many", "text/html", &html));
    a.surface = Surface::new(2048, 1024, Scale::default()).unwrap();
    typed(&mut a, "example.org/many");
    assert!(describe(&mut a).contains(&long));
    assert!(act(&mut a, &format!("label {long}")).contains("unavailable"));
    let html = format!(
        "<a href=/a>X</a> {}<a href=/b>X</a>",
        "<a href=/a>a</a> ".repeat(23)
    );
    let mut a = app(site().page("https://example.org/many", "text/html", &html));
    typed(&mut a, "example.org/many");
    assert!(describe(&mut a).contains("[24]"));
    assert!(act(&mut a, "label X").contains("unavailable"));
    assert!(act(&mut a, "follow 1").contains("Navigation"));
}

#[test]
fn a_short_coverage_budget_must_not_make_a_duplicate_label_unique() {
    let html = format!(
        "<a href=/a>More</a><p>{}</p><a href=/b>More</a><div style='position:relative'>{}</div>",
        "text ".repeat(320),
        "<div></div>".repeat(1100)
    );
    let mut a = app(site().page("https://example.org/limited", "text/html", &html));
    a.surface = Surface::new(1600, 1000, Scale::default()).unwrap();
    typed(&mut a, "example.org/limited");
    let frame = describe(&mut a);
    assert!(frame.contains("[1] More"), "{frame}");
    assert!(!frame.contains("[2]"), "{frame}");
    assert!(frame.len() < 4000);
    assert!(act(&mut a, "label More").contains("unavailable"));
}

#[test]
fn scrolling_a_dense_page_overlaps_even_when_the_description_fills() {
    let mut html = String::from("<pre>");
    for n in 0..300 {
        html.push_str(&format!("row{n:03} {}\n", "a".repeat(130)));
    }
    let mut a = app(site().page("https://example.org/dense", "text/html", &html));
    a.surface = Surface::new(1800, 1400, Scale::default()).unwrap();
    typed(&mut a, "example.org/dense");
    let before = describe(&mut a);
    assert_eq!(before.len(), 4096);
    let last = before.lines().rev().nth(1).unwrap();
    assert!(last.starts_with("row"), "{last}");
    assert!(act(&mut a, "scroll down").contains("Scrolled"));
    let after = describe(&mut a);
    assert!(after.contains(last), "missing {last:?} in {after}");
    let mut frame = after;
    for _ in 0..25 {
        if frame.contains("Continuing after") {
            let repainted = describe(&mut a);
            assert_eq!(
                frame.split_once('\n').unwrap().1,
                repainted.split_once('\n').unwrap().1
            );
            frame = repainted;
        }
        if frame.contains("row299") {
            key(&mut a, "C-t");
            key(&mut a, "C-1");
            relaid(&mut a);
            assert!(!describe(&mut a).contains("Continuing after"));
            return;
        }
        let serial = frame
            .lines()
            .next()
            .unwrap()
            .strip_prefix("Web view ")
            .unwrap();
        let answer = send(&mut a, &format!("\u{e000}{serial} scroll down"));
        assert!(!answer.contains("Already"), "{answer}");
        frame = describe(&mut a);
    }
    panic!("last line never became readable");
}

#[test]
fn desktop_scroll_obeys_the_extent_outside_the_box() {
    let mut a = app(site().page(
        "https://example.org/short",
        "text/html",
        "<div style='height:30px;overflow:auto'><div style='height:3000px'>first</div></div>",
    ));
    typed(&mut a, "example.org/short");
    act(&mut a, "scroll bottom");
    assert_eq!(a.current.view.y, 0);
}

#[test]
fn moving_an_inner_box_restarts_the_visible_excerpt() {
    let html=format!("<body style=margin:0><div style='height:32px;overflow:auto'><div style='height:80px'>first</div>second</div><pre>{}</pre>",format!("{}\n","a".repeat(120)).repeat(45));
    let mut a = app(site().page("https://example.org/long", "text/html", &html));
    a.surface = Surface::new(1800, 1400, Scale::default()).unwrap();
    typed(&mut a, "example.org/long");
    act(&mut a, "scroll down");
    assert!(describe(&mut a).contains("Continuing after"));
    let pane = a.pane();
    a.motion(Some((pane.rect.x + pane.inset + 4, pane.rect.y + 8)));
    a.input(
        Input::Wheel {
            rows: 10,
            columns: 0,
        },
        &mut Board::default(),
    );
    finish_wheel(&mut a);
    let frame = describe(&mut a);
    assert!(!frame.contains("Continuing after"));
    assert!(frame.contains("second"));
}

#[test]
fn a_same_pane_fragment_navigation_restarts_the_visible_excerpt() {
    let html = format!("<pre>{}</pre>", format!("{}\n", "a".repeat(120)).repeat(45));
    let mut a = app(site().page("https://example.org/long", "text/html", &html));
    a.surface = Surface::new(1800, 1400, Scale::default()).unwrap();
    typed(&mut a, "example.org/long");
    act(&mut a, "scroll bottom");
    act(&mut a, "scroll down");
    assert!(describe(&mut a).contains("Continuing after"));
    let top = a.current.view.y;
    a.go("https://example.org/long#missing");
    assert_eq!(a.current.view.y, top);
    assert!(!describe(&mut a).contains("Continuing after"));
}

fn editor(markup: &str, https: bool) -> App {
    let url = if https {
        "https://example.org/edit"
    } else {
        "http://example.org/edit"
    };
    let mut a = app(site().page(url, "text/html", markup));
    typed(&mut a, url);
    key(&mut a, "Tab");
    a
}

#[test]
fn an_invitation_shares_no_content_and_only_a_painted_draft_can_be_inserted() {
    let mut a = editor("<form action=/sent><p>Private memo</p><input name=q><input type=password value=secret></form>", true);
    assert!(describe(&mut a).is_empty());
    key(&mut a, "C-M-y");
    let frame = describe(&mut a);
    assert!(frame.contains("Draft requested"), "{frame}");
    assert!(!frame.contains("memo") && !frame.contains("secret"));
    for bad in [
        "tab 1",
        "scroll down",
        "draft a\nb",
        "draft    ",
        "submit now",
    ] {
        let response = act(&mut a, bad);
        assert!(
            response.contains("unavailable") || response.contains("Read"),
            "{response}"
        );
    }
    let proposed = act(&mut a, "draft Hello! | yes");
    assert!(
        proposed.contains("review") && !proposed.contains("Hello"),
        "{proposed}"
    );
    let text = |a: &App| a.current.field.as_ref().unwrap().entry.text().to_owned();
    assert!(text(&a).is_empty());
    key(&mut a, "C-M-i");
    assert!(text(&a).is_empty(), "insertion raced ahead of painting");
    assert!(describe(&mut a).is_empty());
    let status = a.status_text();
    assert!(
        status.contains("Hello! | yes") && status.contains("Ctrl+Alt+I"),
        "{status}"
    );
    assert!(send(&mut a, "\u{e000}1 draft replacement").contains("Read"));
    a.input(
        Input::Key {
            chord: "C-M-i",
            repeat: true,
        },
        &mut Board::default(),
    );
    assert!(text(&a).is_empty());
    key(&mut a, "C-M-i");
    assert_eq!(text(&a), "Hello! | yes");
    assert!(a.loading.is_none() && a.current.pending.is_none());
    assert!(describe(&mut a).is_empty());
    key(&mut a, "C-M-y");
    assert!(describe(&mut a).is_empty(), "an occupied field was offered");
}

#[test]
fn drafts_never_admit_passwords_sensitive_fields_or_a_private_page() {
    for markup in [
        "<input type=password>",
        "<input type=email>",
        "<input readonly>",
        "<input autocomplete=one-time-code>",
        "<input type=number>",
        "<input value=filled>",
        "<textarea>draft</textarea>",
        "<input maxlength=0>",
        "<input autocomplete=cc-number>",
    ] {
        let mut a = editor(markup, true);
        key(&mut a, "C-M-y");
        assert!(!describe(&mut a).contains("Draft requested"), "{markup}");
    }
    let mut a = editor("<input>", false);
    key(&mut a, "C-M-y");
    assert!(!describe(&mut a).contains("Draft requested"));
    let mut a = editor("<input>", true);
    a.toggle_private();
    typed(&mut a, "example.org/edit");
    key(&mut a, "Tab");
    key(&mut a, "C-M-y");
    assert!(describe(&mut a).is_empty());
}

#[test]
fn a_draft_does_not_survive_escape_tab_switch_or_an_edit() {
    for cancel in ["Escape", "Tab", "Return", "x", "C-t"] {
        let mut a = editor("<form><input type=search maxlength=4><input></form>", true);
        key(&mut a, "C-M-y");
        let frame = describe(&mut a);
        assert!(frame.contains("4 bytes"), "{frame}");
        assert!(act(&mut a, "draft abcde").contains("unavailable"));
        assert!(act(&mut a, "draft abcd").contains("review"));
        assert!(describe(&mut a).is_empty());
        key(&mut a, cancel);
        if cancel == "C-t" {
            key(&mut a, "C-1");
            relaid(&mut a);
        }
        key(&mut a, "C-M-i");
        assert!(a.loading.is_none() && a.current.pending.is_none());
        assert!(!a.status_text().contains("abcd"), "{cancel}");
        assert!(
            !a.current
                .field
                .as_ref()
                .is_some_and(|f| f.entry.text().contains("abcd")),
            "{cancel}"
        );
    }
}

#[test]
fn the_control_socket_cannot_invite_or_accept_a_draft() {
    fn drive(a: &mut App, key: &str) {
        let reply = td_ui::driven::request(
            &mut crate::app::control::Remote::new(a),
            format!("1\t1\tkey\t{key}").as_bytes(),
        );
        assert!(reply.contains("\tok\t"), "{reply}");
    }
    let mut a = editor("<input>", true);
    drive(&mut a, "432d4d2d79"); // C-M-y
    assert!(describe(&mut a).is_empty());
    key(&mut a, "C-M-y");
    assert!(act(&mut a, "draft answer").contains("review"));
    for _ in 0..2 {
        drive(&mut a, "432d4d2d69"); // C-M-i
        assert!(a.current.field.as_ref().unwrap().entry.text().is_empty());
        assert!(describe(&mut a).is_empty());
    }
    key(&mut a, "C-M-i");
    assert_eq!(a.current.field.as_ref().unwrap().entry.text(), "answer");
}

#[test]
fn a_return_dismissing_a_draft_never_submits_on_repeat() {
    let mut a = editor("<form><input name=q></form>", true);
    key(&mut a, "C-M-y");
    assert!(act(&mut a, "draft answer").contains("review"));
    assert!(describe(&mut a).is_empty());
    key(&mut a, "Return");
    assert!(a.loading.is_none());
    for _ in 0..2 {
        a.input(
            Input::Key {
                chord: "Return",
                repeat: true,
            },
            &mut Board::default(),
        );
        assert!(a.loading.is_none());
    }
    key(&mut a, "Return");
    assert!(a.loading.is_some());
}

#[test]
fn draft_shortcuts_leave_a_waiting_confirmation_unsent() {
    for chord in ["C-M-y", "C-M-i"] {
        let mut a = editor("<form><input name=p type=password></form>", false);
        key(&mut a, "x");
        key(&mut a, "Return");
        assert!(a.prompted());
        key(&mut a, chord);
        assert!(a.current.pending.is_none());
        assert_eq!(a.status_text(), "the form is not sent");
    }
}

#[test]
fn a_text_area_draft_is_not_a_return_key() {
    let mut a = editor("<textarea></textarea>", true);
    key(&mut a, "C-M-y");
    assert!(act(&mut a, "draft one line").contains("review"));
    assert!(describe(&mut a).is_empty());
    key(&mut a, "C-M-i");
    assert_eq!(a.current.field.as_ref().unwrap().entry.text(), "one line");
}

fn article() -> App {
    let mut app = app(site().page(
        "https://example.org/story",
        "text/html",
        "<p>First line. Here are the <a href='/a'>examples</a> and <a href='/b'>manuals</a>.</p>
     <p><input type=password value=secret><input value=personal><textarea>unshared</textarea></p>
     <p style='visibility:hidden'>invisible</p><p style='color:white;background:white'>disguised</p>
     <div style='height:4000px'></div><p>offscreen</p>",
    ));
    typed(&mut app, "example.org/story");
    app
}

#[test]
fn browser_descriptions_follow_painted_prose_without_field_values_or_offscreen_text() {
    let mut app = article();
    let frame = describe(&mut app);
    for seen in ["First line.", "[1] examples", "[2] manuals"] {
        assert!(frame.contains(seen), "{seen}: {frame}");
    }
    for hidden in [
        "secret",
        "personal",
        "unshared",
        "invisible",
        "disguised",
        "offscreen",
        "example.org/story",
    ] {
        assert!(!frame.contains(hidden), "{hidden}: {frame}");
    }
    assert!(act(&mut app, "find manuals").contains("Matches: 1"));
    assert_eq!(app.focus, Focus::Find);
    assert_eq!(app.selected_text().unwrap().unwrap(), "manuals");
    assert!(act(&mut app, "follow 2").contains("Navigation"));
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/b");
}

#[test]
fn browser_background_links_use_the_original_pane_and_switch_only_visible_tabs() {
    let mut app = article();
    for invalid in [
        "background 1,1",
        "background 1,4",
        "background 1,2,3,4,5",
        "tab 2",
        "submit 1",
    ] {
        assert!(act(&mut app, invalid).contains("unavailable"));
        assert_eq!(app.tabs.len(), 1);
    }
    assert!(act(&mut app, "background 1,2").contains("Opened 2"));
    assert_eq!(app.tabs.len(), 3);
    relaid(&mut app);
    assert!(describe(&mut app).contains("Tab 3"));
    assert!(act(&mut app, "tab 3").contains("selected"));
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/b");
}

#[test]
fn covered_changed_and_private_browser_views_never_authorize_commands() {
    let mut app = article();
    describe(&mut app);
    describe(&mut app);
    assert!(send(&mut app, "\u{e000}1 follow 1").contains("Read"));
    key(&mut app, "F10");
    assert!(describe(&mut app).is_empty());
    assert!(send(&mut app, "\u{e000}2 follow 1").contains("Read"));
    key(&mut app, "Escape");
    app.toggle_private();
    typed(&mut app, "example.org/story");
    assert!(app.private);
    assert!(describe(&mut app).is_empty());
    assert!(send(&mut app, "\u{e000}2 follow 1").contains("Read"));
    assert!(app.loading.is_none());
}

#[test]
fn a_higher_painted_layer_excludes_the_link_it_covers() {
    let mut app=app(site().page("https://example.org/over","text/html",
    "<div style='position:relative;height:60px'><a href=/a>covered</a><div style='position:absolute;inset:0;z-index:1;background:red'>on top</div></div>"));
    typed(&mut app, "example.org/over");
    let frame = describe(&mut app);
    assert!(frame.contains("on top"), "{frame}");
    assert!(!frame.contains("covered"), "{frame}");
    assert!(act(&mut app, "follow 1").contains("unavailable"));
}

#[test]
fn a_pointer_transparent_cover_still_conceals_link_text() {
    let mut app=app(site().page("https://example.org/over","text/html",
    "<div style='position:relative;height:60px'><a href=/a>covered</a><div style='position:absolute;inset:0;z-index:1;background:red;pointer-events:none'>on top</div></div>"));
    typed(&mut app, "example.org/over");
    let frame = describe(&mut app);
    assert!(!frame.contains("covered"), "{frame}");
    assert!(act(&mut app, "follow 1").contains("unavailable"));
}

#[test]
fn following_a_blank_target_keeps_the_original_tab() {
    let mut app = app(site().page(
        "https://example.org/story",
        "text/html",
        "<a href='/a' target='_blank'>chapter</a>",
    ));
    typed(&mut app, "example.org/story");
    assert!(act(&mut app, "follow 1").contains("Navigation"));
    settle(&mut app);
    assert_eq!(app.tabs.len(), 2);
    key(&mut app, "C-1");
    assert_eq!(app.address.text(), "https://example.org/story");
}

#[test]
fn the_status_row_can_hide_the_entire_tab_strip() {
    let mut app = article();
    assert!(act(&mut app, "background 1").contains("Opened 1"));
    app.surface = Surface::new(600, 48, Scale::default()).unwrap();
    relaid(&mut app);
    assert!(!describe(&mut app).contains("Tab 2"));
    assert!(act(&mut app, "tab 2").contains("unavailable"));
    assert_eq!(app.tabs.active(), 0);
}

#[test]
fn the_tab_switcher_and_browser_panels_block_window_actions() {
    let mut a = article();
    for chord in ["C-S-a", "C-i", "C-j"] {
        let frame = describe(&mut a);
        let view = frame
            .lines()
            .next()
            .unwrap()
            .strip_prefix("Web view ")
            .unwrap();
        key(&mut a, chord);
        assert!(send(&mut a, &format!("\u{e000}{view} follow 1")).contains("Read"));
        assert!(describe(&mut a).is_empty(), "{chord}");
        assert!(a.loading.is_none());
        key(&mut a, "Escape");
    }
}

#[test]
fn the_agent_reads_links_at_the_zoom_used_by_startup_scripts() {
    let mut a=app(site().page("https://example.org/width","text/html",
        "<p id=t></p><a href='/a'>Example</a><script>document.getElementById('t').textContent='width '+document.body.clientWidth</script>"));
    a.script = true;
    typed(&mut a, "example.org/width");
    key(&mut a, "C-+");
    relaid(&mut a);
    key(&mut a, "C-r");
    key(&mut a, "C-+");
    settle(&mut a);
    relaid(&mut a);
    assert_eq!(a.zoom_level().percent(), 110);
    let frame = describe(&mut a);
    assert!(
        frame.contains(&format!("width {}", a.want().width)),
        "{frame}"
    );
    assert!(frame.contains("[1] Example"), "{frame}");
    let _ = act(&mut a, "follow 1");
    settle(&mut a);
    assert_eq!(a.address.text(), "https://example.org/a");
}

#[test]
fn reported_tab_titles_only_include_cells_visible_beside_icons() {
    for scale in [1, 2] {
        let table = Arc::new(
            site()
                .page(
                    "https://example.org/report",
                    "text/html",
                    "<link rel=icon href=/i.png><title>abcdefghijklSECRET</title><p>report",
                )
                .reply(
                    "https://example.org/i.png",
                    200,
                    &[("content-type", "image/png")],
                    &png(32, 32, [50, 60, 70]),
                ),
        );
        let mut a = app_at(table, scale);
        typed(&mut a, "example.org/report");
        pictured(&mut a);
        a.tabs.toggle_pin();
        key(&mut a, "C-t");
        typed(&mut a, "example.org/b");
        assert!(a.tab_icon(0).is_some());
        let frame = describe(&mut a);
        assert!(frame.lines().any(|l| l == "Tab 1 *abcdefghijkl"), "{frame}");
        assert!(!frame.contains("SECRET"));
    }
}

#[test]
fn anchor_links_keep_their_authority_in_desktop_actions() {
    for action in ["follow 1", "background 1"] {
        let (mut a, table) = scripts::script_link(
            "<a href=/b>go</a><script>document.querySelector('a').rel='noopener'</script>",
        );
        let _ = act(&mut a, action);
        if action.starts_with("background") {
            key(&mut a, "C-Tab");
        }
        settle(&mut a);
        scripts::assert_script_link(&table);
    }
}

#[test]
fn anchor_links_changing_target_invalidate_the_desktop_action() {
    let (mut a, _) = scripts::script_link(
        "<a href=/b>go</a><script>
         const link=document.querySelector('a');
         link.onclick=e=>{e.preventDefault();link.target='_blank'};
         </script>",
    );
    let before = a.current.laid().unwrap().try_clone().unwrap();
    assert!(describe(&mut a).contains("[1] go"));
    a.click_at(point(&a, 0, 1), 5000);
    wait(&mut a, |app| app.current.task.is_none());
    assert!(a.desktop.links_changed(before.tree(), laid(&a).tree()));
}
