use super::*;

#[test]
fn held_addresses_background_tab_keeps_the_full_normalized_buffer() {
    let start = "https://example.org/start";
    let path = "a/../".repeat(12000);
    let mut app = app(Table::default()
        .page(
            start,
            "text/html",
            &format!("<a href='/{path}#part'>go</a>"),
        )
        .page("https://example.org/", "text/html", "<p>done</p>"));
    app.open(start);
    settle(&mut app);
    app.follow_link(0, true);
    let parked = app.tabs.iter().flatten().next().unwrap();
    let here = parked.here.as_ref().unwrap();
    assert_eq!(here.url.path_and_query(), "/");
    let bytes = here.url.retained_bytes() + here.fragment.as_ref().unwrap().capacity();
    assert!(bytes >= path.len());
    let paid = parked._held.bytes();
    let budget = &app.window_budget;
    let pressure = budget
        .charge(budget.limit() - budget.used() - (16 << 10))
        .unwrap();
    app.show_tab(1);
    drop(pressure);
    assert_eq!(paid, bytes);
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/#part");
}

#[test]
fn held_addresses_confirmation_pays_until_cancelled() {
    for method in ["get", "post"] {
        let fragment = "f".repeat(16000);
        let html = format!("<form method={method} action='/send#{fragment}'><input type=password name=p><input type=submit></form>");
        let mut app = app(Table::default().page("http://example.org/login", "text/html", &html));
        typed(&mut app, "http://example.org/login");
        key(&mut app, "Tab");
        key(&mut app, "p");
        key(&mut app, "Return");
        assert!(app.prompted(), "{}", app.status_text());
        let pending = app.current.pending.take().unwrap();
        let before = app.renderer.budget().used();
        drop(pending);
        let released = before.saturating_sub(app.renderer.budget().used());
        assert!(released >= fragment.len(), "{method} released {released}");
    }
}

#[test]
fn held_addresses_inherited_fragment_stays_paid_in_the_mailbox() {
    let fragment = "f".repeat(16000);
    for path in ["ok", "absent"] {
        let mut app = app(Table::default().page("https://example.org/ok", "text/plain", "ok"));
        app.open(&format!("https://example.org/{path}#{fragment}"));
        idle(&app);
        let answer = app.loading.as_ref().unwrap().answer.as_ref().unwrap();
        let (doc, named, room) = answer.try_recv().unwrap().unwrap();
        assert_eq!(named.as_deref(), Some(fragment.as_str()));
        let bytes = doc.url.as_ref().unwrap().retained_bytes() + named.unwrap().capacity();
        let before = app.renderer.budget().used();
        drop(room);
        let released = before.saturating_sub(app.renderer.budget().used());
        assert!(
            released >= bytes,
            "{path} held {bytes} with {released} charged"
        );
    }
}

#[test]
fn held_addresses_preview_and_finished_page_own_separate_fragments() {
    let target = "https://example.org/preview";
    let fragment = "f".repeat(16000);
    let table = Table::default()
        .page(
            target,
            "text/html",
            "<p>visible</p><script src=/first></script>",
        )
        .page("https://example.org/first", "text/javascript", "void 0");
    let mut app = app(table);
    app.script = true;
    app.open(&format!("{target}#{fragment}"));
    idle(&app);
    let answer = app.loading.as_ref().unwrap().answer.as_ref().unwrap();
    for preview in [true, false] {
        let (doc, named, room) = answer.try_recv().unwrap().unwrap();
        assert_eq!(doc.preview, preview);
        assert_eq!(named.as_deref(), Some(fragment.as_str()));
        let bytes = doc.url.as_ref().unwrap().retained_bytes() + named.unwrap().capacity();
        assert!(room.unwrap().bytes() >= bytes);
    }
}

