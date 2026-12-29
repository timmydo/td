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

fn wheel(app: &mut App, rows: isize, columns: isize) {
    app.input(Input::Wheel { rows, columns }, &mut Board::default());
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
