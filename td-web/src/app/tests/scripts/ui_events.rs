use super::*;

fn page(markup: &str) -> App {
    let (mut app, _) = visit(true, 200, HTML, markup);
    settle(&mut app);
    drain(&mut app);
    app
}

fn drain(app: &mut App) {
    wait(app, |app| {
        app.current.task.is_none() && app.current.relayout.is_none() && !app.current.again
    });
}

#[test]
fn mouse_and_pointer_arrive_in_order_with_css_coordinates() {
    let mut app = page(
        r#"<a id=a href=/lost>over</a><p id=t>.</p>
 <script>
 const t=document.getElementById('t');
 for(const kind of ['pointerover','mouseover','pointermove','mousemove','pointerdown','mousedown','pointerup','mouseup','click']){
   document.addEventListener(kind,e=>{
     if(kind==='click')e.preventDefault();
     if(!e.isTrusted || !(e instanceof MouseEvent) || !(e instanceof UIEvent) || e.target.id!=='a' || !(e.clientX>0) || !(e.clientY>0) || e.clientY!==e.pageY)t.textContent+="bad";
     if(kind.startsWith('pointer')&&(!(e instanceof PointerEvent)||e.pointerType!=='mouse'||!e.isPrimary))t.textContent+='wrong';
     t.textContent+='|'+kind+e.buttons;
   });
 }
 </script>"#,
    );
    let at = point(&app, 0, 1);
    app.motion(Some(at));
    app.click_at(at, 5000);
    drain(&mut app);
    assert!(app.loading.is_none());
    let text = page_text(&app);
    assert!(text.contains(".|pointerover0|mouseover0|pointermove0|mousemove0|pointerdown1|mousedown1|pointerup0|mouseup0|click0"),"{text}");
}

#[test]
fn wheel_does_not_wait_and_scroll_requires_a_change() {
    let mut app = page(
        r#"<body style='height:4000px'><p id=t>.</p>
 <script>
 const t=document.getElementById("t");
 document.onwheel=e=>{if(e instanceof WheelEvent&&e.deltaMode===1&&!e.cancelable)t.textContent+="w"+e.deltaY};
 window.onscroll=e=>{if(e.target===document&&!e.cancelable)t.textContent+="s"};
 </script>"#,
    );
    app.motion(Some(point(&app, 0, 0)));
    for rows in [-3, 3] {
        app.input(Input::Wheel { rows, columns: 0 }, &mut Board::default());
        assert_eq!(app.current.view.y > 0, rows > 0);
    }
    drain(&mut app);
    let text = page_text(&app);
    assert_eq!(text.trim(), ".w-3w3s");
    let first = app.current.view.y;
    app.poll(32);
    drain(&mut app);
    assert!(app.current.view.y > first && app.current.view.y < 3 * app.pane().line);
    assert_eq!(page_text(&app).trim(), ".w-3w3ss");
    app.poll(200);
    drain(&mut app);
    assert_eq!(app.current.view.y, 3 * app.pane().line);
    assert_eq!(page_text(&app).trim(), ".w-3w3sss");
}

#[test]
fn focus_changes_are_sent_only_to_the_public_controls() {
    let mut app = page(
        r#"<input id=a><input id=b><input id=secret type=password><p id=t>.</p>
 <script>
 const t=document.getElementById('t');
 document.addEventListener("focus",e=>{if(e instanceof FocusEvent&&!e.bubbles)t.textContent+='+'+e.target.id},true);
 document.addEventListener("blur",e=>{if(e instanceof FocusEvent&&!e.bubbles)t.textContent+='-'+e.target.id},true);
 document.addEventListener("keyup",e=>{t.textContent+=e.key});
 </script>"#,
    );
    for _ in 0..3 {
        key(&mut app, "Tab");
    }
    key(&mut app, "s");
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), ".+a-a+b-b");
}