#[test]
fn held_addresses_view_source_keeps_the_charge_in_the_mailbox() {
    let target = format!("https://example.org/{}", "p".repeat(16000));
    let mut app = app(Table::default().page(&target, "text/html", "<p>visible</p>"));
    app.open(&target);
    settle(&mut app);
    app.view_source();
    idle(&app);
    let answer = app.loading.as_ref().unwrap().answer.as_ref().unwrap();
    let (doc, _, room) = answer.try_recv().unwrap().unwrap();
    assert!(doc.source);
    assert!(room.unwrap().bytes() >= doc.url.as_ref().unwrap().retained_bytes());
}

#[test]
fn held_addresses_save_keeps_the_windows_copy_charged() {
    let temp = home();
    let target = format!("https://example.org/file.txt?{}", "q".repeat(32 << 10));
    let mut app = app(Table::default().page(&target, "text/plain", "saved"));
    app.home = Some(temp.to_path_buf());
    let url = td_js_web::address::parse(&app.window_budget, &target).unwrap();
    let bytes = url.retained_bytes();
    let before = app.window_budget.used();
    app.save_link(url, crate::app::Chooser::Person);
    let paid = app.window_budget.used().saturating_sub(before);
    let message = save_done(&mut app);
    assert!(message.contains("saved"), "{message}");
    assert!(paid >= bytes, "held {bytes} bytes with {paid} charged");
    drop(app);
    temp.cleanup().unwrap();
}

#[test]
fn held_addresses_hover_does_not_show_a_raw_image_on_refusal() {
    let mut app = app(Table::default().page(
        "https://example.org/a",
        "text/html",
        "<img src=/unresolved>",
    ));
    typed(&mut app, "example.org/a");
    pictured(&mut app);
    let img = laid(&app).tree().pictures()[0];
    assert_eq!(
        app.src_shown(img).unwrap().to_string(),
        "https://example.org/unresolved"
    );
    let _held = app
        .window_budget
        .charge(app.window_budget.limit() - app.window_budget.used())
        .unwrap();
    assert!(app.src_shown(img).is_none());
}

