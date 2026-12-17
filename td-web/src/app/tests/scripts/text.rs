use super::*;

fn counter(rows: usize, after: &str) -> String {
    let rows = "<div class='row'>item</div>".repeat(rows);
    format!(
        r#"<style>.row{{padding:3px}} #q{{position:relative;font-family:monospace}}</style>
        <p id=q>1000</p>{rows}
        <script>
        const q=document.getElementById('q');
        document.addEventListener('click',()=>{{
            q.textContent=q.textContent==='1000'?'1001':'1000';
            {after}
        }})</script>"#
    )
}

fn shared_boxes(before: &td_page::page::Laid, app: &App) -> bool {
    std::ptr::eq(
        before.styled().styled().boxes(),
        laid(app).styled().styled().boxes(),
    )
}

#[test]
fn counters_keep_geometry_and_paint_new_bytes() {
    for read in ["", "q.getBoundingClientRect()"] {
        let html = counter(32, read);
        let (mut fast, _) = visit(true, 200, HTML, &html);
        let (mut full, _) = visit(true, 200, HTML, &html);
        full.current.doc.script.as_mut().unwrap().refit_work = None;
        let first = fast.current.laid().unwrap().try_clone().unwrap();
        let original = window_pixels(&mut fast);
        for expected in ["1001", "1000"] {
            dispatch(&mut fast);
            dispatch(&mut full);
            assert!(page_text(&fast).contains(expected));
            assert!(shared_boxes(&first, &fast), "{read}");
            assert!(std::ptr::eq(&first.layout, &laid(&fast).layout), "{read}");
            let pixels = window_pixels(&mut fast);
            assert_eq!(pixels == original, expected == "1000");
            assert!(pixels == window_pixels(&mut full));
        }
    }
}

#[test]
fn wrapping_rebuilds_lines_and_selector_changes_rebuild_boxes() {
    for (edit, reuse) in [
        ("q.textContent='longer string'", true),
        ("q.textContent='1 01'", true),
        ("q.textContent='éé'", true),
        ("q.textContent=''", false),
        ("q.className='row'", false),
        (
            "document.querySelector('style').textContent='p{color:red}'",
            false,
        ),
    ] {
        let html = counter(8, edit);
        let (mut fast, _) = visit(true, 200, HTML, &html);
        let (mut full, _) = visit(true, 200, HTML, &html);
        full.current.doc.script.as_mut().unwrap().refit_work = None;
        let old = fast.current.laid().unwrap().try_clone().unwrap();
        dispatch(&mut fast);
        dispatch(&mut full);
        assert_eq!(shared_boxes(&old, &fast), reuse, "{edit}");
        assert!(!std::ptr::eq(&old.layout, &laid(&fast).layout), "{edit}");
        assert_eq!(page_text(&fast), page_text(&full));
        assert!(
            window_pixels(&mut fast) == window_pixels(&mut full),
            "{edit}"
        );
    }
}

#[test]
fn wrapping_text_admits_both_outputs_and_matches_forced_measurement() {
    let html = counter(
        8,
        "q.textContent='one two three four five';q.getBoundingClientRect()",
    )
    .replace("font-family:monospace", "font-family:monospace;width:55px");
    let (mut fast, _) = visit(true, 200, HTML, &html);
    let (mut full, _) = visit(true, 200, HTML, &html);
    full.current.doc.script.as_mut().unwrap().refit_work = None;
    let old = fast.current.laid().unwrap().try_clone().unwrap();
    dispatch(&mut fast);
    dispatch(&mut full);
    let fresh = laid(&fast);
    assert!(shared_boxes(&old, &fast));
    assert!(fresh.lines().len() > old.lines().len());
    assert_eq!(fresh.lines().len(), laid(&full).lines().len());
    for (a, b) in fresh.lines().iter().zip(laid(&full).lines()) {
        assert_eq!((a.width, a.height), (b.width, b.height));
        assert!(a
            .fragments
            .iter()
            .map(|f| &f.range)
            .eq(b.fragments.iter().map(|f| &f.range)));
    }
    assert_eq!(
        fresh.layout.page_bytes,
        fresh.snapshot_bytes() + old.layout.output_bytes + old.styled().styled().charges().tree
    );
    assert_eq!(
        laid(&full).layout.page_bytes,
        laid(&full).snapshot_bytes() + old.snapshot_bytes()
    );
    assert!(window_pixels(&mut fast) == window_pixels(&mut full));
}

