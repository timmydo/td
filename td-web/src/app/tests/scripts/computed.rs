use super::*;

#[test]
fn css_controls_follow_script_changes_and_withhold_private_values() {
    let (app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html>
        <style>
            #b:enabled ~ #out {font-size:14px}
            #b:disabled ~ #out {font-size:18px}
            #q:placeholder-shown ~ #out {padding-left:6px}
            #q:not(:placeholder-shown) ~ #out {padding-left:9px}
            #p:placeholder-shown ~ #out, #s:placeholder-shown ~ #out,
            a:visited ~ #out {display:none}
        </style>
        <button id=b type=button>Go</button><input id=q placeholder=q>
        <input type=password id=p placeholder=p>
        <input type=password value=private id=s placeholder=s>
        <a href=/>link</a><div id=out>before</div>
        <script>
        const get=id=>document.getElementById(id);
        const b=get('b'), q=get('q'), out=get('out');
        const first=getComputedStyle(out).fontSize;
        b.disabled=true;
        const second=getComputedStyle(out).fontSize;
        const start=getComputedStyle(out).paddingLeft;
        q.value='typed';
        out.textContent=[first,second,start,getComputedStyle(out).paddingLeft].join('/');
        </script>"#,
    );
    let text = page_text(&app);
    assert!(text.contains("14px/18px/6px/9px"), "{text}");
}

#[test]
fn used_dimensions_follow_the_css_box_and_layout() {
    let (app, table) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html>
        <style>
            body{margin:0}
            #parent{width:300px}
            #child{width:50%;height:35px;padding:1% 4px 5px 6px;border:2px solid;margin:7px auto 3% 10px}
        </style>
        <div id=parent><div id=child></div></div><p id=output>.</p>
        <script>
            let x=document.getElementById("child"), get=()=>getComputedStyle(x);
            const before=get(), width=before.width, height=before.height;
            const p=[before.paddingTop,before.paddingRight,before.paddingBottom,before.paddingLeft].join(',');
            const m=[before.marginTop,before.marginRight,before.marginBottom,before.marginLeft].join(',');
            x.style.boxSizing='border-box';
            x.style.width='75%';
            const after=get();
            document.getElementById("output").textContent=[width,height,p,m,after.width,after.height,x.offsetWidth].join('/');
        </script>"#,
    );
    assert_eq!(
        page_text(&app).trim(),
        "150px/35px/3px,4px,5px,6px/7px,126px,9px,10px/225px/35px/225"
    );
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn hidden_or_detached_nodes_have_no_retained_declaration() {
    let (app, _) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html><p id=t>before</p>
        <div id=x style="width:101px"></div><script>
        const x=document.getElementById('x'),style=getComputedStyle(x);
        if(!style.length || style.width!=='101px')throw 1;
        x.style.display='none';
        if(style.length || style.width!=='')throw 2;
        x.style.display='block';
        if(style.width!=='101px')throw 3;
        x.remove();
        if(style.length || style.width!=='')throw 4;
        document.getElementById('t').textContent='done';
        </script>"#,
    );
    assert_eq!(page_text(&app).trim(), "done");
}

#[test]
fn inline_boxes_get_computed_values_and_inherit_changes() {
    let (app, _) = visit(
        true,
        200,
        HTML,
        r#"<div id=parent style="font-size:14px"><span id=x style="margin-top:8px;padding-left:3px">old</span></div>
        <script>
        let x=document.getElementById('x'),first=getComputedStyle(x).fontSize;
        document.getElementById('parent').style.fontSize='24px';
        let next=getComputedStyle(x);
        x.textContent=[first,next.fontSize,next.display,next.width,next.marginTop,next.paddingLeft].join('/');
        </script>"#,
    );
    assert_eq!(page_text(&app).trim(), "14px/24px/inline/auto/8px/3px");
}

#[test]
fn inapplicable_table_edges_return_computed_values() {
    let (app, _) = visit(
        true,
        200,
        HTML,
        r#"<p id=t>before</p>
        <table style="padding-top:15px;border-collapse:collapse">
        <tr style="margin-left:7px;padding-top:13px"><td style="margin-right:11px;padding-left:9px"></td></tr></table>
        <script>
        const row=getComputedStyle(document.querySelector('tr')),cell=getComputedStyle(document.querySelector('td'));
        const table=getComputedStyle(document.querySelector('table'));
        document.getElementById('t').textContent=[row.marginLeft,row.paddingTop,cell.marginRight,cell.paddingLeft,table.paddingTop].join('/');
        </script>"#,
    );
    assert_eq!(page_text(&app).trim(), "7px/13px/11px/9px/15px");
}

fn fixture(rows: usize) -> Arc<Table> {
    fixture_order(rows, false)
}

