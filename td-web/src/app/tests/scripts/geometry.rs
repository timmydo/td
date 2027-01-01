use super::*;

#[test]
fn projection_membership_follows_edits_and_shadow_hosts() {
    let (app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html>
        <svg id=chart style="display:block;width:93px;height:21px"></svg>
        <div id=h></div><p id=t>before</p>
        <script>
            const chart=document.getElementById("chart");
            const child=document.createElement("div");
            child.style.width="71px";
            chart.appendChild(child);
            if(chart.offsetWidth!==93 || child.offsetWidth || getComputedStyle(child).length)throw 1;
            const root=document.getElementById("h").attachShadow({mode:"open"});
            root.appendChild(child);
            if(child.offsetWidth!==71 || !getComputedStyle(child).length)throw 2;
            chart.appendChild(child);
            if(child.offsetWidth || getComputedStyle(child).length)throw 3;
            document.getElementById("t").textContent="done";
        </script>"#,
    );
    assert_eq!(page_text(&app).trim(), "done");
}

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

fn observed(app: &mut App, expected: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        app.poll(0);
        if app.current.task.is_none()
            && app.timer_wait().is_none()
            && app.current.relayout.is_none()
            && !app.current.again
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "observation never settled: {}",
            page_text(app)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        page_text(app).contains(expected),
        "{expected} in {}",
        page_text(app)
    );
}

#[test]
fn element_scroll_wakes_intersections_without_a_dom_edit() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html><body style="margin:0">
        <div id=q style="overflow:auto;width:100px;height:40px">
        <div style="height:100px"></div><div id=x style="width:20px;height:20px"></div></div>
        <p id=t>.</p>
        <script>
        const x=document.getElementById('x'),t=document.getElementById('t');
        new IntersectionObserver(([e])=>{t.textContent+=e.isIntersecting?'in':'out'}).observe(x);
        </script>"#,
    );
    observed(&mut app, "out");
    for (delta, log) in [(100., "outin"), (-100., "outinout")] {
        let node = by_id(&app, "q");
        let shown = app.current.inner.shown.as_mut().unwrap();
        let at = shown.geometry_of(node).unwrap();
        assert!(shown.scroll_box(at, 0., delta));
        observed(&mut app, log);
        assert_eq!(app.current.view.y, 0);
    }
}

#[test]
fn resize_observations_follow_layout_and_reentrant_style_changes() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html><body style="margin:0">
    <p id=t>waiting</p>
    <div id=x style="width:30px;height:20px;padding:4px;border:2px solid"></div>
    <script>
    const x=document.getElementById('x'),t=document.getElementById('t');
    let log='';
    const obs=new ResizeObserver(([e],o)=>{
        log+=e.contentRect.width+'/'+e.contentRect.x+'/'+e.borderBoxSize[0].inlineSize+' ';
        t.textContent=log;
        if(e.contentRect.width===30)x.style.width='50px';
    });
    obs.observe(x);
    document.addEventListener('click',()=>{x.style.width='60px';x.style.width='70px'});
    </script>"#,
    );
    observed(&mut app, "30/4/42 50/4/62");
    dispatch(&mut app);
    observed(&mut app, "30/4/42 50/4/62 70/4/82");
}

#[test]
fn observations_yield_to_ready_timers_even_after_slow_polls() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<div id=x style="width:30px;height:20px"></div><p id=t>waiting</p>
    <script>
    const x=document.getElementById('x'),t=document.getElementById('t');
    let count=0;
    const o=new ResizeObserver(()=>{
        if(++count===1)setTimeout(()=>{o.disconnect();t.textContent='timer '+count},0);
        x.style.width=(30+count)+'px';
    });
    o.observe(x);
    </script>"#,
    );
    for _ in 0..5 {
        drained(&app.renderer);
        std::thread::sleep(Duration::from_millis(20));
        app.poll(0);
        if page_text(&app).contains("timer") {
            break;
        }
    }
    assert_eq!(page_text(&app).trim(), "timer 1");
}

