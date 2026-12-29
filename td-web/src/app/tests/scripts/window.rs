use super::*;
mod click;
mod scroll;

fn done(app: &mut App) {
    wait(app, |app| {
        app.current.task.is_none() && app.current.relayout.is_none() && !app.current.again
    });
}

#[test]
fn search_field_takes_focus_and_sees_it_in_the_next_turn() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <p id=t>.</p><input type=search id=q><script>
        const q=document.getElementById('q');
        q.onfocus=()=>{document.getElementById('t').textContent+=document.activeElement.id};
        q.focus();
        </script>"#,
    );
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    assert_eq!(page_text(&app).trim(), ".q");
    key(&mut app, "x");
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "x");
}

#[test]
fn blur_releases_only_the_requested_editor() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <input id=q><input id=r><script>
        const q=document.getElementById("q"),r=document.getElementById("r");
        q.onfocus=()=>{r.blur();setTimeout(()=>q.blur(),0)};
        q.onblur=()=>document.title=document.activeElement.tagName;
        </script>"#,
    );
    key(&mut app, "Tab");
    wait(&mut app, |app| {
        app.current.task.is_none() && app.timer_wait().is_none()
    });
    assert_eq!(app.focused(), None);
    assert!(app.current.field.is_none());
    assert_eq!(app.current.doc.title.as_deref(), Some("BODY"));
}

#[test]
fn a_focus_request_cannot_redirect_password_typing() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<p id=t>.</p><input type=password id=p><input id=q>
        <script>
        document.onwheel=()=>{
          document.getElementById("t").textContent=document.activeElement.tagName;
          document.getElementById("q").focus();
        };
        document.onkeydown=e=>document.getElementById("t").textContent+=e.key;
        </script>"#,
    );
    key(&mut app, "Tab");
    key(&mut app, "a");
    app.motion(Some(point(&app, 0, 0)));
    app.input(
        Input::Wheel {
            rows: 1,
            columns: 0,
        },
        &mut Board::default(),
    );
    done(&mut app);
    key(&mut app, "b");
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "p")));
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "ab");
    assert_eq!(page_text(&app).trim(), "BODY");
}

#[test]
fn page_scroll_changes_first_then_notifies_in_css_pixels() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<body style="height:4000px">
        <p id=t>.</p><script>
        window.onscroll=()=>{
           document.getElementById("t").textContent+=":"+Math.round(scrollY);
           if(scrollY<200)scrollBy(0,125);
        };
        window.scrollTo({top:135});
        </script>"#,
    );
    done(&mut app);
    let dy = app.current.view.y as f64 / app.pane().density();
    assert!((dy - 260.).abs() <= 1., "{dy}");
    assert_eq!(page_text(&app).trim(), ".:135:260");
}

#[test]
fn scroll_into_view_runs_against_the_published_layout() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<div id=a></div><p id=t>end</p>
        <script>
        document.getElementById("a").style.height="3000px";
        document.getElementById("t").scrollIntoView(false);
        </script>"#,
    );
    done(&mut app);
    assert!(app.current.view.y > 0);
}

#[test]
fn prevented_focus_scroll_leaves_the_page_in_place() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<div style="height:3000px"></div><input id=q>
        <script>document.getElementById("q").focus({preventScroll:true});</script>"#,
    );
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    assert_eq!(app.current.view.y, 0);
}

#[test]
fn later_input_beats_a_timer_even_when_focus_returns() {
    for action in ["address", "tab", "wheel", "focus"] {
        let (mut app, _) = visit(
            true,
            200,
            HTML,
            r#"
            <p id=t>.</p><input id=q><div style="height:4000px"></div>
            <script>
            setTimeout(()=>{
                document.getElementById("q").focus();
                window.scrollTo(0,1600);
                document.getElementById("t").textContent="ran";
            },0);
            </script>"#,
        );
        assert!(app.current.task.is_some());
        match action {
            "address" => {
                key(&mut app, "C-l");
                key(&mut app, "Escape");
            }
            "tab" => {
                key(&mut app, "C-t");
                key(&mut app, "C-1");
            }
            "wheel" => {
                app.input(
                    Input::Wheel {
                        rows: 1,
                        columns: 0,
                    },
                    &mut Board::default(),
                );
            }
            _ => {
                app.input(Input::Focus(false), &mut Board::default());
                app.input(Input::Focus(true), &mut Board::default());
            }
        }
        let expected = app.current.view.y;
        done(&mut app);
        assert!(app.current.field.is_none(), "{action}");
        assert_eq!(app.current.view.y, expected, "{action}");
        // Leaving the tab cancels its in-flight task.
        assert_eq!(page_text(&app).contains("ran"), action != "tab", "{action}");
    }
}

#[test]
fn focus_requires_a_public_target_in_the_published_ring() {
    for change in [
        "q.disabled=true",
        "q.style.display='none'",
        "q.remove()",
        "q.outerHTML='<input id=q type=password>'",
    ] {
        let (mut app, _) = visit(
            true,
            200,
            HTML,
            &format!(
                r#"<input id=q><p id=t>.</p>
            <script>
            const q=document.getElementById("q");
            setTimeout(()=>{{
                q.focus();
                {change};
                document.getElementById("t").textContent="ran";
            }},0);
            </script>"#
            ),
        );
        done(&mut app);
        assert_eq!(app.focused(), None, "{change}");
        assert!(page_text(&app).contains("ran"), "{change}");
    }
}