#[test]
fn location_uses_the_final_address_and_the_judged_base() {
    let start = "https://initial.example/go";
    let final_url = "https://example.org/posts/new?q=1";
    let markup = r#"<base href="../links/"><p id=x>before</p>
        <script>
          if(document.URL===location.href && document.documentURI===String(location) &&
             location===document.location && location.href==="https://example.org/posts/new?q=1" &&
             location.hash==="" && document.referrer==="" &&
             document.baseURI==="https://example.org/links/") {
            document.getElementById('x').textContent='ok';
            document.addEventListener('click',()=>{
              if (Reflect.set(window,"location","/other"))
                Reflect.set(location,"href","next");
            });
          }
        </script>"#;
    let next = "https://example.org/links/next";
    let table = Arc::new(
        Table::default()
            .redirect(start, final_url)
            .page(final_url, "text/html", markup)
            .page(next, "text/html", "<p>next</p>"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open("https://initial.example/go#private");
    settle(&mut app);
    relaid(&mut app);
    assert_eq!(page_text(&app).trim(), "ok");
    assert_eq!(table.urls(), [start, final_url]);
    app.click_at(point(&app, 0, 1), 5000);
    wait(&mut app, |app| {
        app.current.task.is_none() && app.loading.is_none()
    });
    assert_eq!(table.urls(), [start, final_url, next]);
    assert_eq!(app.address.text(), next);
    assert!(table.reach()[2].1);
}

#[test]
fn shared_address_limit_keeps_the_window_base_charged() {
    let link = format!("https://example.org/{}/", "x".repeat(6000));
    let mut app = app(Table::default().page(
        "https://example.org/",
        "text/html",
        &format!("<base href='{link}'><p>ok</p>"),
    ));
    typed(&mut app, "example.org/");
    let before = app.window_budget.used();
    let base = app.base().unwrap();
    assert_eq!(base.text(), link);
    assert!(app.window_budget.used() >= before + base.retained_bytes());
    drop(base);
    assert_eq!(app.window_budget.used(), before);
}

#[test]
fn long_unjudged_base_for_links_and_forms_fails_closed_on_storage_refusal() {
    let page = format!("https://example.org/{}/document", "x".repeat(6000));
    let mut app = app(Table::default().page(
        &page,
        "text/html",
        "<base href='sub/'><form action='submit'><button>ok</button></form><a href='next'>go</a>",
    ));
    app.script = false;
    app.open(&page);
    settle(&mut app);
    assert!(app.base().unwrap().path_and_query().ends_with("/sub/"));
    let target = app.page_target("next").unwrap().unwrap();
    let Reference::Fetch { url, .. } = &*target else {
        panic!()
    };
    assert!(url.path_and_query().ends_with("/sub/next"));
    let _held = app
        .window_budget
        .charge(app.window_budget.limit() - app.window_budget.used() - 1024)
        .unwrap();
    assert!(app.base().is_none());
    assert!(matches!(
        app.page_target("next"),
        Some(Err(td_url::AddressError::Storage))
    ));
}

#[test]
fn long_addresses_open_in_full_including_the_fragment() {
    for len in [6000, MAX_ADDRESS] {
        let start = "https://example.org/";
        let target = format!("{start}{}", "a".repeat(len - start.len() - 2));
        let whole = format!("{target}#x");
        let mut app = app(site().page(&target, "text/html", "<p>landed</p>"));
        app.open(&whole);
        settle(&mut app);
        assert_eq!(app.address.text().len(), len);
        assert_eq!(app.address.text(), whole);
        assert_eq!(page_text(&app).trim(), "landed");
        if len == MAX_ADDRESS {
            app.open(&format!("{whole}y"));
            assert!(app.message.as_deref().is_some_and(|s| s.contains("65537")));
            assert_eq!(app.address.text(), whole);
        }
    }
}

#[test]
fn a_long_address_in_back_history_holds_and_returns_its_bytes() {
    let target = format!("https://example.org/{}", "a".repeat(6000));
    let mut app = app(site().page(&target, "text/html", "<p>done</p>"));
    app.open(&target);
    settle(&mut app);
    drained(&app.renderer);
    let before = app.window_budget.used();
    let entry = app.entry().unwrap();
    assert!(app.window_budget.used() >= before + target.len());
    drop(entry);
    assert_eq!(app.window_budget.used(), before);
}

#[test]
fn escaped_fragment_keeps_the_loaded_address_at_the_editor_limit() {
    for (control, suffix) in [("\x7f", ""), ("\u{85}", ""), ("\u{2028}", "#…")] {
        let prefix = "https://example.org/";
        let page = format!(
            "{prefix}{}",
            "a".repeat(MAX_ADDRESS - prefix.len() - 1 - control.len())
        );
        let mut app = app(site().page(&page, "text/html", "<p>last byte</p>"));
        app.open(&format!("{page}#{control}"));
        settle(&mut app);
        assert_eq!(app.current.fragment.as_deref(), Some(control));
        assert_eq!(app.address.text().len(), page.len() + suffix.len());
        assert!(app.address.text().starts_with(&page));
        assert!(app.address.text().ends_with(suffix));
    }
}

#[test]
fn a_fragment_after_script_stops_keeps_the_fetched_address_charged() {
    let target = format!("https://example.org/{}", "a".repeat(6000));
    let mut app = app(site().page(
        &target,
        "text/html",
        "<p id=end>end</p><script>history.pushState(null,'','/short')</script>",
    ));
    app.script = true;
    app.open(&target);
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/short");
    assert!(app.current.retained.charged());
    app.current.doc.script.as_mut().unwrap().stop(&app.renderer);
    app.open("https://example.org/short#end");
    assert_eq!(app.address.text(), "https://example.org/short#end");
    assert_eq!(app.current.doc.url.as_ref().unwrap().text(), target);
    assert!(app.current.retained.charged());
    // A live address may fit even when the fragment and the distinct
    // physical fetch address together exceed the limit.
    app.open(&format!("https://example.org/short#{}", "x".repeat(60000)));
    assert_eq!(app.current.fragment.as_ref().unwrap().len(), 60000);
}

fn unsent_answer() -> App {
    let target = format!("https://example.org/{}", "a".repeat(6000));
    let mut app = app(site().page(&target, "text/html", "<p>sent</p>"));
    app.open(&target);
    settle(&mut app);
    app.current.posted = Some(Posted {
        once: false,
        body: None,
        resent: Context::SameSite.into(),
    });
    typed(&mut app, "example.org/a");
    assert!(app.back.last().unwrap().retained.charged());
    app.window_budget = app
        .window_budget
        .child(Budget::metadata_bytes() + 1024)
        .unwrap();
    app
}

#[test]
fn unsent_history_reuses_the_charged_address_without_a_second_reservation() {
    let mut app = unsent_answer();
    app.step(Motion::Back);
    assert!(app.current.retained.charged());
    assert!(app.current.posted.is_some());
    assert_eq!(app.message.as_deref(), Some(FILES_NOT_KEPT));
    assert!(app.back.is_empty());
    assert_eq!(app.forward.len(), 1);
}

#[test]
fn refused_unsent_history_keeps_the_page_and_both_lists() {
    let mut app = unsent_answer();
    app.back.last_mut().unwrap().retained = Default::default();
    let before = app.current.doc.url.clone();
    let encoding = app.current.encoding;
    app.step(Motion::Back);
    assert_eq!(app.current.doc.url, before);
    assert!(app.current.posted.is_none());
    assert_eq!(app.current.encoding, encoding);
    assert_eq!(app.back.len(), 1);
    assert!(app.forward.is_empty());
    assert!(app
        .message
        .as_deref()
        .is_some_and(|s| s.contains("memory exhausted")));
}

#[test]
fn a_long_link_opens_without_cutting_the_path() {
    let start = "https://example.org/";
    let path = "q".repeat(6000 - start.len());
    let target = format!("{start}{path}");
    let mut app = app(Table::default()
        .page(start, "text/html", &format!("<a href='/{path}'>go</a>"))
        .page(&target, "text/html", "<p>done</p>"));
    app.open(start);
    settle(&mut app);
    app.click_at(point(&app, 0, 1), 5000);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "done");
    assert_eq!(app.address.text(), target);
}

fn address_point(app: &App, column: i64) -> (i64, i64) {
    let rect = app.address_rect();
    let cell = app.scale() * CELL_WIDTH as i64;
    let at = (
        rect.x + cell * (column + 1) + 1,
        rect.y + i64::from(rect.height) / 2,
    );
    assert!(rect.contains(at.0, at.1));
    at
}

#[test]
fn click_to_replace_then_place_or_extend_the_caret() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    let start = address_point(&app, 8);
    let end = address_point(&app, 15);
    app.click_at(start, 10);
    assert_eq!(app.focus, Focus::Address);
    assert_eq!(copied(&mut app), ["https://example.org/"]);
    app.click_at(start, 20);
    assert_eq!(app.address.selection(), None);
    assert_eq!(app.address.caret(), 8);
    app.shift_click(end);
    assert_eq!(app.address.selected_text().unwrap(), Some("example"));
    key(&mut app, "Escape");
    app.click_at(end, 30);
    key(&mut app, "a");
    assert_eq!(app.address.text(), "a");
}

