use super::*;

const URL: &str = "https://example.org/inner";
const BOX: &str = "<body style='margin:0'><div id=box style='height:30px;width:130px;overflow:auto'>\
    <div style='height:60px'><a href=/a>first</a></div>\
    <div style='height:30px'><a href=/b id=target>second</a></div></div><div style='height:1500px'></div>";

fn example(markup: &str) -> App {
    let mut browser = app(site().page(URL, "text/html", markup));
    typed(&mut browser, URL);
    browser
}

fn hover(app: &mut App) {
    let pane = app.pane();
    app.motion(Some((pane.rect.x + pane.inset + 4, pane.rect.y + 8)));
}

fn turn(app: &mut App, rows: isize, columns: isize) {
    app.input(Input::Wheel { rows, columns }, &mut Board::default());
}

fn wheel(app: &mut App, rows: isize, columns: isize) {
    turn(app, rows, columns);
    finish_wheel(app);
}

#[test]
fn a_sticky_flex_item_stays_painted_and_clickable_until_its_row_ends() {
    let mut app=example("<body style=margin:0><div style='display:flex;height:240px'>\
        <div style='position:sticky;top:0;height:30px;background:white'><a href=/one>heading</a></div>\
        <div style='height:240px'>content</div></div><div style='height:1600px'></div>");
    hover(&mut app);
    assert_eq!(app.hover, Some(0));
    let layout = &laid(&app).layout as *const _;
    turn(&mut app, 5, 0);
    app.poll(0);
    app.poll(48);
    assert!(app.current.view.y > 30 && app.current.view.y < 5 * app.pane().line);
    assert_eq!(app.hover, Some(0));
    assert!(framed_text(&mut app).contains("heading"));
    app.poll(200);
    assert_eq!(app.hover, Some(0));
    assert!(framed_text(&mut app).contains("heading"));
    assert!(app.current.relayout.is_none());
    assert_eq!(&laid(&app).layout as *const _, layout);
    wheel(&mut app, 15, 0);
    assert_eq!(app.hover, None);
    assert!(!framed_text(&mut app).contains("heading"));
    key(&mut app, "C-Home");
    hover(&mut app);
    assert_eq!(app.hover, Some(0));
}

#[test]
fn a_sticky_navigation_row_scrolls_with_the_page_on_the_other_axis() {
    let mut app = example(
        "<body style='margin:0;width:2200px;height:2600px'>\
        <div style='display:flex;position:sticky;top:0;height:26px;background:white'>\
        <a href=/a>first</a><a href=/b>second</a></div></body>",
    );
    hover(&mut app);
    wheel(&mut app, 8, 0);
    assert_eq!(app.hover, Some(0));
    assert!(framed_text(&mut app).contains("second"));
    wheel(&mut app, 0, 15);
    assert!(app.current.view.x > 0);
    assert_eq!(app.hover, None);
    assert!(!framed_text(&mut app).contains("first"));
}

#[test]
fn a_sticky_header_does_not_reset_the_page_on_resize() {
    let mut app = example(
        "<body style=margin:0><div style='height:24px;position:sticky;top:0'>heading</div>\
        <div style='height:300px'></div><div style='height:1400px'>text</div>",
    );
    hover(&mut app);
    wheel(&mut app, 5, 0);
    let y = app.current.view.y;
    assert!(y > 30 && framed_text(&mut app).contains("heading"));
    resize(&mut app, 640);
    assert_eq!(app.current.view.y, y);
}

#[test]
fn a_sticky_header_uses_the_viewport_when_body_overflow_is_propagated() {
    let mut app=example("<body style='margin:0;overflow:auto'><div style='height:24px;position:sticky;top:0'>heading</div>\
        <div style='height:1500px'></div>");
    hover(&mut app);
    wheel(&mut app, 5, 0);
    assert!(app.current.view.y > 30);
    assert!(framed_text(&mut app).contains("heading"));
}

#[test]
fn a_fragment_to_a_stuck_heading_jumps_back_to_its_flow_position() {
    let mut app = example(
        "<body style=margin:0><div style='height:56px'></div>\
        <div id=target style='position:sticky;top:0;height:30px'>header</div>\
        <div style='height:1400px'></div>",
    );
    hover(&mut app);
    wheel(&mut app, 14, 0);
    assert!(app.current.view.y > 56);
    app.go("https://example.org/inner#target");
    assert_eq!(app.current.view.y, 56);
}