#[test]
fn listener_removal_stops_posting_pointer_tasks() {
    let mut app = page(
        r#"<p id=t>.</p><script>
 document.addEventListener("pointermove",()=>document.getElementById("t").textContent="once",{once:true});
 </script>"#,
    );
    let at = point(&app, 0, 0);
    app.motion(Some(at));
    assert!(app.current.task.is_some());
    drain(&mut app);
    assert!(page_text(&app).contains("once"));
    app.motion(Some((at.0 + 1, at.1)));
    assert!(app.current.task.is_none());
}

#[test]
fn no_listeners_no_page_key_or_motion_task() {
    let mut app = page(r#"<p>.</p><script>1</script>"#);
    app.motion(Some(point(&app, 0, 0)));
    assert!(app.current.task.is_none());
    key(&mut app, "x");
    assert!(app.current.task.is_none());
}

#[test]
fn the_release_follows_the_edit_once_and_never_crosses_a_focus_boundary() {
    let mut app = page(
        r#"<input id=q><input id=p type=password><p id=t>.</p><script>
 const t=document.getElementById('t');
 for(const k of ['keydown','keyup'])document.addEventListener(k,e=>{
   if(!(e instanceof KeyboardEvent)||!e.isTrusted)t.textContent+='bad';
   t.textContent+='|'+k+e.key+e.code+(e.repeat?'*':'');
 });
 document.oninput=e=>t.textContent+='|'+e.target.value;
 </script>"#,
    );
    key(&mut app, "Tab");
    let held = td_ui::keyboard::Held::default();
    let mut board = Board::default();
    app.physical_key(30, "q", false, held, &mut board);
    app.physical_key(30, "q", true, held, &mut board);
    app.key_released(30, held);
    app.key_released(30, held);
    drain(&mut app);
    let expected = ".|keydownqKeyA|q|keydownqKeyA*|qq|keyupqKeyA";
    assert_eq!(page_text(&app).trim(), expected);
    app.physical_key(48, "b", false, held, &mut board);
    drain(&mut app);
    key(&mut app, "Tab");
    app.key_released(48, held);
    app.physical_key(31, "s", false, held, &mut board);
    key(&mut app, "S-Tab");
    app.key_released(31, held);
    app.physical_key(
        38,
        "C-l",
        false,
        td_ui::keyboard::Held {
            control: true,
            ..held
        },
        &mut board,
    );
    app.physical_key(32, "d", false, held, &mut board);
    key(&mut app, "Escape");
    app.key_released(38, held);
    app.key_released(32, held);
    drain(&mut app);
    assert_eq!(
        page_text(&app).trim(),
        format!("{expected}|keydownbKeyB|qqb")
    );
}

#[test]
fn a_keyup_listener_alone_cannot_receive_semantic_or_cancelled_presses() {
    let mut app = page(
        r#"<p id=t>.</p><script>
 document.onkeyup=e=>document.getElementById('t').textContent+=e.key;
 </script>"#,
    );
    let held = td_ui::keyboard::Held::default();
    key(&mut app, "x");
    app.key_released(45, held);
    app.physical_key(30, "a", false, held, &mut Board::default());
    app.cancel_keys();
    app.key_released(30, held);
    app.physical_key(48, "b", false, held, &mut Board::default());
    app.key_released(48, held);
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), ".b");
}

#[test]
fn an_unobserved_click_needs_no_renderer_turn() {
    let mut app = page(r#"<p id=t>.</p><script>1</script>"#);
    app.click_at(point(&app, 0, 0), 5000);
    assert!(app.current.task.is_none());
}

#[test]
fn a_pointer_handler_can_repaint_before_release_without_losing_the_click() {
    let mut app = page(
        r#"<a href=/old id=a>link</a><p id=t>.</p><script>
        const t=document.getElementById('t');
        document.onpointerdown=()=>{t.textContent+="down";document.getElementById('a').href='/new'};
        document.onpointerup=()=>t.textContent+="up";
        document.onclick=()=>t.textContent+="click";
    </script>"#,
    );
    let at = point(&app, 0, 1);
    app.mouse(PointerPhase::Press, at, false);
    drain(&mut app);
    app.mouse(PointerPhase::Release, at, false);
    drain(&mut app);
    assert!(app.loading.is_none());
    assert!(
        page_text(&app).contains(".downupclick"),
        "{}",
        page_text(&app)
    );
}

#[test]
fn wheel_flood_is_bounded_and_takes_new_input_after_drain() {
    let mut app = page(
        r#"<body style='height:3000px'><p id=t>.</p>
    <script>let n=0;
    document.onwheel=()=>document.getElementById("t").textContent=String(++n)</script>"#,
    );
    app.motion(Some(point(&app, 0, 0)));
    for _ in 0..70 {
        app.input(
            Input::Wheel {
                rows: -1,
                columns: 0,
            },
            &mut Board::default(),
        );
    }
    assert!(
        app.status_text().contains("events omitted"),
        "{}",
        app.status_text()
    );
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), "65");
    app.input(
        Input::Wheel {
            rows: -1,
            columns: 0,
        },
        &mut Board::default(),
    );
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), "66");
}