#[test]
fn scripted_focus_drops_the_release_of_a_held_key() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <input id=q><p id=t>.</p><script>
        document.onkeydown=e=>{e.preventDefault();document.getElementById("q").focus()};
        document.onkeyup=()=>document.getElementById("t").textContent="released";
        </script>"#,
    );
    let held = td_ui::keyboard::Held::default();
    app.physical_key(30, "a", false, held, &mut Board::default());
    done(&mut app);
    app.key_released(30, held);
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    assert_eq!(page_text(&app).trim(), ".");
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "");
}

#[test]
fn a_clicked_paragraph_can_focus_a_search_field_without_following_a_synthetic_link() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
        <p id=t>here</p><a href="/never" id=link>link</a><input id=q>
        <script>
        const link=document.getElementById("link");
        link.onclick=e=>{if(!e.isTrusted)document.getElementById("q").focus()};
        document.getElementById("t").onclick=()=>link.click();
        </script>"#,
    );
    dispatch(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn scrolling_uses_page_pixels_with_zoom_and_fixed_boxes_unpinned() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <body style="height:5000px"><p id=t>here</p><script>
        document.onclick=()=>window.scroll(0,400);
        window.onscroll=()=>{document.getElementById('t').textContent=String(Math.round(window.pageYOffset))};
        </script>"#,
    );
    key(&mut app, "C-+");
    relaid(&mut app);
    app.current.view.fixed_scrolls = true;
    dispatch(&mut app);
    done(&mut app);
    assert_eq!(
        app.current.view.y,
        (400.0 * app.pane().density()).round() as i64
    );
    assert_eq!(page_text(&app).trim(), "400");
}

#[test]
fn a_page_cannot_intercept_a_key_while_the_address_row_owns_focus() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<input id=q><p id=t>.</p>
        <script>
        document.onwheel=()=>{
           document.getElementById("q").focus();
           document.getElementById("t").textContent="ran";
        };
        document.onkeydown=e=>document.getElementById("t").textContent+=e.key;
        </script>"#,
    );
    key(&mut app, "C-l");
    app.motion(Some(point(&app, 0, 0)));
    app.input(
        Input::Wheel {
            rows: 1,
            columns: 0,
        },
        &mut Board::default(),
    );
    done(&mut app);
    key(&mut app, "z");
    done(&mut app);
    assert_eq!(app.focus, Focus::Address);
    assert!(app.current.field.is_none());
    assert_eq!(page_text(&app).trim(), "ran");
}

#[test]
fn a_search_button_can_focus_its_public_box_but_a_password_click_cannot() {
    for target in [
        "<button id=b type=button>Search</button>",
        "<input id=b type=password>",
    ] {
        let (mut app, _) = visit(
            true,
            200,
            HTML,
            &format!(
                r#"{target}<input id=q><p id=t>.</p>
            <script>
            document.getElementById('b').onclick=()=>document.getElementById('q').focus();
            </script>"#
            ),
        );
        let button = by_id(&app, "b");
        let at = on_control(&app, button);
        app.click_at(at, 5000);
        done(&mut app);
        let expected = if target.starts_with("<button") {
            by_id(&app, "q")
        } else {
            button
        };
        assert_eq!(app.focused(), Some(expected), "{target}");
    }
}

#[test]
fn a_wheel_during_a_request_keeps_its_own_scroll() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <p id=t>.</p><div style="height:4000px"></div>
        <script>
        document.onkeydown=()=>{
            window.scrollTo(0,1e250);
            document.getElementById("t").textContent="ran";
        };
        </script>"#,
    );
    key(&mut app, "a");
    assert!(app.current.task.is_some());
    app.input(
        Input::Wheel {
            rows: 2,
            columns: 0,
        },
        &mut Board::default(),
    );
    let y = app.current.view.y;
    assert!(y > 0);
    done(&mut app);
    assert_eq!(app.current.view.y, y);
    assert!(page_text(&app).contains("ran"));
    key(&mut app, "b");
    done(&mut app);
    let mut bottom = View::default();
    bottom.end(app.current.shown().unwrap(), &app.pane());
    assert_eq!(app.current.view.y, bottom.y);
}

#[test]
fn a_draft_invitation_holds_focus_against_a_pointer_listener() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <input id=q><input id=r><p>move</p>
        <script>document.onpointermove=()=>document.getElementById("r").focus()</script>"#,
    );
    key(&mut app, "Tab");
    key(&mut app, "C-M-y");
    assert!(app.draft_status().is_some(), "{}", app.status_text());
    let at = on_control(&app, by_id(&app, "r"));
    app.motion(Some(at));
    assert!(app.current.task.is_some());
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    assert!(app.draft_status().is_some());
}