#[test]
fn a_fragment_updates_sticky_links_before_the_next_paint() {
    let mut app = example(
        "<body style=margin:0><div style='position:sticky;top:0;height:32px;background:white'>\
        <a href=/one>header</a></div><div style='height:400px'></div>\
        <div id=target style='height:1000px'>below</div>",
    );
    hover(&mut app);
    app.go("https://example.org/inner#target");
    assert!(app.current.view.y > 400);
    let (x, y) = app.pointer.unwrap();
    assert_eq!(app.link_at(x, y), Some(0));
}

#[test]
fn find_starts_at_visible_content_after_a_sticky_header() {
    let mut app = example(
        "<body style=margin:0><div style='height:24px;position:sticky;top:0'>heading</div>\
        <div style='height:400px'>needle one</div><div style='height:1400px'>needle two</div>",
    );
    hover(&mut app);
    wheel(&mut app, 20, 0);
    let y = app.current.view.y;
    assert!(y > 150 && y < 400);
    key(&mut app, "C-f");
    app.input(Input::Paste("needle"), &mut Board::default());
    assert_eq!(app.current.view.at, 1);
    assert_eq!(app.current.view.y, y);
}

#[test]
fn extending_starts_at_the_visible_line() {
    let mut app = example(BOX);
    hover(&mut app);
    wheel(&mut app, 10, 0);
    key(&mut app, "S-Right");
    assert_eq!(app.selected_text().unwrap().unwrap().as_str(), "s");
    assert_eq!(app.hover, Some(1));
}

#[test]
fn a_fragment_reveals_a_box_to_the_right_of_the_page() {
    let mut app =
        example(&BOX.replace("height:30px;width", "margin-left:1800px;height:30px;width"));
    typed(&mut app, "https://example.org/inner#target");
    assert!(app.current.view.x > 0);
    assert!(framed_text(&mut app).contains("second"));
}

#[test]
fn a_failed_view_rebuild_keeps_offsets_for_the_next_attempt() {
    let mut app = example(BOX);
    hover(&mut app);
    wheel(&mut app, 10, 0);
    with_page_admission(&mut app, 0, |app| {
        app.current
            .inner
            .update(app.current.doc.page().unwrap(), &app.window_budget);
    });
    assert!(app.current.inner.refused);
    let boxes = app.entry().unwrap().boxes.unwrap();
    assert_eq!(boxes.len(), 1);
    assert_eq!(boxes[0].y, 60.0);
    app.current
        .inner
        .update(app.current.doc.page().unwrap(), &app.window_budget);
    assert!(!app.current.inner.refused);
    assert!(!framed_text(&mut app).contains("first"));
}

#[test]
fn a_history_entry_after_a_refusal_retains_no_page_memory() {
    let mut app = example(BOX);
    hover(&mut app);
    wheel(&mut app, 10, 0);
    with_page_admission(&mut app, 2, |app| {
        let before = app.current.doc.page().unwrap().budget.used();
        app.current
            .inner
            .update(app.current.doc.page().unwrap(), &app.window_budget);
        assert!(app.current.inner.refused);
        let saved = app.entry().unwrap().boxes.unwrap();
        assert_eq!(saved[0].y, 60.0);
        assert_eq!(app.current.doc.page().unwrap().budget.used(), before);
    });
}

#[test]
fn a_fragment_respects_the_top_margin_inside_the_box() {
    let mut app=example("<body style=margin:0><div style='height:80px;overflow:auto'><div style='height:120px'></div><div id=target style='height:200px;scroll-margin-top:24px'>word</div></div>");
    typed(&mut app, "https://example.org/inner#target");
    let shown = app.current.shown().unwrap();
    assert_eq!(shown.line_y(&shown.lines()[0]), 24.0);
}

fn scripted(html: &str) -> App {
    let mut browser = app(site().page(URL, "text/html", html));
    browser.script = true;
    browser.open(URL);
    settle(&mut browser);
    relaid(&mut browser);
    browser
}

#[test]
fn a_timer_repaints_text_moved_into_view_by_a_box() {
    let mut app = scripted(
        r#"<body style=margin:0><div style='height:36px;overflow:auto'>
        <div style='height:1200px'>click</div><div id=q>1000</div></div>
        <script>document.addEventListener("click",()=>{
        setTimeout(()=>document.getElementById("q").textContent="1001",0)
        })</script>"#,
    );
    app.click_at(point(&app, 0, 1), 5000);
    drained(&app.renderer);
    app.settle_task();
    hover(&mut app);
    wheel(&mut app, 100, 0);
    let pixels = window_pixels(&mut app);
    assert!(!app.redraw);
    app.schedule_timer();
    drained(&app.renderer);
    app.settle_task();
    assert!(page_text(&app).contains("1001"));
    assert!(app.redraw);
    assert!(pixels != window_pixels(&mut app));
}