#[test]
fn dragging_from_the_toolbar_does_not_send_page_motion() {
    let mut app = page(
        r#"<p id=t>.</p><script>
        document.onpointermove=()=>document.getElementById("t").textContent="drag";
    </script>"#,
    );
    let at = point(&app, 0, 0);
    app.mouse(PointerPhase::Press, (1, 1), false);
    app.mouse(PointerPhase::Move, at, false);
    app.mouse(PointerPhase::Release, at, false);
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), ".");
}

#[test]
fn the_key_queue_drains_after_a_once_listener_is_removed() {
    let mut app = page(
        r#"<body style='height:8000px'><p id=t>.</p><script>
        document.addEventListener("keydown",e=>{
            e.preventDefault();
            document.getElementById("t").textContent+="once";
        },{once:true});
    </script>"#,
    );
    for _ in 0..33 {
        key(&mut app, "Down");
    }
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), ".once");
    assert!(app.current.view.y > 0);
}

#[test]
fn a_press_cannot_rebase_a_relative_link_before_release() {
    for change in ["pushState", "replaceState"] {
        let (mut app, table) = visit(
            true,
            200,
            HTML,
            &format!(
                r#"<a href=next>go</a><p id=t>.</p>
            <script>
            document.onpointerdown=()=>history.{change}(null,"","/other/");
            document.onclick=()=>document.getElementById("t").textContent+="clicked";
            </script>"#
            ),
        );
        let at = point(&app, 0, 0);
        app.mouse(PointerPhase::Press, at, false);
        drain(&mut app);
        assert!(app.address.text().contains("/other/"));
        app.mouse(PointerPhase::Release, at, false);
        drain(&mut app);
        assert!(app.loading.is_none(), "{change}");
        assert!(page_text(&app).contains("clicked"));
        assert_eq!(table.urls(), [HERE]);
    }
}

#[test]
fn a_queued_mouse_notice_waits_out_a_prompt_menu_or_navigation() {
    for block in ["prompt", "menu", "loading"] {
        let mut app = page(
            r#"<p id=t>here</p><script>
            document.onpointerdown=()=>{};
            document.onmousedown=()=>document.getElementById("t").textContent="down";
            document.onmousemove=()=>document.getElementById("t").textContent="motion";
            document.onwheel=()=>document.getElementById("t").textContent="wheel";
        </script>"#,
        );
        let at = point(&app, 0, 1);
        app.mouse(PointerPhase::Press, at, false);
        drained(&app.renderer);
        app.settle_task();
        assert!(app.current.task.is_none());
        match block {
            "prompt" => {
                app.current.pending = Some((Pending::Resend(Motion::Reload), RESEND_PROMPT));
                app.message = Some(Cow::Borrowed(RESEND_PROMPT));
            }
            "menu" => {
                app.open_menu();
                assert!(app.menu.is_some())
            }
            _ => {
                app.open("https://example.org/other");
                assert!(app.loading.is_some())
            }
        }
        app.motion(Some(at));
        app.page_wheel(1, 0);
        app.mouse_released(None);
        app.observe_input();
        assert!(app.current.task.is_none(), "{block}");
        if block == "loading" {
            app.end_loading();
        } else {
            app.poll(0);
        }
        assert!(
            app.current.doc.script.as_ref().unwrap().running(),
            "{block}"
        );
        app.menu = None;
        app.let_pending_go();
        drain(&mut app);
        assert_eq!(page_text(&app).trim(), "down", "{block}");
    }
}