#[test]
fn drag_from_the_page_selects_an_address_range_without_following_a_link() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    for scale in [1, 2] {
        app.surface = Surface::new(1600, 960, Scale::new(scale).unwrap()).unwrap();
        let start = address_point(&app, 8);
        let end = address_point(&app, 15);
        app.drag_from(end, start);
        assert_eq!(app.address.selected_text().unwrap(), Some("example"));
        app.mouse(PointerPhase::Press, start, false);
        app.mouse(PointerPhase::Release, (end.0, end.1 + 90), false);
        assert_eq!(app.address.selected_text().unwrap(), Some("example"));
        key(&mut app, "Escape");
    }
    app.surface = surface(800);
    let link = point(&app, 0, 1);
    app.drag_from(address_point(&app, 15), link);
    assert_eq!(app.address.selection(), Some((0, 15)));
    assert!(app.loading.is_none());
    assert!(app.current.view.selection.is_none());
}

#[test]
fn drag_past_the_edge_scrolls_by_character_without_repeating_on_release() {
    let mut app = app(site());
    app.surface = surface(150);
    let text = "https://example.org/ä/尾";
    app.input(Input::Paste(text), &mut Board::default());
    let rect = app.address_rect();
    let entry = TextEntry::new(app.surface, rect).unwrap();
    app.address.reveal(entry);
    let first = app.address.first();
    assert!(first > 1);
    let start = address_point(&app, entry.columns() as i64 - 1);
    let past = (rect.x - 2, start.1);
    app.mouse(PointerPhase::Press, start, false);
    app.mouse(PointerPhase::Move, past, false);
    assert_eq!(app.address.first(), first - 1);
    let lower = (past.0, past.1 + 1);
    app.mouse(PointerPhase::Move, lower, false);
    assert_eq!(app.address.first(), first - 2);
    app.mouse(PointerPhase::Release, lower, false);
    assert_eq!(app.address.first(), first - 2);
    let expected: String = text
        .chars()
        .skip(first - 2)
        .take(entry.columns() + 1)
        .collect();
    assert_eq!(
        app.address.selected_text().unwrap(),
        Some(expected.as_str())
    );
}