#[test]
fn same_document_back_restores_the_visible_inner_line() {
    let mut app = scripted(
        r#"<body style=margin:0><div style='height:30px;overflow:auto'>
        <div style='height:60px'>first</div><div style='height:30px'>second</div></div>
        <div style='height:1500px'></div>
        <script>document.addEventListener("click",()=>history.pushState(null,'','?next'))</script>"#,
    );
    hover(&mut app);
    wheel(&mut app, 10, 0);
    app.click_at(app.pointer.unwrap(), 5000);
    until(&mut app, "pushState", |a| a.current.task.is_none());
    assert!(app.address.text().ends_with("?next"));
    app.step(Motion::Back);
    until(&mut app, "Back", |a| a.current.task.is_none());
    assert_eq!(app.address.text(), URL);
    assert_eq!(app.current.view.y, 0);
    assert!(!framed_text(&mut app).contains("first"));
}

#[test]
fn element_scroll_follows_the_wheel_without_a_page_scroll() {
    let mut app = scripted(&format!(
        r#"{BOX}<p id=out>.</p><script>
      const q=document.getElementById('box'),out=document.getElementById('out');
      q.addEventListener('scroll',()=>out.textContent='box:'+Math.round(q.scrollTop));
      window.onscroll=()=>out.textContent='page';
    </script>"#
    ));
    hover(&mut app);
    wheel(&mut app, 10, 0);
    wait(&mut app, |app| {
        app.current.task.is_none() && app.current.relayout.is_none() && !app.current.again
    });
    assert!(page_text(&app).contains("box:60"), "{}", page_text(&app));
    assert_eq!(app.current.view.y, 0);
}

#[test]
fn element_scroll_waits_for_focus_and_survives_a_suspended_layout() {
    let mut results = Vec::new();
    for (blur, suspend) in [(true, false), (false, true), (true, true)] {
        let mut app = scripted(&format!(
            r#"{BOX}{}<p id=out>.</p><script>
            const q=document.getElementById('box'),out=document.getElementById('out');
            let moves=0;
            q.addEventListener('scroll',()=>out.textContent='box:'+Math.round(q.scrollTop)+'/'+(++moves));
            </script>"#,
            "<p>paragraph</p>".repeat(200)
        ));
        wait(&mut app, |app| {
            app.current.task.is_none() && app.current.relayout.is_none() && !app.current.again
        });
        if blur {
            app.input(Input::Focus(false), &mut Board::default());
        }
        let node = by_id(&app, "box");
        let shown = app.current.inner.shown.as_mut().unwrap();
        let at = shown.geometry_of(node).unwrap();
        assert!(shown.scroll_box(at, 0., 60.));
        if suspend {
            // It lays out only once the room is back, however late that is.
            let held = hold_render(&app);
            let root = app.renderer.budget();
            let pressure = root
                .charge(root.limit() - root.used() - (64 << 10))
                .unwrap();
            app.surface = surface(500);
            app.relayout();
            assert!(app.current.relayout.as_ref().unwrap().let_go);
            drop(pressure);
            drop(held);
            relaid(&mut app);
        }
        if blur {
            app.poll(0);
            assert!(!page_text(&app).contains("box:"));
            app.input(Input::Focus(true), &mut Board::default());
        }
        wait(&mut app, |app| {
            app.current.task.is_none() && app.current.relayout.is_none() && !app.current.again
        });
        results.push(page_text(&app).contains("box:60/1"));
    }
    assert_eq!(results, [true, true, true]);
}

#[test]
fn wheel_scrolls_the_pointed_box_before_the_page() {
    let mut app = example(BOX);
    hover(&mut app);
    assert_eq!(app.hover, Some(0));
    let layout = &laid(&app).layout as *const _;
    wheel(&mut app, 10, 0);
    assert_eq!(app.current.view.y, 0);
    assert_eq!(app.hover, Some(1));
    assert_eq!(&laid(&app).layout as *const _, layout);
    assert!(app.current.relayout.is_none());
    let text = framed_text(&mut app);
    assert!(text.contains("second") && !text.contains("first"), "{text}");
    wheel(&mut app, 1, 0);
    assert!(app.current.view.y > 0);
}

#[test]
fn keys_scroll_a_focused_box_even_away_from_the_pointer() {
    let mut app = example(BOX);
    key(&mut app, "Tab");
    assert_eq!(app.current.view.focus, Some(0));
    key(&mut app, "End");
    assert_eq!(app.current.view.y, 0);
    hover(&mut app);
    assert_eq!(app.hover, Some(1));
    key(&mut app, "Home");
    assert_eq!(app.hover, Some(0));
    key(&mut app, "Tab");
    assert_eq!(app.current.view.focus, Some(1));
    assert!(!framed_text(&mut app).contains("first"));
}

