use super::*;

#[test]
fn canvas_replaces_fallback_only_on_an_active_script_page() {
    let html = r#"<canvas id=c>fallback</canvas><p id=t>.</p>
        <script>
        const c=document.getElementById("c");
        document.getElementById("t").textContent=
            c.offsetWidth+":"+c.getBoundingClientRect().height;
        </script>"#;
    let (mut app, _) = visit(true, 200, HTML, html);
    assert_eq!(page_text(&app).trim(), "300:150");
    assert!(images(&mut app).is_empty());
    let (inactive, _) = visit(false, 200, HTML, html);
    assert!(page_text(&inactive).contains("fallback"));
}

#[test]
fn canvas_pixels_survive_relayout_and_clicks_publish_without_dom_edits() {
    let html = r#"<canvas id=c width=20 height=12 style="width:40px"></canvas>
        <script>
        const c=document.getElementById("c"), p=c.getContext("2d");
        if(c.offsetWidth!==40 || c.offsetHeight!==24)throw 1;
        p.fillStyle="red";p.globalAlpha=.5;p.fillRect(0,0,10,12);
        c.onclick=()=>{p.globalAlpha=1;p.fillStyle="blue";p.fillRect(0,0,20,12)};
        </script>"#;
    let (mut app, table) = visit(true, 200, HTML, html);
    let c = by_id(&app, "c");
    assert!(picture_nodes(&app).is_empty());
    assert_eq!(laid(&app).fit_box(c), Some((40, 24)));
    assert_eq!(images(&mut app).len(), 1);
    let (fitted, factor) = drawn(&app);
    assert_eq!(factor, 2);
    assert_eq!(at(fitted, 0, 0), [0, 0, 128, 128]);
    assert_eq!(at(fitted, 10, 0), [0; 4]);
    resize(&mut app, 820);
    relaid(&mut app);
    assert_eq!(at(drawn(&app).0, 0, 0), [0, 0, 128, 128]);
    app.click_at(picture_point(&app, c.index()), 5000);
    assert!(app.current.task.is_some());
    wait(&mut app, |app| app.current.task.is_none());
    assert_eq!(at(drawn(&app).0, 0, 0), [255, 0, 0, 255]);
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn changing_dimensions_clears_and_remeasures_the_bitmap() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<p id=t>click</p>
        <canvas id=c width=18 height=7 style="display:block"></canvas>
        <script>
        const c=document.getElementById('c');
        c.getContext('2d').fillRect(0,0,18,7);
        document.addEventListener('click',()=>{
            c.width=23;
            document.getElementById('t').textContent=c.clientWidth+':'+c.offsetHeight;
        });
        </script>"#,
    );
    assert_eq!(images(&mut app).len(), 1);
    dispatch(&mut app);
    assert_eq!(page_text(&app).trim(), "23:7");
    assert!(images(&mut app).is_empty());
}

#[test]
fn ordinary_images_and_canvas_share_a_layout_and_keep_fits_separate() {
    let html = r#"<p id=t>click</p><img src="/tile.png"><canvas id=c width=5 height=5 style="width:7px;height:6px"></canvas>
        <script>
        const c=document.getElementById("c"),p=c.getContext("2d");
        p.fillStyle="red"; p.fillRect(0,0,5,5);
        document.addEventListener("click",()=>{
            document.getElementById('t').textContent='done';
        });
        </script>"#;
    let tile = "https://example.org/tile.png";
    let table = Arc::new(site().page(HERE, "text/html", html).reply(
        tile,
        200,
        &[("content-type", "image/png")],
        &png(23, 16, [1, 2, 3]),
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    pictured(&mut app);
    let c = by_id(&app, "c");
    for _ in 0..2 {
        assert_eq!(images(&mut app).len(), 2);
        assert_eq!(laid(&app).fit_box(c), Some((7, 6)));
        let copy = laid(&app).fit_copy(c.index()).unwrap();
        assert!(!copy
            .budget()
            .ptr_eq(app.current.pictures.as_ref().unwrap().term()));
        let image = copy.fitted();
        assert_eq!(at(image, 6, 5), [0, 0, 255, 255]);
        dispatch(&mut app);
    }
    assert_eq!(page_text(&app).trim(), "done");
    assert_eq!(table.urls(), [HERE, tile]);
}

#[test]
fn zero_sized_canvases_have_no_intrinsic_ratio() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <canvas width=0 height=80 id=a></canvas><canvas width=0 height=23 id=b style="width:70px"></canvas>
        <p id=t>.</p><script>
        const a=document.getElementById("a"), b=document.getElementById("b");
        document.getElementById("t").textContent=[
            a.offsetWidth,a.offsetHeight,b.offsetWidth,b.offsetHeight].join(':');
        </script>"#,
    );
    assert_eq!(page_text(&app).trim(), "0:80:70:23");
    assert!(images(&mut app).is_empty());
}

#[test]
fn pixel_updates_share_geometry_and_survive_resize() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<p>click</p><canvas id=c width=6 height=4 style="width:7px;height:5px"></canvas>
        <script>
        const c=document.getElementById("c"),p=c.getContext("2d");
        let clicks=0;
        document.addEventListener("click",()=>{
          if (clicks===2 && c.offsetWidth!==7) throw 1;
          if (++clicks===2) p.clearRect(0,0,6,4);
          else {
            p.fillStyle=clicks===1?"red":"blue";
            p.fillRect(0,0,6,4);
          }
        });
        </script>"#,
    );
    let c = by_id(&app, "c");
    let first = app.current.laid().unwrap().try_clone().unwrap();
    assert!(first.fit_box(c).is_none());
    for pixel in [[0, 0, 255, 255], [0; 4], [255, 0, 0, 255]] {
        dispatch(&mut app);
        assert!(std::ptr::eq(&first.layout, &laid(&app).layout));
        assert_eq!(laid(&app).fit_box(c), Some((7, 5)));
        assert_eq!(at(drawn(&app).0, 0, 0), pixel);
    }
    assert!(first.fit_box(c).is_none());
    resize(&mut app, 820);
    relaid(&mut app);
    assert_eq!(at(drawn(&app).0, 0, 0), [255, 0, 0, 255]);
}

