//! What the address row and the other places that name a site show,
//! whatever a page does with its address or how long it takes to answer.
use super::*;

const EVIL: &str = "https://evil.example/";
const BANK: &str = "https://www.bank.example/";
const LONG: &str = "https://www.bank.example.login.session.identity.evil.example/";

/// The text painted on the row at `y`, a column at a time, from `left` to
/// `right`.
fn painted(app: &mut App, y: i64, left: i64, right: i64) -> String {
    let cell = app.scale() * CELL_WIDTH as i64;
    let height = app.scale() * ROW as i64;
    let mut row: Vec<(i64, char)> = Vec::new();
    for draw in framed(app) {
        if let Primitive::Glyph {
            x, y: at, scalar, ..
        } = draw.primitive
        {
            if (y..y + height).contains(&at) && x >= left && x + cell <= right {
                row.retain(|(column, _)| *column != x);
                row.push((x, scalar));
            }
        }
    }
    row.sort_unstable();
    let mut text = String::new();
    let mut last = None;
    for (x, scalar) in row {
        let gap = last.map_or(0, |last| (x - last) / cell - 1);
        text.extend(std::iter::repeat_n(' ', gap.max(0) as usize));
        text.push(scalar);
        last = Some(x);
    }
    text.trim_end().to_string()
}

/// The address row as a person sees it.
fn row(app: &mut App) -> String {
    let rect = app.address_rect();
    painted(app, rect.y, rect.x, rect.x + i64::from(rect.width))
}

fn status(app: &mut App) -> String {
    let y = app.status().rect().y;
    painted(app, y, 0, app.surface.width as i64)
}

fn narrow(app: &mut App, width: usize) {
    app.surface = surface(width);
}

fn markup(url: &str, body: &str) -> Table {
    site().page(url, "text/html", body)
}

fn shown(url: &str, width: usize) -> App {
    let mut app = app(markup(
        url.split('#').next().unwrap(),
        "<title>Bank</title>",
    ));
    narrow(&mut app, width);
    app.open(url);
    settle(&mut app);
    app
}

fn click(app: &mut App, id: &str) {
    let at = on_control(app, by_id(app, id));
    app.mouse(PointerPhase::Press, at, false);
    app.mouse(PointerPhase::Release, at, false);
}

#[test]
fn a_long_path_or_fragment_never_hides_the_site() {
    for width in [640, 480, 400, 300] {
        for tail in 0..24 {
            let pad = "a".repeat(tail);
            for url in [
                format!("{EVIL}{pad}/https://www.bank.example/login"),
                format!("{EVIL}#{}https://www.bank.example/login", " ".repeat(tail)),
                format!("{EVIL}?{pad}=https://www.bank.example/login/of/the/person"),
            ] {
                let mut app = shown(&url, width);
                let row = row(&mut app);
                assert!(row.starts_with("https://evil.example"), "{width}: {row}");
                assert_eq!(app.address.text(), url);
                if app.address_rect().width / 8 - 2 < url.len() as u32 {
                    assert!(row.ends_with('…'), "{width}: {row}");
                }
            }
        }
    }
}

#[test]
fn a_long_host_is_cut_from_the_subdomain_side() {
    for (width, expected) in [
        (
            1000,
            "https://www.bank.example.login.session.identity.evil.example/",
        ),
        (640, "https://…session.identity.evil.example…"),
        (480, "https://…identity.evil.example…"),
        (300, "https://…evil.example…"),
        // Nine cells: the site's own name is cut, inside, and marked.
        (176, "evil…mple"),
    ] {
        let mut app = shown(LONG, width);
        let row = row(&mut app);
        assert_eq!(row, expected, "{width}");
        // The same page seen through another width.
        narrow(&mut app, 1000);
        assert_eq!(self::row(&mut app), LONG);
    }
    let mut app = shown(
        "https://www.xn--bnk-ela.example.sign-in.accounts.evil.example/",
        640,
    );
    assert_eq!(row(&mut app), "https://…sign-in.accounts.evil.example…");
}

#[test]
fn the_toolbar_gives_its_labels_up_before_the_sites_name() {
    let site = "https://www.a-longer-name.example/";
    let mut app = shown(site, 480);
    assert_eq!(row(&mut app), site);
    assert_eq!(app.address_rect().x, 88);
    let mut app = shown("https://example.org/a", 480);
    assert_eq!(row(&mut app), "https://example.org…");
    assert_eq!(app.address_rect().x, 208);
}

