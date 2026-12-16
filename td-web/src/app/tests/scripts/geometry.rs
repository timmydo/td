use super::*;

#[test]
fn measurements_follow_live_edits_and_return_independent_boxes() {
    let (app, table) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html><body style="margin:0">
    <div id=x style="width:30px;height:20px;padding:4px;border:2px solid"></div><p id=result>.</p>
    <script>
    const x=document.getElementById('x'), result=document.getElementById('result');
    let first=x.getBoundingClientRect();
    if(first.x!==0 || first.y!==0 || first.width!==42 || first.height!==32 ||
       x.clientWidth!==38 || x.clientHeight!==28 || x.offsetHeight!==32) throw 1;
    x.style.width='70px';
    if(x.offsetWidth!==82 || first.width!==42) throw 2;
    x.style.display='none';
    if(x.clientWidth || x.offsetHeight || x.getBoundingClientRect().width) throw 3;
    x.style.display='block';
    if(x.offsetWidth!==82) throw 4;
    x.parentNode.removeChild(x);
    if(x.offsetWidth) throw 5;
    result.textContent='done';
    </script>"#,
    );
    assert_eq!(page_text(&app).trim(), "done");
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn key_task_reads_current_scroll_and_preserves_fixed_coordinates() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html><body style="margin:0;height:5000px">
    <div id=flow style="height:30px">.</div>
    <div id=fixed style="position:fixed;top:12px;width:20px;height:30px"></div>
    <script>
    const flow=document.getElementById('flow'),fixed=document.getElementById('fixed');
    document.addEventListener('keydown',()=>{
        flow.textContent=flow.getBoundingClientRect().y+':'+fixed.getBoundingClientRect().top;
    });
    </script>"#,
    );
    app.scroll(4);
    let y = app.current.view.frame(&app.pane()).scroll().1;
    assert!(y > 0.0);
    key(&mut app, "a");
    wait(&mut app, |app| app.current.task.is_none());
    assert_eq!(page_text(&app).trim(), format!("{}:12", -y));
}

#[test]
fn standards_root_or_quirks_body_use_the_current_viewport() {
    for (prefix, root) in [
        ("<!doctype html>", "document.querySelector('html')"),
        ("", "document.body"),
    ] {
        let html = format!(
            "{prefix}<p id=t>.</p><script>document.addEventListener('click',()=>{{
            const root={root};
            document.getElementById('t').textContent=root.clientWidth+':'+root.clientHeight;
        }})</script>"
        );
        let (mut app, _) = visit(true, 200, HTML, &html);
        for size in [650, 820] {
            resize(&mut app, size);
            let want = app.want();
            dispatch(&mut app);
            assert_eq!(
                page_text(&app).trim(),
                format!("{}:{}", want.width, want.height)
            );
        }
    }
}

#[test]
fn a_click_measures_gathered_styles_and_later_invalidations() {
    let html = "<link rel=stylesheet id=sheet href='/sheet'><p id=t>click</p><div id=x></div>
        <script>document.addEventListener('click',()=>{
            const x=document.getElementById('x');
            const width=x.offsetWidth;
            for(let i=0;i<1000;i++)if(x.offsetWidth!==width)throw 1;
            let sheet=document.getElementById('sheet');sheet.parentNode.removeChild(sheet);
            document.getElementById('t').textContent=width+':'+(x.offsetWidth!==width);
        });</script>";
    let table = Arc::new(
        site()
            .page(HERE, "text/html", html)
            .sheet("https://example.org/sheet", "#x{width:127px;height:5px}"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    dispatch(&mut app);
    assert_eq!(table.urls(), [HERE, "https://example.org/sheet"]);
    assert_eq!(page_text(&app).trim(), "127:true");
}

#[test]
fn cancelled_measuring_task_does_not_publish() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        "<p id=t>before</p><script>
    let t=document.getElementById('t');
    document.addEventListener('click',()=>{
        t.textContent='during';
        while(true){t.style.width='10px';t.getBoundingClientRect()}
    })
    </script>",
    );
    app.click_at(point(&app, 0, 1), 5000);
    assert!(app.current.task.is_some());
    key(&mut app, "Escape");
    drained(&app.renderer);
    app.poll(0);
    assert_eq!(page_text(&app).trim(), "before");
    assert!(!app.current.doc.script.as_ref().unwrap().running());
}

#[test]
fn only_the_laid_root_or_first_quirks_body_reports_the_viewport() {
    for (markup, expected) in [
        ("<!doctype html><html style='display:none'><body></body>", 0),
        ("<body style='display:none'></body>", 0),
        ("<body style='display:inline'></body>", 0),
        ("<body></body>", 43),
    ] {
        let html = format!(
            "{markup}<script>
            const h=document.querySelector('html'),b=document.body;
            let node={};
            if({expected}) {{
                node=document.createElement('body');
                node.style.width='43px';h.appendChild(node)
            }}
            let width=node.clientWidth;
            h.style.display='block'; b.style.display='block';
            b.textContent='width '+width;
        </script>",
            if markup.starts_with("<!") { "h" } else { "b" }
        );
        let (app, _) = visit(true, 200, HTML, &html);
        assert_eq!(
            page_text(&app).trim(),
            format!("width {expected}"),
            "{markup}"
        );
    }
}

#[test]
fn a_private_measurement_refusal_stops_the_task_before_publication() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        "<p id=t>before</p><script>
        let t=document.getElementById('t');
        document.addEventListener('click',()=>{
            t.getBoundingClientRect();t.textContent='changed'
        });
        </script>",
    );
    let tree = laid(&app).tree().document().budget().try_clone().unwrap();
    let full = tree.charge(tree.limit() - tree.used()).unwrap();
    dispatch(&mut app);
    drop(full);
    assert_eq!(page_text(&app).trim(), "before");
    assert!(!app.current.doc.script.as_ref().unwrap().running());
}

#[test]
fn measuring_a_click_follows_the_author_style_switch() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        "<p id=t>before</p><div id=x style='width:71px'></div>
        <script>document.addEventListener('click',()=>{
            const width=document.getElementById('x').offsetWidth;
            document.getElementById('t').textContent=width===71?'author':'default'
        });</script>",
    );
    for expected in ["default", "author"] {
        key(&mut app, "F9");
        relaid(&mut app);
        dispatch(&mut app);
        assert_eq!(page_text(&app).trim(), expected);
    }
}