#[test]
fn translating_a_half_clipped_target_and_edge_contact_keeps_thresholds() {
    for (start, end, width, double) in [
        ("0", "262144", "30.3", "60.6"),
        ("0.0625", "40.0625", "22.1", "44.2"),
    ] {
        let (mut app, _) = visit(
            true,
            200,
            HTML,
            &r#"<!doctype html><body style="margin:0">
    <p id=t>waiting</p>
    <div id=p style="margin-left:STARTpx;width:30.3px;border-right:2px solid;overflow:hidden">
        <div id=x style="width:60.6px;height:20px"></div>
        <div id=y style="margin-left:30.3px;width:20px;height:20px"></div>
    </div>
    <script>
    const t=document.getElementById('t');
    let count=0;
    new IntersectionObserver(([e])=>{
        t.textContent+=' x'+Math.round(e.intersectionRatio*100)+' count '+(++count);
    },{rootMargin:"300000px",threshold:.5}).observe(document.getElementById('x'));
    new IntersectionObserver(([e])=>{
        t.textContent+=' y'+e.isIntersecting;
    },{rootMargin:"300000px"}).observe(document.getElementById('y'));
    document.addEventListener("click",()=>{
        document.getElementById('p').style.marginLeft='262144px';
        t.textContent='moved';
    });
    </script>"#
                .replace("STARTpx", &format!("{start}px"))
                .replace("262144px", &format!("{end}px"))
                .replace("30.3px", &format!("{width}px"))
                .replace("60.6px", &format!("{double}px")),
        );
        observed(&mut app, "x50 count 1 ytrue");
        dispatch(&mut app);
        observed(&mut app, "moved");
        assert_eq!(page_text(&app).trim(), "moved");
    }
}

#[test]
fn translating_a_fractional_overflow_clip_preserves_full_intersection() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html><body style="margin:0">
    <p id=t>waiting</p>
    <div id=p style="width:30.1px;overflow:hidden">
        <div id=x style="width:30.1px;height:20px"></div>
    </div>
    <script>
    const t=document.getElementById('t');
    let count=0;
    new IntersectionObserver(([e])=>{
        t.textContent='ratio '+e.intersectionRatio+' count '+(++count);
    },{threshold:1}).observe(document.getElementById('x'));
    document.addEventListener("click",()=>{
        document.getElementById('p').style.marginLeft='40px';
        t.textContent='moved';
    });
    </script>"#,
    );
    observed(&mut app, "ratio 1 count 1");
    dispatch(&mut app);
    observed(&mut app, "moved");
}

#[test]
fn intersection_observations_account_for_overflow_and_hidden_targets() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html>
    <div style="height:10px;width:20px;overflow:hidden">
        <div id=x style="width:40px;height:20px"></div>
    </div>
    <div id=y style="display:none">hidden</div>
    <p id=t>waiting</p>
    <script>
    const o=new IntersectionObserver(([x,y],obs)=>{
        document.getElementById('t').textContent=x.intersectionRatio+'/'+y.isIntersecting;
        obs.disconnect();
    });
    o.observe(document.getElementById('x'));
    o.observe(document.getElementById('y'));
    </script>"#,
    );
    observed(&mut app, "0.25/false");
    assert!(!app.current.doc.script.as_ref().unwrap().watch.active);
}

#[test]
fn viewport_observations_resume_on_scroll_and_resize_without_idle_timers() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html><body style="margin:0">
    <p id=t>waiting</p><div style="height:850px"></div>
    <div id=x style="height:50px;width:50%"></div><div style="height:900px"></div>
    <script>
    const x=document.getElementById('x'),t=document.getElementById('t');
    let log='';
    new IntersectionObserver(([e])=>{
        log+=e.isIntersecting?'in ':'out ';
        t.textContent=log;
    }).observe(x);
    new ResizeObserver(([e])=>{
        log+='width'+e.contentRect.width+' ';
        t.textContent=log;
    }).observe(x);
    </script>"#,
    );
    observed(&mut app, "out width");
    app.scroll(40);
    observed(&mut app, "in");
    resize(&mut app, 960);
    observed(&mut app, "in width");
    app.scroll(-40);
    observed(&mut app, "out");
    assert_eq!(page_text(&app).matches("out").count(), 2);
}