#[test]
fn changed_advances_keep_only_the_cascade() {
    let html = r#"<p id=q>0000</p>
        <script>document.addEventListener("click",()=>{
            document.getElementById("q").textContent="mmmm"
        })</script>"#;
    let load = || {
        let table = Arc::new(site().page(HERE, "text/html", html));
        let faces = fonts::tests::prose();
        let mut app = App::new(table, surface(800), Some(faces.data().clone())).unwrap();
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        relaid(&mut app);
        app
    };
    let (mut fast, mut full) = (load(), load());
    full.current.doc.script.as_mut().unwrap().refit_work = None;
    let old = fast.current.laid().unwrap().try_clone().unwrap();
    dispatch(&mut fast);
    dispatch(&mut full);
    assert!(shared_boxes(&old, &fast));
    assert!(!std::ptr::eq(&old.layout, &laid(&fast).layout));
    assert!(window_pixels(&mut fast) == window_pixels(&mut full));
}

#[test]
fn height_only_relayout_does_not_authorize_stale_media_queries() {
    let html = format!(
        "<style>@media(min-height:650px){{p{{color:red}}}}</style>{}",
        counter(8, "q.getBoundingClientRect()")
    );
    let (mut fast, _) = visit(true, 200, HTML, &html);
    let (mut full, _) = visit(true, 200, HTML, &html);
    full.current.doc.script.as_mut().unwrap().refit_work = None;
    for app in [&mut fast, &mut full] {
        let larger = Surface::new(800, 900, Scale::new(1).unwrap()).unwrap();
        app.input(Input::Resize(larger), &mut Board::default());
        relaid(app);
    }
    let old = fast.current.laid().unwrap().try_clone().unwrap();
    dispatch(&mut fast);
    dispatch(&mut full);
    assert!(!shared_boxes(&old, &fast));
    assert!(window_pixels(&mut fast) == window_pixels(&mut full));
}

#[test]
fn offscreen_timers_publish_without_invalidating_the_unchanged_frame() {
    for (position, redraw) in [
        ("", false),
        ("position:fixed;top:30px", true),
        ("position:relative;top:-1000px", true),
    ] {
        let html = format!(
            r#"<p>click</p><div style="height:1000px"></div>
            <p id=q style="{position}">1000</p>
            <script>document.addEventListener("click",()=>{{
                setTimeout(()=>document.getElementById("q").textContent="1001",0)
            }})</script>"#
        );
        let (mut app, _) = visit(true, 200, HTML, &html);
        app.click_at(point(&app, 0, 1), 5000);
        drained(&app.renderer);
        app.settle_task();
        let first = app.current.laid().unwrap().try_clone().unwrap();
        let pixels = window_pixels(&mut app);
        assert!(!app.redraw);
        app.schedule_timer();
        drained(&app.renderer);
        app.settle_task();
        assert!(page_text(&app).contains("1001"));
        assert!(std::ptr::eq(&first.layout, &laid(&app).layout));
        assert_eq!(app.redraw, redraw, "{position}");
        assert_eq!(pixels != window_pixels(&mut app), redraw, "{position}");
    }
}

#[test]
#[ignore = "host measurement: run alone, release build"]
fn measure_counter_refresh() {
    for rows in [32, 1024] {
        let html = counter(rows, "");
        let mut times = [[Duration::ZERO; 2]; 20];
        for (i, pair) in times.iter_mut().enumerate() {
            for order in [i % 2, 1 - i % 2] {
                let (mut app, _) = visit(true, 200, HTML, &html);
                let old = app.current.laid().unwrap().try_clone().unwrap();
                if order == 0 {
                    app.current.doc.script.as_mut().unwrap().refit_work = None;
                }
                let click = point(&app, 0, 1);
                let before = Instant::now();
                app.click_at(click, 5000);
                super::computed::poll_until_idle(&mut app);
                pair[order] = before.elapsed();
                assert_eq!(std::ptr::eq(&old.layout, &laid(&app).layout), order == 1);
                assert!(page_text(&app).contains("1001"));
            }
        }
        for order in [0, 1] {
            let mut samples = times.map(|pair| pair[order]);
            samples.sort_unstable();
            println!(
                "{rows} rows, refresh {}, 20 clicks, p50 / p95 {:.2?} / {:.2?}",
                order == 1,
                samples[9],
                samples[18]
            );
        }
    }
}