#[test]
fn a_refused_fit_publishes_the_full_snapshot_then_resumes_refitting() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<p>click</p>
        <canvas id=c width=6 height=4 style="width:7px;height:5px"></canvas>
        <script>
        const p=document.getElementById("c").getContext("2d");
        let n=0;
        document.addEventListener("click",()=>{
          p.fillStyle=++n===1?"red":"blue";
          p.fillRect(0,0,6,4)
        })</script>"#,
    );
    let before = app.current.laid().unwrap().try_clone().unwrap();
    app.current.doc.script.as_mut().unwrap().canvas_work = Some(0);
    dispatch(&mut app);
    let next = app.current.laid().unwrap().try_clone().unwrap();
    assert!(!std::ptr::eq(&before.layout, &next.layout));
    assert_eq!(at(drawn(&app).0, 0, 0), [0, 0, 255, 255]);
    app.current.doc.script.as_mut().unwrap().canvas_work = Some(crate::pictures::FIT_WORK);
    dispatch(&mut app);
    assert!(std::ptr::eq(&next.layout, &laid(&app).layout));
    assert_eq!(at(drawn(&app).0, 0, 0), [255, 0, 0, 255]);
}

#[test]
fn mixed_tasks_or_missing_style_inputs_take_the_full_path() {
    for edit in [
        "c.width=6",
        "Promise.resolve().then(()=>c.style.width='20px')",
        "document.getElementById('field').value='edited'",
        "globalThis.detached=document.createElement('p')",
        "disabled",
        "picture",
    ] {
        let script = match edit {
            "picture" | "disabled" => "",
            script => script,
        };
        let picture = if edit == "picture" {
            "<img src='/a.png'>"
        } else {
            ""
        };
        let html = format!(
            r#"<p>click</p><input id=field><canvas id=c width=6 height=4></canvas>
        {picture}
        <script>
        const c=document.getElementById('c'),p=c.getContext('2d');
        document.addEventListener('click',()=>{{
            {script};
            p.fillStyle='red'; p.fillRect(0,0,6,4)
        }})</script>"#
        );
        let (mut app, _) = visit(true, 200, HTML, &html);
        if edit == "disabled" {
            key(&mut app, "F9");
            relaid(&mut app);
        }
        let old = app.current.laid().unwrap().try_clone().unwrap();
        dispatch(&mut app);
        assert!(!std::ptr::eq(&old.layout, &laid(&app).layout), "{edit}");
        assert_eq!(at(drawn(&app).0, 0, 0), [0, 0, 255, 255], "{edit}");
    }
}

#[test]
fn cancelled_drawing_task_leaves_the_shown_bitmap_intact() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<p>click</p><canvas id=c></canvas>
        <script>
        const p=document.getElementById('c').getContext('2d');
        p.fillStyle='red'; p.fillRect(0,0,10,10);
        document.addEventListener('click',()=>{
            p.fillStyle='blue';while(true)p.fillRect(0,0,10,10)
        })</script>"#,
    );
    app.click_at(point(&app, 0, 1), 5000);
    assert!(app.current.task.is_some());
    key(&mut app, "Escape");
    drained(&app.renderer);
    app.poll(0);
    assert_eq!(at(drawn(&app).0, 0, 0), [0, 0, 255, 255]);
    assert!(!app.current.doc.script.as_ref().unwrap().running());
}

#[test]
#[ignore = "host measurement: run alone, release build"]
fn measure_canvas_refit() {
    for rows in [32, 1024] {
        let content = "<div class='row'>item</div>".repeat(rows);
        let html = format!(
            r#"<style>.row{{padding:3px}}</style>
            <p>click</p><canvas id=c width=300 height=150></canvas>{content}
            <script>
            const p=document.getElementById("c").getContext("2d");
            p.fillStyle="red";p.fillRect(0,0,300,150);
            document.addEventListener("click",()=>{{
                p.fillStyle="blue";p.fillRect(0,0,300,150)
            }})</script>"#
        );
        let mut times = [[Duration::ZERO; 2]; 20];
        for (i, pair) in times.iter_mut().enumerate() {
            for order in [i % 2, 1 - i % 2] {
                let (mut app, _) = visit(true, 200, HTML, &html);
                let old = app.current.laid().unwrap().try_clone().unwrap();
                if order == 0 {
                    app.current.doc.script.as_mut().unwrap().canvas_work = None;
                }
                let click = point(&app, 0, 1);
                let before = Instant::now();
                app.click_at(click, 5000);
                super::computed::poll_until_idle(&mut app);
                pair[order] = before.elapsed();
                assert_eq!(std::ptr::eq(&old.layout, &laid(&app).layout), order == 1);
                assert_eq!(at(drawn(&app).0, 299, 149), [255, 0, 0, 255]);
                assert_eq!(at(old.fitted_by(0).unwrap().0, 299, 149), [0, 0, 255, 255]);
            }
        }
        for order in [0, 1] {
            let mut samples = times.map(|pair| pair[order]);
            samples.sort_unstable();
            println!(
                "{rows} rows, refit {}, 20 clicks, p50 / p95 {:.2?} / {:.2?}",
                order == 1,
                samples[9],
                samples[18]
            );
        }
    }
}