#[test]
fn an_internationalised_name_is_shown_as_it_is_looked_up() {
    let mut app = shown("https://www.xn--bnk-ela.example/", 640);
    assert_eq!(row(&mut app), "https://www.xn--bnk-ela.example/");
    // A name outside ASCII and one behind a user's name are refused, and
    // the page shown stays named.
    for link in [
        "https://bänk.example/",
        "https://www.bank.example@evil.example/",
    ] {
        let mut app = super::app(markup(
            EVIL,
            &format!("<a id=go href='{link}'>Go to the bank</a>"),
        ));
        app.open(EVIL);
        settle(&mut app);
        app.click_at(point(&app, 0, 1), 10);
        assert!(app.loading.is_none());
        assert_eq!(row(&mut app), EVIL);
    }
}

#[test]
fn a_link_that_stalls_leaves_the_page_shown_named() {
    let body = "<title>Bank</title><p><a href='https://www.bank.example/'>Sign in</a></p>\
                <form action=/in><input name=q id=q></form>";
    let (gate, release) = gate(markup(EVIL, body).page(BANK, "text/html", "real"), &[BANK]);
    let mut app = app_over(gate.clone());
    app.open(EVIL);
    settle(&mut app);
    app.click_at(point(&app, 0, 1), 10);
    wait(&mut app, |_| out(&gate) == 2);
    assert!(app.loading.is_some());
    assert_eq!(row(&mut app), EVIL);
    assert_eq!(app.status_text(), format!("loading {BANK}"));
    // Its field still types, under its own name.
    click(&mut app, "q");
    key(&mut app, "s");
    assert_eq!(row(&mut app), EVIL);
    // So does an edit begun and left meanwhile.
    key(&mut app, "C-l");
    assert_eq!(row(&mut app), EVIL);
    key(&mut app, "x");
    key(&mut app, "Escape");
    assert_eq!(row(&mut app), EVIL);
    release.send(()).unwrap();
    settle(&mut app);
    assert_eq!(row(&mut app), BANK);
    assert_eq!(page_text(&app), "real");
    idle(&app);
}

#[test]
fn a_link_from_another_program_leaves_the_page_shown_named() {
    let (gate, release) = gate(
        markup(EVIL, "evil").page(BANK, "text/html", "real"),
        &[BANK],
    );
    let mut app = app_over(gate);
    app.open(EVIL);
    settle(&mut app);
    app.go_by(BANK, crate::app::Chooser::Elsewhere);
    assert_eq!(row(&mut app), EVIL);
    release.send(()).unwrap();
    settle(&mut app);
    assert_eq!(row(&mut app), BANK);
}

#[test]
fn a_form_that_stalls_leaves_the_page_shown_named() {
    for method in ["get", "post"] {
        let body = format!(
            "<form method={method} action='{BANK}in'><input name=q id=q>\
             <input type=submit id=go></form>"
        );
        let to = match method {
            "get" => format!("{BANK}in?q="),
            _ => format!("{BANK}in"),
        };
        let held = [to.as_str()];
        let (gate, release) = gate(markup(EVIL, &body), &held);
        let mut app = app_over(gate.clone());
        app.open(EVIL);
        settle(&mut app);
        click(&mut app, "go");
        assert!(app.loading.is_some(), "{method}");
        assert_eq!(row(&mut app), EVIL, "{method}");
        // Enter in the field sends it too.
        key(&mut app, "Escape");
        assert!(app.loading.is_none());
        click(&mut app, "q");
        key(&mut app, "Return");
        assert!(app.loading.is_some(), "{method}");
        assert_eq!(row(&mut app), EVIL, "{method}");
        key(&mut app, "Escape");
        drop(release);
        idle(&app);
    }
}