#[test]
fn sparse_text_changes_keep_geometry_with_a_limit_on_measurements() {
    for (change, reuse) in [("1001", true), ("1 01", false), ("many", false)] {
        let tail = "ab ".repeat(2200);
        let next = if change == "many" {
            "1234".to_owned() + &"xy ".repeat(2200) + "2"
        } else {
            change.to_owned() + &tail + "2"
        };
        let html = counter(0, &format!("q.textContent='{next}'"))
            .replace(">1000</p>", &format!(">1000{tail}1</p>"));
        let (mut fast, _) = visit(true, 200, HTML, &html);
        let (mut full, _) = visit(true, 200, HTML, &html);
        full.current.doc.script.as_mut().unwrap().refit_work = None;
        let old = fast.current.laid().unwrap().try_clone().unwrap();
        dispatch(&mut fast);
        dispatch(&mut full);
        assert!(shared_boxes(&old, &fast));
        assert_eq!(
            std::ptr::eq(&old.layout, &laid(&fast).layout),
            reuse,
            "{change}"
        );
        assert_eq!(page_text(&fast), page_text(&full));
        assert!(window_pixels(&mut fast) == window_pixels(&mut full));
    }
}

#[test]
fn text_scan_and_measurement_budgets_span_all_changed_nodes() {
    for (bytes, changes, reuse) in [
        (32768, 1, true),
        (32769, 1, false),
        (2048, 2048, true),
        (2049, 2049, false),
    ] {
        let suffix = " a".repeat(bytes / 2);
        let tail = &suffix[..bytes - changes];
        let old = "1".repeat(changes) + tail;
        let next = "2".repeat(changes) + tail;
        let html = format!(
            r#"<style>p{{font-family:monospace}}</style><p id=x>{old}</p><p id=y>{old}</p>
            <script>document.addEventListener('click',()=>{{
                const text='{next}';
                document.getElementById('x').textContent=text;
                document.getElementById('y').textContent=text;
            }})</script>"#
        );
        let (mut app, _) = visit(true, 200, HTML, &html);
        let before = app.current.laid().unwrap().try_clone().unwrap();
        dispatch(&mut app);
        assert!(shared_boxes(&before, &app));
        assert!(page_text(&app).contains('2'));
        assert_eq!(
            std::ptr::eq(&before.layout, &laid(&app).layout),
            reuse,
            "{bytes}"
        );
    }
}

#[test]
fn a_tab_icon_never_prevents_a_counter_refresh() {
    let html = format!("<link rel=icon href=/i.png>{}", counter(3, ""));
    let (mut app, _) = visit(true, 200, HTML, &html);
    pictured(&mut app);
    assert!(app.current.pictures.is_some());
    let old = app.current.laid().unwrap().try_clone().unwrap();
    dispatch(&mut app);
    assert!(page_text(&app).contains("1001"));
    assert!(shared_boxes(&old, &app));
    assert!(std::ptr::eq(&old.layout, &laid(&app).layout));
}

#[test]
fn removing_the_selected_icon_replaces_it_then_clears_the_strip() {
    let markup = r#"<link rel=icon href=/one.png><link rel=icon href=/two.png>
        <p>Swap</p><script>
        document.addEventListener("click",()=>{
            document.querySelector('link').remove();
            if(!document.querySelector('link')) document.querySelector('p').getBoundingClientRect();
        })
        </script>"#;
    let table = Arc::new(
        Table::default()
            .page(HERE, "text/html", markup)
            .picture("https://example.org/one.png", &png(16, 16, [10, 11, 12]))
            .picture("https://example.org/two.png", &png(16, 16, [20, 21, 22])),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    pictured(&mut app);
    assert_eq!(
        app.tab_icon(0).unwrap().pixel(0, 0),
        Some([12, 11, 10, 255])
    );
    dispatch(&mut app);
    pictured(&mut app);
    assert_eq!(
        app.tab_icon(0).unwrap().pixel(0, 0),
        Some([22, 21, 20, 255])
    );
    dispatch(&mut app);
    pictured(&mut app);
    assert!(app.tab_icon(0).is_none());
    assert_eq!(table.urls().len(), 3);
}