#[test]
fn cancel_or_new_input_ends_the_address_drag() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    let start = address_point(&app, 8);
    let end = address_point(&app, 15);
    for event in [
        Input::CancelPointer,
        Input::Focus(false),
        Input::Resize(surface(800)),
    ] {
        app.mouse(PointerPhase::Press, start, false);
        app.input(event, &mut Board::default());
        app.mouse(PointerPhase::Move, end, false);
        app.mouse(PointerPhase::Release, end, false);
        assert_eq!(app.address.selection(), None);
        assert_eq!(app.address.caret(), 8);
        key(&mut app, "Escape");
    }
    app.mouse(PointerPhase::Press, start, false);
    key(&mut app, "C-l");
    app.mouse(PointerPhase::Release, end, false);
    assert_eq!(app.address.selection(), Some((0, 20)));
    app.mouse(PointerPhase::Press, end, false);
    app.show_address();
    app.mouse(PointerPhase::Release, start, false);
    // Selected whole by the replacement, not to where the drag was let go.
    assert_eq!(app.address.selection(), Some((0, 20)));
}

#[test]
fn pasted_addresses_offer_local_history_only_until_focus_leaves() {
    let dir = td_fs::TempDir::new("td-web-paste").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    typed(&mut app, "example.org/");
    let mut board = Board::default();
    app.input(Input::Paste("exa\nignored"), &mut board);
    assert_eq!(app.address.text(), "exa");
    assert!(app.suggestions.is_some());
    app.input(Input::Focus(false), &mut board);
    assert!(app.suggestions.is_none());
    assert!(!app.status_text().starts_with("Down:"));
    app.input(Input::Paste("m"), &mut board);
    assert!(app.suggestions.is_none());
    app.input(Input::Focus(true), &mut board);
    key(&mut app, "Backspace");
    app.input(Input::Paste("m"), &mut board);
    assert!(app.suggestions.is_some());
    key(&mut app, "Down");
    assert_eq!(app.address.text(), "https://example.org/");
    key(&mut app, "Up");
    assert_eq!(app.address.text(), "exam");
    key(&mut app, "Escape");
    assert!(app.suggestions.is_none());
    key(&mut app, "C-S-p");
    app.input(Input::Paste("exa"), &mut board);
    assert!(app.suggestions.is_none());
}