#[test]
fn wheel_steps_from_inner_to_outer_to_page() {
    let html = BOX
        .replace(
            "<div id=box",
            "<div style='height:30px;width:180px;overflow:auto'><div id=box",
        )
        .replace(
            "<div style='height:1500px'>",
            "<div style='height:30px'><a href=/c>third</a></div></div><div style='height:1500px'>",
        );
    let mut app = example(&html);
    hover(&mut app);
    wheel(&mut app, 10, 0);
    assert_eq!(app.hover, Some(1));
    wheel(&mut app, 10, 0);
    assert_eq!(app.hover, Some(2));
    assert_eq!(app.current.view.y, 0);
    wheel(&mut app, 1, 0);
    assert!(app.current.view.y > 0);
}

#[test]
fn find_and_a_fragment_reveal_inner_text() {
    let mut app = example(BOX);
    key(&mut app, "C-f");
    app.input(Input::Paste("second"), &mut Board::default());
    assert!(!framed_text(&mut app).contains("first"));
    assert!(app.selected_text().unwrap().unwrap().contains("second"));
    let mut app = example(BOX);
    typed(&mut app, "https://example.org/inner#target");
    assert_eq!(app.current.view.y, 0);
    assert!(!framed_text(&mut app).contains("first"));
}

#[test]
fn resize_and_back_keep_a_box_at_the_same_place() {
    let mut app = example(BOX);
    hover(&mut app);
    wheel(&mut app, 10, 0);
    resize(&mut app, 640);
    typed(&mut app, "example.org/a");
    key(&mut app, "M-Left");
    settle(&mut app);
    relaid(&mut app);
    hover(&mut app);
    assert_eq!(app.current.view.y, 0);
    assert_eq!(app.hover, Some(1));
}

#[test]
fn clipping_the_page_does_not_leave_blank_travel_for_inner_content() {
    let mut app = example(
        "<body style=margin:0><div style='width:100px;height:30px;overflow:auto'>\
        <div style='width:2500px;height:2500px'>big</div></div>",
    );
    hover(&mut app);
    wheel(&mut app, 500, 500);
    wheel(&mut app, 5, 5);
    assert_eq!((app.current.view.x, app.current.view.y), (0, 0));
}

#[test]
fn a_moved_click_and_its_script_replacement_keep_the_same_box() {
    let html=format!("{BOX}<script>document.getElementById('target').addEventListener('click',e=>{{e.preventDefault();document.getElementById('target').textContent='updated'}})</script>");
    let mut browser = scripted(&html);
    hover(&mut browser);
    wheel(&mut browser, 10, 0);
    browser.click_at(browser.pointer.unwrap(), 5000);
    until(&mut browser, "the moved click", |a| {
        a.current.task.is_none()
    });
    relaid(&mut browser);
    let text = framed_text(&mut browser);
    assert!(
        text.contains("updated") && !text.contains("first"),
        "{text}"
    );
    assert!(browser.loading.is_none());
}

#[test]
fn refusal_keeps_the_content_visible_and_names_the_missing_scroll_bars() {
    let mut app = example(BOX);
    with_page_admission(&mut app, 0, |app| {
        app.current.inner = super::super::scroll::Inner::default();
        app.current
            .inner
            .update(app.current.doc.page().unwrap(), &app.window_budget);
    });
    assert!(app.status_text().contains("no room for inner scroll bars"));
    let text = framed_text(&mut app);
    assert!(text.contains("first") && text.contains("second"), "{text}");
}

#[test]
fn horizontal_wheel_moves_a_box_without_moving_the_page() {
    let mut app=example("<body style=margin:0><div style='width:100px;height:36px;overflow:auto'>\
        <div style='width:1500px'><a style='display:block;margin-left:1400px' href=/b>across</a></div></div>");
    hover(&mut app);
    wheel(&mut app, 0, 100);
    assert_eq!(app.current.view.x, 0);
    assert_eq!(app.hover, Some(0));
}