#[test]
fn a_form_a_script_sends_leaves_the_page_named_by_its_own_address() {
    let body = "<form action=/bank><button id=go type=button>Sign in</button></form><script>
        history.pushState(null,'','/pushed/https://www.bank.example/');
        document.getElementById('go').onclick=()=>
            document.querySelector('form').requestSubmit();
        </script>";
    let sent = "https://evil.example/bank?";
    let (gate, release) = gate(markup(EVIL, body), &[sent]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(EVIL);
    settle(&mut app);
    relaid(&mut app);
    let pushed = "https://evil.example/pushed/https://www.bank.example/";
    assert_eq!(row(&mut app), pushed);
    let go = on_control(&app, by_id(&app, "go"));
    app.click_at(go, 5000);
    wait(&mut app, |app| app.loading.is_some());
    assert_eq!(app.loading.as_ref().unwrap().url.text(), sent);
    assert_eq!(row(&mut app), pushed);
    key(&mut app, "Escape");
    drop(release);
    idle(&app);
}

#[test]
fn a_new_tab_names_what_it_loads_until_a_page_is_shown() {
    let next = "https://www.bank.example/moved";
    let body = "<a target=_blank href='https://www.bank.example/'>Sign in</a>";
    let table = markup(EVIL, body)
        .redirect(BANK, next)
        .page(next, "text/html", "real");
    let (gate, release) = gate(table, &[BANK]);
    let mut app = app_over(gate.clone());
    app.open(EVIL);
    settle(&mut app);
    app.click_at(point(&app, 0, 1), 10);
    wait(&mut app, |_| out(&gate) == 2);
    assert_eq!(app.tabs.len(), 2);
    assert!(matches!(app.current.doc.body, Body::Blank));
    assert_eq!(row(&mut app), BANK);
    // The tab it came from is named as itself.
    key(&mut app, "C-1");
    assert_eq!(row(&mut app), EVIL);
    key(&mut app, "C-2");
    assert_eq!(row(&mut app), BANK);
    drop(release);
    settle(&mut app);
    assert_eq!(row(&mut app), next);
    idle(&app);
}

#[test]
fn a_redirect_is_named_where_it_ended() {
    let (gate, release) = gate(
        markup(EVIL, "<a href='https://www.bank.example/'>Sign in</a>")
            .redirect(BANK, "https://evil.example/end")
            .page("https://evil.example/end", "text/html", "end"),
        &["https://evil.example/end"],
    );
    let mut app = app_over(gate.clone());
    app.open(EVIL);
    settle(&mut app);
    app.click_at(point(&app, 0, 1), 10);
    wait(&mut app, |_| out(&gate) == 3);
    assert_eq!(row(&mut app), EVIL);
    release.send(()).unwrap();
    settle(&mut app);
    assert_eq!(row(&mut app), "https://evil.example/end");
}

#[test]
fn a_page_used_while_a_chosen_address_loads_is_named_again() {
    let body = "<p>words</p><input id=q>";
    let page = |url: &str| markup(url, body).page(BANK, "text/html", "real");
    let types: [fn(&mut App); 5] = [
        |app| {
            let (x, y) = point(app, 0, 1);
            app.input(Input::Context { x, y }, &mut Board::default());
        },
        |app| click(app, "q"),
        |app| key(app, "s"),
        |app| app.click_at(point(app, 0, 1), 10),
        |app| {
            app.input(Input::Paste("secret"), &mut Board::default());
        },
    ];
    for (n, act) in types.into_iter().enumerate() {
        let (gate, release) = gate(page(EVIL), &[BANK]);
        let mut app = app_over(gate.clone());
        app.open(EVIL);
        settle(&mut app);
        click(&mut app, "q");
        type_address(&mut app, "www.bank.example");
        wait(&mut app, |_| out(&gate) == 2);
        assert_eq!(row(&mut app), BANK, "{n}");
        act(&mut app);
        assert!(app.loading.is_some(), "{n}");
        assert_eq!(row(&mut app), EVIL, "{n}");
        drop(release);
        settle(&mut app);
        assert_eq!(row(&mut app), BANK, "{n}");
    }
}

#[test]
fn back_and_forward_name_their_target_and_the_page_that_arrived() {
    let long = format!("{EVIL}{}/https://www.bank.example/", "a".repeat(60));
    let (gate, release) = gate(
        markup(&long, "evil").page(BANK, "text/html", "real"),
        &[BANK],
    );
    let mut app = app_over(gate.clone());
    narrow(&mut app, 640);
    app.open(BANK);
    release.send(()).unwrap();
    settle(&mut app);
    app.open(&long);
    settle(&mut app);
    let evil = row(&mut app);
    assert!(evil.starts_with(EVIL) && evil.ends_with('…'), "{evil}");
    key(&mut app, "M-Left");
    assert!(app.loading.is_some());
    assert_eq!(row(&mut app), BANK);
    // Stopped, the page still shown is named.
    key(&mut app, "Escape");
    assert_eq!(row(&mut app), evil);
    key(&mut app, "M-Left");
    drop(release);
    settle(&mut app);
    assert_eq!(row(&mut app), BANK);
    key(&mut app, "M-Right");
    settle(&mut app);
    assert_eq!(row(&mut app), evil);
}

#[test]
fn every_way_out_of_an_edit_names_the_page_again() {
    let url = format!("{EVIL}{}/https://www.bank.example/", "a".repeat(60));
    let mut app = shown(&url, 640);
    let rest = row(&mut app);
    assert!(rest.starts_with(EVIL), "{rest}");
    let edits: [fn(&mut App); 5] = [
        |app| key(app, "C-l"),
        |app| {
            key(app, "C-l");
            for c in "www.bank.example/login".chars() {
                key(app, &c.to_string());
            }
        },
        |app| {
            key(app, "C-l");
            app.input(
                Input::Paste("https://www.bank.example/"),
                &mut Board::default(),
            );
        },
        |app| {
            key(app, "C-l");
            key(app, "End");
            key(app, "S-Left");
        },
        |app| key(app, "C-k"),
    ];
    let leaves: [fn(&mut App); 4] = [
        |app| key(app, "Escape"),
        |app| key(app, "Tab"),
        |app| {
            let page = app.page_rect();
            app.click_at((page.x + 300, page.y + 200), 10);
        },
        |app| {
            key(app, "C-f");
            key(app, "Escape");
        },
    ];
    for (n, edit) in edits.into_iter().enumerate() {
        for (m, leave) in leaves.into_iter().enumerate() {
            edit(&mut app);
            assert_eq!(app.focus, Focus::Address, "{n} {m}");
            leave(&mut app);
            assert_eq!(app.focus, Focus::Page, "{n} {m}");
            assert_eq!(row(&mut app), rest, "{n} {m}");
            assert_eq!(app.address.text(), url, "{n} {m}");
        }
    }
}

#[test]
fn selecting_the_address_keeps_its_site_in_view_and_editing_still_works() {
    let url = format!("{EVIL}{}/https://www.bank.example/", "a".repeat(60));
    let mut app = shown(&url, 640);
    let rest = row(&mut app);
    key(&mut app, "C-l");
    assert_eq!(row(&mut app), rest);
    assert_eq!(copied(&mut app), [url.as_str()]);
    // The end is reached as in any field, and Ctrl+L comes back.
    key(&mut app, "End");
    assert!(row(&mut app).ends_with("https://www.bank.example/"));
    key(&mut app, "C-l");
    assert_eq!(row(&mut app), rest);
    // A click selects all, a second puts the caret where it points.
    key(&mut app, "Escape");
    let rect = app.address_rect();
    let at = (rect.x + 8 * 13 + 1, rect.y + 12);
    app.click_at(at, 10);
    assert_eq!(row(&mut app), rest);
    app.click_at(at, 5000);
    assert_eq!(app.address.selection(), None);
    assert_eq!(app.address.caret(), 12);
    key(&mut app, "x");
    assert_eq!(app.address.text(), url.replacen("evil", "evilx", 1));
}

#[test]
fn a_click_in_a_cut_host_lands_on_the_character_painted_there() {
    let label = "https://www.bank.example.very-long-label-here.evil.example/";
    for (url, width, painted) in [
        (LONG, 640, "https://…session.identity.evil.example…"),
        (label, 480, "https://…evil.example…"),
        (label, 176, "evil…mple"),
    ] {
        for cell in 0..painted.chars().count() {
            let mut app = shown(url, width);
            assert_eq!(row(&mut app), painted);
            let rect = app.address_rect();
            let at = (rect.x + 8 * (cell as i64 + 1) + 1, rect.y + 12);
            app.click_at(at, 10);
            app.click_at(at, 5000);
            assert_eq!(app.address.selection(), None, "{url} at {cell}");
            let wanted = painted.chars().nth(cell).unwrap();
            let landed = url.chars().nth(app.address.caret());
            if wanted != '…' {
                assert_eq!(landed, Some(wanted), "{url} at {cell}");
            }
        }
    }
}

#[test]
fn a_press_not_yet_released_keeps_the_site_in_view() {
    let url = format!("{EVIL}{}/https://www.bank.example/", "a".repeat(60));
    let mut app = shown(&url, 640);
    let rest = row(&mut app);
    let rect = app.address_rect();
    let at = (rect.x + 8 * 30, rect.y + 12);
    app.mouse(PointerPhase::Press, at, false);
    assert_eq!(row(&mut app), rest);
    app.mouse(PointerPhase::Release, at, false);
    assert_eq!(row(&mut app), rest);
    assert_eq!(copied(&mut app), [url.as_str()]);
}

#[test]
fn a_page_arriving_while_the_row_is_focused_shows_its_site() {
    let long = format!("{EVIL}{}/https://www.bank.example/", "a".repeat(60));
    let body = format!("<a href='{long}'>next</a>");
    let table = markup(BANK, &body).page(&long, "text/html", "evil");
    let (gate, release) = gate(table, &[&long]);
    let mut app = app_over(gate);
    narrow(&mut app, 640);
    app.open(BANK);
    settle(&mut app);
    app.click_at(point(&app, 0, 1), 10);
    key(&mut app, "C-l");
    assert_eq!(row(&mut app), BANK);
    release.send(()).unwrap();
    settle(&mut app);
    assert_eq!(app.focus, Focus::Address);
    let shown = row(&mut app);
    assert!(shown.starts_with(EVIL) && shown.ends_with('…'), "{shown}");
    assert_eq!(copied(&mut app), [long.as_str()]);
}

#[test]
fn removing_a_bookmark_shows_its_site_then_its_whole_address() {
    let dir = td_fs::TempDir::new("td-web-remove-site").unwrap();
    let table = markup(LONG, "<title>Your bank</title>");
    let mut app = app_with_profile(Arc::new(table), &dir);
    narrow(&mut app, 400);
    typed(&mut app, LONG);
    key(&mut app, "C-d");
    key(&mut app, "C-M-b");
    key(&mut app, "C-Delete");
    let line = status(&mut app);
    assert!(line.starts_with("https://…"), "{line}");
    assert!(line.ends_with("evil.example…"), "{line}");
    key(&mut app, "Right");
    let start = status(&mut app);
    assert!(start.starts_with("https://www.bank.example."), "{start}");
    key(&mut app, "End");
    assert!(status(&mut app).ends_with("evil.example/"));
}

#[test]
fn a_suggestion_stepped_to_shows_its_site() {
    let dir = td_fs::TempDir::new("td-web-naming").unwrap();
    let url = format!("{EVIL}{}/https://www.bank.example/", "a".repeat(60));
    let mut app = app_with_profile(Arc::new(markup(&url, "<title></title>evil")), &dir);
    narrow(&mut app, 640);
    typed(&mut app, &url);
    key(&mut app, "C-l");
    for c in "evil".chars() {
        key(&mut app, &c.to_string());
    }
    assert!(status(&mut app).starts_with("Down: https://evil.example/"));
    key(&mut app, "Down");
    let stepped = row(&mut app);
    assert!(
        stepped.starts_with(EVIL) && stepped.ends_with('…'),
        "{stepped}"
    );
    // Typed on from there, it is edited at its end.
    key(&mut app, "x");
    assert_eq!(app.address.text(), format!("{url}x"));
    assert!(row(&mut app).ends_with("bank.example/x"));
}

#[test]
fn a_long_host_keeps_its_end_in_the_status_row() {
    let site = "https://www.bank.example.login.session.identity.accounts.evil.example/path";
    let body = format!("<p><a href='{site}'>Go to the bank</a></p>");
    let (gate, release) = gate(markup(EVIL, &body), &[site]);
    let mut app = app_over(gate);
    app.open(EVIL);
    settle(&mut app);
    narrow(&mut app, 480);
    app.pointer = Some(point(&app, 0, 1));
    app.refresh_hover();
    let link = status(&mut app);
    assert_eq!(
        link,
        "https://…login.session.identity.accounts.evil.example…"
    );
    app.click_at(point(&app, 0, 1), 10);
    let loading = status(&mut app);
    assert_eq!(
        loading,
        "loading https://…session.identity.accounts.evil.example…"
    );
    // The driven seam has the line whole.
    let whole = app.try_status_text(&app.window_budget, usize::MAX);
    assert_eq!(whole.unwrap(), format!("loading {site}"));
    drop(release);
    settle(&mut app);
    key(&mut app, "C-S-b");
    assert!(
        status(&mut app).starts_with("blocking off for …session.identity.accounts.evil.example")
    );
    settle(&mut app);
}

#[test]
fn a_tab_never_shown_and_one_with_no_title_keep_their_site() {
    let table = markup(EVIL, "<title>Evil</title>").page(LONG, "text/html", "no title");
    let mut app = app(table);
    app.open(EVIL);
    settle(&mut app);
    app.open_tab(
        td_url::address(LONG).unwrap(),
        false,
        crate::app::Chooser::Page,
    );
    let strip = |app: &mut App| {
        let rect = app.strip().unwrap().tab(1).unwrap();
        painted(app, rect.y, rect.x, rect.x + i64::from(rect.width) - 24)
    };
    assert_eq!(strip(&mut app), "…evil.example…");
    // Shown with no title, and parked again.
    key(&mut app, "C-2");
    settle(&mut app);
    assert_eq!(strip(&mut app), "…evil.example…");
    key(&mut app, "C-1");
    assert_eq!(strip(&mut app), "…evil.example…");
    idle(&app);
}

#[test]
fn search_rows_always_show_the_site() {
    let dir = td_fs::TempDir::new("td-web-search-site").unwrap();
    let url = format!("{LONG}{}", "a".repeat(200));
    let table = markup(&url, "<title>Your bank</title>");
    let mut app = app_with_profile(Arc::new(table), &dir);
    narrow(&mut app, 640);
    typed(&mut app, &url);
    for open in ["C-S-a", "C-M-h"] {
        key(&mut app, open);
        assert!(app.switcher.is_some(), "{open}");
        let y = app.status().rect().y - app.scale() * ROW as i64;
        let row = painted(&mut app, y, 0, 640);
        assert!(row.contains("Your bank"), "{open}: {row}");
        assert!(
            row.trim_end_matches('…').ends_with("evil.example") && row.contains('…'),
            "{open}: {row}"
        );
        key(&mut app, "Escape");
    }
}

#[test]
fn a_save_keeps_the_site_in_its_message_and_in_the_list() {
    let far = "https://www.bank.example.login.session.identity.accounts.evil.example/a.zip";
    for (url, width, bytes, kept) in [
        (LONG, 480, 3, "login.session.identity.evil.example…"),
        // The list of downloads stays narrower than a wide window.
        (
            far,
            1000,
            1 << 20,
            "login.session.identity.accounts.evil.example…",
        ),
    ] {
        let temp = home();
        let body = vec![b'z'; bytes];
        let table = site().reply(url, 200, &[("content-type", "application/zip")], &body);
        let mut app = super::app(table);
        app.home = Some(temp.to_path_buf());
        app.open(url);
        settle(&mut app);
        narrow(&mut app, width);
        key(&mut app, "C-s");
        save_done(&mut app);
        let line = status(&mut app);
        assert!(line.starts_with("saved ") && line.contains(kept), "{line}");
        // And in the list of downloads over the page.
        key(&mut app, "C-j");
        let height = app.status().rect().y;
        let rows: Vec<String> = (0..height)
            .step_by(ROW)
            .map(|y| painted(&mut app, y, 0, width as i64))
            .collect();
        let listed = |row: &String| row.contains("saved ") && row.contains(kept);
        assert!(rows.iter().any(listed), "{rows:#?}");
        key(&mut app, "Escape");
        idle(&app);
    }
}

#[test]
fn an_edit_goes_when_a_list_over_the_page_takes_the_focus() {
    let dir = td_fs::TempDir::new("td-web-list-focus").unwrap();
    let table = markup(EVIL, "<title>Evil</title>");
    let mut app = app_with_profile(Arc::new(table), &dir);
    typed(&mut app, EVIL);
    key(&mut app, "C-d");
    key(&mut app, "C-l");
    app.input(Input::Paste("www.bank.example"), &mut Board::default());
    assert_eq!(app.address.text(), "www.bank.example");
    key(&mut app, "C-M-b");
    key(&mut app, "C-S-d");
    assert_eq!(app.focus, Focus::Folder);
    // Before anything is painted or polled.
    assert_eq!(app.address.text(), EVIL);
}
