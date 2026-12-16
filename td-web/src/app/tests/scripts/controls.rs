use super::*;
use td_page::controls::Public;

fn markup(rows: usize) -> String {
    let content = "<div class='row'>item</div>".repeat(rows);
    format!(
        r#"<style>.row{{padding:3px}}</style>
        <p>click</p>
        <div style="position:relative;z-index:1">
          <input id=q type=search value=initial>
          <input id=c type=checkbox>
        </div>{content}
        <script>
        const q=document.getElementById('q'),c=document.getElementById('c');
        document.addEventListener('click',()=>{{
            c.checked=!c.checked;
            Promise.resolve().then(()=>q.value=c.checked?'longer string':'short');
        }})</script>"#
    )
}

#[test]
fn successive_edits_match_the_full_update_pixel_for_pixel() {
    let html = markup(32);
    let (mut fast, _) = visit(true, 200, HTML, &html);
    let (mut full, _) = visit(true, 200, HTML, &html);
    full.current.doc.script.as_mut().unwrap().refit_work = None;
    let first = fast.current.laid().unwrap().try_clone().unwrap();
    let q = by_id(&fast, "q");
    let c = by_id(&fast, "c");
    let original = window_pixels(&mut fast);
    for (expected, checked) in [("longer string", true), ("short", false)] {
        dispatch(&mut fast);
        dispatch(&mut full);
        let current = laid(&fast);
        assert!(std::ptr::eq(&first.layout, &current.layout));
        assert!(std::ptr::eq(
            first.tree().document(),
            current.tree().document()
        ));
        assert_eq!(current.tree().public(q), Some(Public::Text(expected)));
        assert_eq!(current.tree().public(c), Some(Public::Checkbox(checked)));
        assert_eq!(current.tree().attribute(q, "value"), Some("initial"));
        assert_eq!(first.tree().public(q), Some(Public::Text("initial")));
        assert_eq!(first.tree().public(c), Some(Public::Checkbox(false)));
        let pixels = window_pixels(&mut fast);
        assert!(pixels != original);
        assert!(pixels == window_pixels(&mut full));
    }
    for app in [&mut fast, &mut full] {
        resize(app, 820);
        relaid(app);
    }
    assert_eq!(laid(&fast).tree().public(q), Some(Public::Text("short")));
    assert!(window_pixels(&mut fast) == window_pixels(&mut full));
}

#[test]
fn typing_keeps_geometry_and_accepts_the_listeners_final_value() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<input id=q type=search><input type=checkbox id=c>
        <script>
        const q=document.getElementById('q'), c=document.getElementById('c');
        q.addEventListener('input',()=>{
            if (q.value==='ab') q.value='AB';
            c.checked=q.value.length>1;
        });</script>"#,
    );
    let q = by_id(&app, "q");
    let c = by_id(&app, "c");
    let old = app.current.laid().unwrap().try_clone().unwrap();
    key(&mut app, "Tab");
    for (chord, text, checked) in [
        ("a", "a", false),
        ("b", "AB", true),
        ("Backspace", "A", false),
    ] {
        key(&mut app, chord);
        wait(&mut app, |app| app.current.task.is_none());
        relaid(&mut app);
        assert!(std::ptr::eq(&old.layout, &laid(&app).layout));
        assert_eq!(app.current.field.as_ref().unwrap().entry.text(), text);
        assert_eq!(laid(&app).tree().public(q), Some(Public::Text(text)));
        assert_eq!(laid(&app).tree().public(c), Some(Public::Checkbox(checked)));
    }
    assert_eq!(old.tree().public(q), Some(Public::Text("")));
}

#[test]
fn mixed_edits_rebuild_the_layout() {
    for change in [
        "q.style.width='120px'",
        "document.getElementById('t').textContent='updated'",
        "globalThis.detached=document.createElement('p')",
        "disabled",
        "picture",
        "canvas",
    ] {
        let (other, edit) = match change {
            "disabled" => ("", ""),
            "picture" => ("<img src='/a.png'>", ""),
            "canvas" => ("<canvas></canvas>", ""),
            script => ("", script),
        };
        let html = format!(
            r#"<p id=t>click</p><input id=q>{other}
                <script>
                const q=document.getElementById('q');
                document.addEventListener('click',()=>{{
                    q.value='changed';{edit}
                }});</script>"#
        );
        let (mut app, _) = visit(true, 200, HTML, &html);
        if change == "disabled" {
            key(&mut app, "F9");
            relaid(&mut app);
        }
        let q = by_id(&app, "q");
        let old = app.current.laid().unwrap().try_clone().unwrap();
        dispatch(&mut app);
        assert!(!std::ptr::eq(&old.layout, &laid(&app).layout), "{change}");
        assert_eq!(
            laid(&app).tree().public(q),
            Some(Public::Text("changed")),
            "{change}"
        );
    }
}

#[test]
#[ignore = "host measurement: run alone, release build"]
fn measure_control_refresh() {
    for rows in [32, 1024] {
        let html = markup(rows);
        let mut times = [[Duration::ZERO; 2]; 20];
        for (i, pair) in times.iter_mut().enumerate() {
            for order in [i % 2, 1 - i % 2] {
                let (mut app, _) = visit(true, 200, HTML, &html);
                let q = by_id(&app, "q");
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
                assert_eq!(
                    laid(&app).tree().public(q),
                    Some(Public::Text("longer string"))
                );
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
