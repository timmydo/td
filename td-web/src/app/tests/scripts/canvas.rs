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