#[test]
fn a_touchpad_notch_moves_text_in_steps_and_stops_polling() {
    let mut app = example("<body style='margin:0;height:3000px'>read this");
    let line = app.pane().line;
    let idle = app.wait_ms(0);
    turn(&mut app, 3, 0);
    app.poll(0);
    let first = app.current.view.y;
    assert!(first > 0 && first < line, "first frame moved {first}px");
    assert!(app.wait_ms(0) <= 16);
    app.redraw = false;
    app.poll(1);
    assert!(!app.redraw);
    app.poll(16);
    assert!(app.redraw);
    let second = app.current.view.y;
    assert!(first < second && second < 3 * line);
    app.poll(48);
    assert!(second < app.current.view.y && app.current.view.y < 3 * line);
    app.poll(160);
    assert_eq!(app.current.view.y, 3 * line);
    assert_eq!(app.wait_ms(160), idle);
    app.redraw = false;
    app.poll(500);
    assert!(!app.redraw);
}

#[test]
fn repeated_input_adds_distance_and_a_reversal_responds_at_once() {
    let mut app = example("<body style='height:5000px;width:2500px'>read this");
    let pane = app.pane();
    turn(&mut app, 3, 1);
    app.poll(0);
    turn(&mut app, 3, 0);
    app.poll(8);
    turn(&mut app, 2, 0);
    app.poll(16);
    assert!(app.current.view.y > pane.line && app.current.view.y < 8 * pane.line);
    assert!(app.current.view.x > 0 && app.current.view.x < ACROSS * pane.inset);
    app.poll(500);
    assert_eq!(app.current.view.y, 8 * pane.line);
    assert_eq!(app.current.view.x, ACROSS * pane.inset);

    turn(&mut app, 6, 0);
    app.poll(550);
    let y = app.current.view.y;
    turn(&mut app, -2, 0);
    assert!(app.current.view.y < y);
    app.poll(560);
    app.poll(800);
    assert_eq!(app.current.view.y, y - 2 * pane.line);
}

#[test]
fn a_key_or_a_fragment_jump_stops_the_glide() {
    let mut app = example("<body style='height:3000px'>read this");
    turn(&mut app, 3, 0);
    app.poll(0);
    key(&mut app, "Home");
    app.poll(80);
    assert_eq!(app.current.view.y, 0);
    turn(&mut app, 3, 0);
    app.poll(100);
    app.go("https://example.org/inner#missing");
    app.poll(300);
    assert_eq!(app.current.view.y, 0);
}

#[test]
fn a_glide_stays_in_its_box_even_when_the_pointer_leaves() {
    let mut app = example(BOX);
    hover(&mut app);
    turn(&mut app, 5, 0);
    app.poll(0);
    let y = app.entry().unwrap().boxes.unwrap()[0].y;
    assert!(y > 0.0 && y < 60.0);
    app.motion(None);
    app.poll(32);
    assert!(app.entry().unwrap().boxes.unwrap()[0].y > y);
    app.poll(200);
    assert_eq!(app.entry().unwrap().boxes.unwrap()[0].y, 60.0);
    assert_eq!(app.current.view.y, 0);
    hover(&mut app);
    turn(&mut app, 1, 0);
    app.poll(210);
    app.poll(400);
    assert_eq!(app.current.view.y, app.pane().line);
}

#[test]
fn a_box_glide_survives_hover_relayout() {
    let mut app = example(&format!("<style>a:hover{{color:red}}</style>{BOX}"));
    hover(&mut app);
    relaid(&mut app);
    assert_eq!(app.hover, Some(0));
    turn(&mut app, 3, 0);
    app.poll(0);
    app.motion(None);
    assert!(app.current.relayout.is_some());
    relaid(&mut app);
    app.poll(200);
    let y = app.entry().unwrap().boxes.unwrap()[0].y;
    assert_eq!(y, (3 * app.pane().line).min(60) as f64);
    assert_eq!(app.current.view.y, 0);
}

#[test]
fn a_late_poll_only_catches_up_the_earlier_turn() {
    let mut app = example("<body style='height:3000px'>read this");
    let notch = 3 * app.pane().line;
    turn(&mut app, 3, 0);
    app.poll(0);
    turn(&mut app, 3, 0);
    app.poll(500);
    assert!(app.current.view.y > notch && app.current.view.y < 2 * notch);
    app.poll(700);
    assert_eq!(app.current.view.y, 2 * notch);
}

#[test]
fn returning_from_reader_view_does_not_resume_an_old_glide() {
    let mut app = app(story());
    typed(&mut app, "example.org/story");
    key(&mut app, "C-M-r");
    assert!(app.loading.is_some());
    turn(&mut app, 3, 0);
    let y = app.current.view.y;
    assert!(y > 0);
    settle(&mut app);
    assert!(app.reading.is_some());
    key(&mut app, "C-M-r");
    app.poll(0);
    app.poll(200);
    assert_eq!(app.current.view.y, y);
}