#[test]
fn a_public_edit_keeps_the_key_and_the_handlers_requests() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <input id=q><input id=r><p id=t>.</p><div style="height:3000px"></div>
        <script>
        document.onkeydown=()=>{
            document.getElementById("r").focus();
            window.scrollTo(0,200);
        };
        document.oninput=e=>document.getElementById("t").textContent=e.target.id+e.target.value;
        </script>"#,
    );
    key(&mut app, "Tab");
    key(&mut app, "x");
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "r")));
    assert!(page_text(&app).contains("qx"), "{}", page_text(&app));
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "");
    assert_eq!(
        app.current.view.y,
        (200. * app.pane().density()).round() as i64
    );
}

fn replacing_editor(event: &str, mutation: &str, tag: &str) {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        &format!(
            r#"{tag}<input id=r><div style="height:3000px"></div>
    <script>
    const q=document.getElementById('q');
    const move=()=>{{
        {mutation};
        document.getElementById('r').focus();
        scrollTo(0,190);
    }};
    q.on{event}=e=>{{ e.preventDefault(); if(e.type==='focus') setTimeout(move,0); else move() }};
    </script>"#
        ),
    );
    key(&mut app, "Tab");
    if event != "focus" {
        key(&mut app, "x");
    }
    wait(&mut app, |app| {
        app.current.task.is_none() && app.timer_wait().is_none()
    });
    let target = by_id(&app, "r");
    assert_eq!(app.focused(), Some(target));
    let editor = app.current.field.as_ref().unwrap();
    assert_eq!(editor.node, target);
    assert_eq!(editor.entry.text(), "");
    assert_eq!(
        app.current.view.y,
        (190. * app.pane().density()).round() as i64
    );
}

#[test]
fn input_can_disable_its_own_editor_and_move_on() {
    replacing_editor("input", "q.disabled=true", "<input id=q>");
}

#[test]
fn timer_can_hide_the_focused_editor_and_move_on() {
    replacing_editor("focus", "q.style.display='none'", "<input id=q>");
}

#[test]
fn keydown_can_disable_its_editor_and_move_on() {
    replacing_editor("keydown", "q.disabled=true", "<input id=q>");
}

#[test]
fn keydown_can_remove_the_focused_link_and_move_on() {
    replacing_editor("keydown", "q.remove()", "<a href=/ id=q>link</a>");
}

#[test]
fn a_sticky_target_follows_the_scroll_caused_by_focus() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<body style="margin:0">
        <div style="position:sticky;top:0;height:30px" id=t>title</div>
        <div style="height:2500px"></div><input id=q>
        <script>document.getElementById('q').focus();
        document.getElementById('t').scrollIntoView();</script>"#,
    );
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    assert!(app.current.view.y > 0);
}

#[test]
fn a_button_may_disable_itself_and_still_open_a_search_box() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <button id=b type=button>Search</button><input id=q>
        <script>
        const b=document.getElementById("b");
        b.onclick=()=>{b.disabled=true;document.getElementById("q").focus()};
        </script>"#,
    );
    app.click_at(on_control(&app, by_id(&app, "b")), 5000);
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
}

#[test]
fn an_ineligible_request_does_not_displace_a_pending_focus() {
    for later in [
        "document.body.focus()",
        "document.getElementById('r').blur()",
    ] {
        let (mut app, _) = visit(
            true,
            200,
            HTML,
            &format!(
                r#"<input id=q><input id=r>
            <script>document.getElementById('q').focus();{later}</script>"#
            ),
        );
        done(&mut app);
        assert_eq!(app.focused(), Some(by_id(&app, "q")), "{later}");
    }
}

#[test]
fn blurring_an_unfocused_element_does_not_block_the_active_one() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<input id=q><input id=r>
        <script>
        const q=document.getElementById("q"), r=document.getElementById("r");
        q.onfocus=()=>{r.blur(); q.blur()};
        </script>"#,
    );
    key(&mut app, "Tab");
    done(&mut app);
    assert_eq!(app.focused(), None);
    assert!(app.current.field.is_none());
}

#[test]
fn a_plain_click_can_leave_an_editor_and_focus_another_without_a_dom_edit() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<p>go</p><input id=q><input id=r><div style="height:2000px"></div>
        <script>
        document.onclick=()=>{ document.getElementById("r").focus(); scrollTo(0,100) };
        </script>"#,
    );
    key(&mut app, "Tab");
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    app.click_at(point(&app, 0, 1), 5000);
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "r")));
    assert_eq!(
        app.current.view.y,
        (100. * app.pane().density()).round() as i64
    );
}

#[test]
fn a_release_queued_during_keydown_yields_to_the_new_focus() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<input id=q><p id=t>.</p><script>
        document.onkeydown=e=>{e.preventDefault();document.getElementById("q").focus()};
        document.onkeyup=()=>document.getElementById("t").textContent="released";
        </script>"#,
    );
    let held = td_ui::keyboard::Held::default();
    app.physical_key(30, "a", false, held, &mut Board::default());
    assert!(app.current.task.is_some());
    app.key_released(30, held);
    done(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    assert_eq!(page_text(&app).trim(), ".");
}