fn fixture_order(rows: usize, final_read: bool) -> Arc<Table> {
    let content = "<div class='row'>item</div>".repeat(rows);
    let markup = format!(
        "<!doctype html><link rel=stylesheet href='/app.css'>
        <div id=toggle>loading</div><main>{content}</main>
        <script type=module src='/app.js'></script>"
    );
    let script = format!(
        r#"
            import {{next}} from './state.js';
            const toggle=document.getElementById('toggle');
            toggle.textContent='ready';
            toggle.addEventListener('click',()=>{{
                const active=next();toggle.classList.toggle('open',active);
                if ({final_read}) toggle.textContent=active?'open 174':'closed 112';
                const style=getComputedStyle(toggle);
                const actual=toggle.getBoundingClientRect().width;
                if(style.width!==actual+'px' || actual!==(active?174:112)) {{
                    toggle.textContent='wrong width';
                    throw 1;
                }}
                if (!{final_read}) toggle.textContent=active?'open '+actual:'closed '+actual;
            }});
        "#
    );
    Arc::new(
        site()
            .page(HERE, "text/html", &markup)
            .page("https://example.org/app.js", "text/javascript", &script)
            .page(
                "https://example.org/state.js",
                "text/javascript",
                "let active=false; export function next(){active=!active;return active}",
            )
            .sheet(
                "https://example.org/app.css",
                "#toggle{width:112px}#toggle.open{width:174px}.row{padding:3px}",
            ),
    )
}

fn load(app: &mut App) {
    app.script = true;
    app.open(HERE);
    settle(app);
    relaid(app);
}

#[test]
fn measured_layout_in_a_module_matches_the_linked_sheet() {
    for final_read in [false, true] {
        let table = fixture_order(8, final_read);
        let mut app = app_over(table.clone());
        load(&mut app);
        assert!(page_text(&app).starts_with("ready"));
        for result in ["open 174", "closed 112"] {
            dispatch(&mut app);
            assert!(page_text(&app).starts_with(result), "{}", page_text(&app));
        }
        assert_eq!(
            table.urls(),
            [
                HERE,
                "https://example.org/app.js",
                "https://example.org/state.js",
                "https://example.org/app.css"
            ]
        );
    }
}

pub(super) fn poll_until_idle(app: &mut App) {
    let deadline = Instant::now() + WAIT;
    loop {
        app.poll(0);
        if app.loading.is_none()
            && app.current.task.is_none()
            && app.current.relayout.is_none()
            && !app.current.again
        {
            return;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

/// Local responses and the browser poll loop. Excludes app
/// construction and compositor paint. Reports wall time through layout.
#[test]
#[ignore = "host measurement: run alone, release build"]
fn measure_script_application() {
    for rows in [32, 1024] {
        let mut navigation = [Duration::ZERO; 20];
        let mut click = [Duration::ZERO; 20];
        for (start, edit) in navigation.iter_mut().zip(click.iter_mut()) {
            let mut app = app_over(fixture(rows));
            app.script = true;
            let before = Instant::now();
            app.open(HERE);
            poll_until_idle(&mut app);
            *start = before.elapsed();
            assert!(page_text(&app).starts_with("ready"));
            let at = point(&app, 0, 1);
            let before = Instant::now();
            app.click_at(at, 5000);
            poll_until_idle(&mut app);
            *edit = before.elapsed();
            assert!(page_text(&app).starts_with("open 174"));
        }
        navigation.sort_unstable();
        click.sort_unstable();
        println!(
            "{rows} rows, 20 samples, p50 / p95 navigation {:.2?} / {:.2?}, click {:.2?} / {:.2?}",
            navigation[9], navigation[18], click[9], click[18]
        );
    }
}

#[test]
#[ignore = "host measurement: run alone, release build"]
fn measure_final_read() {
    for rows in [32, 1024] {
        let mut times = [[Duration::ZERO; 2]; 20];
        for (sample, pair) in times.iter_mut().enumerate() {
            for turn in 0..2 {
                let order = (sample + turn) % 2;
                let mut app = app_over(fixture_order(rows, order == 1));
                app.script = true;
                app.open(HERE);
                poll_until_idle(&mut app);
                let at = point(&app, 0, 1);
                let before = Instant::now();
                app.click_at(at, 5000);
                poll_until_idle(&mut app);
                pair[order] = before.elapsed();
                assert!(page_text(&app).starts_with("open 174"));
            }
        }
        for order in [0, 1] {
            let mut t = times.map(|pair| pair[order]);
            t.sort_unstable();
            println!(
                "{rows} rows, final read {}, 20 clicks, p50 / p95 {:.2?} / {:.2?}",
                order == 1,
                t[9],
                t[18]
            );
        }
    }
}