#[test]
fn a_drag_cannot_reuse_a_text_anchor_after_publication() {
    let mut app = page(
        r#"<p id=t>first</p><p>second</p><script>
        document.onpointerdown=()=>{document.getElementById("t").textContent="replacement"};
    </script>"#,
    );
    let start = point(&app, 0, 2);
    app.mouse(PointerPhase::Press, start, false);
    drain(&mut app);
    let end = point(&app, 1, 4);
    app.mouse(PointerPhase::Move, end, false);
    app.mouse(PointerPhase::Release, end, false);
    assert!(app.current.view.selection.is_none());
}

#[test]
fn hover_does_not_remember_a_target_from_before_an_unwatched_move() {
    let mut app = page(
        r#"<p id=a>first</p><p id=b>second</p><p id=t>.</p>
        <script>
        document.addEventListener("mousemove",()=>{},{once:true});
        document.onkeydown=()=>{document.onmouseout=e=>document.getElementById("t").textContent=e.target.id};
        </script>"#,
    );
    app.motion(Some(point(&app, 0, 1)));
    drain(&mut app);
    app.motion(Some(point(&app, 1, 1)));
    assert!(app.current.task.is_none());
    key(&mut app, "x");
    drain(&mut app);
    app.motion(Some(point(&app, 2, 0)));
    drain(&mut app);
    assert!(page_text(&app).trim().ends_with('b'), "{}", page_text(&app));
}

#[test]
fn a_click_that_gives_the_window_focus_has_its_own_point_and_default() {
    let mut app = page(
        r#"<p id=a>first</p><input id=q><p id=t>.</p>
        <script>
        const t=document.getElementById("t");
        let y=0;
        document.addEventListener("pointerdown",e=>{y=e.clientY;t.textContent="changed"},{once:true});
        document.onclick=e=>{if(e.clientY<=y || e.shiftKey || e.ctrlKey)e.preventDefault()};
        </script>"#,
    );
    let first = point(&app, 0, 1);
    app.mouse(PointerPhase::Press, first, true);
    drain(&mut app);
    assert!(page_text(&app).contains("changed"));
    app.mouse(PointerPhase::Release, first, true);
    drain(&mut app);
    let input = by_id(&app, "q");
    let second = on_control(&app, input);
    app.input(Input::Focus(false), &mut Board::default());
    app.mouse(PointerPhase::Press, second, false);
    app.input(Input::Focus(true), &mut Board::default());
    app.mouse(PointerPhase::Release, second, false);
    drain(&mut app);
    assert_eq!(app.focused(), Some(input));
}

#[test]
fn losing_the_window_drops_a_waiting_click_and_pauses_notices() {
    for reason in ["blur", "menu", "navigation"] {
        let mut app = page(
            r#"<p id=t>here</p><script>
            const t=document.getElementById("t");
            document.onpointerdown=()=>{};
            document.onmousedown=()=>t.textContent+="down";
            document.onmouseup=()=>t.textContent+="up";
            document.onclick=()=>t.textContent+="click";
        </script>"#,
        );
        app.click_at(point(&app, 0, 1), 5000);
        assert!(app.current.task.is_some());
        match reason {
            "blur" => {
                app.input(Input::Focus(false), &mut Board::default());
            }
            "menu" => {
                app.open_menu();
                assert!(app.menu.is_some())
            }
            _ => {
                app.open("https://example.org/y");
                assert!(app.loading.is_some())
            }
        }
        drained(&app.renderer);
        app.settle_task();
        assert!(app.current.task.is_none(), "{reason}");
        if reason == "navigation" {
            app.end_loading();
        } else {
            app.menu = None;
            app.input(Input::Focus(true), &mut Board::default());
        }
        drain(&mut app);
        assert_eq!(
            page_text(&app).trim(),
            if reason == "navigation" {
                "here"
            } else {
                "heredownup"
            },
            "{reason}"
        );
    }
}
