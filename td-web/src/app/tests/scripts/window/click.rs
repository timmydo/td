use super::*;

fn search(trigger: &str, handler: &str) -> App {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        &format!(
            r#"{trigger}<input id=q><div style="height:3000px"></div><p id=end>end</p>
            <script>
            const b=document.getElementById('b');
            b.onclick=e=>{{
                {handler};
                document.getElementById('q').focus();
                scrollTo(0,100);
            }};
            </script>"#,
        ),
    );
    let at = if trigger.starts_with("<a") {
        point(&app, 0, 1)
    } else {
        on_control(&app, by_id(&app, "b"))
    };
    app.click_at(at, 5000);
    done(&mut app);
    assert_eq!(table.urls(), [HERE]);
    app
}

fn opened(app: &App) {
    assert_eq!(app.focused(), Some(by_id(app, "q")));
    assert_eq!(
        app.current.view.y,
        (100. * app.pane().density()).round() as i64
    );
}

#[test]
fn unowned_buttons_can_open_search() {
    for handler in ["", "b.disabled=true"] {
        opened(&search("<button id=b>Search</button>", handler));
    }
}

#[test]
fn a_cancelled_link_can_open_search() {
    for handler in ["e.preventDefault()", "e.preventDefault();b.remove()"] {
        opened(&search("<a id=b href=#end>Search</a>", handler));
    }
}

#[test]
fn a_cancelled_submit_button_can_open_search() {
    opened(&search(
        "<form><button id=b>Search</button></form>",
        "e.preventDefault()",
    ));
}

#[test]
fn a_cancelled_link_cannot_take_password_keys() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<a id=b href=/next>Search</a><input type=password id=p><input id=q>
        <div style="height:3000px"></div>
        <script>
        document.getElementById('b').onclick=e=>{
            e.preventDefault();
            document.getElementById('q').focus();
            scrollTo(0,100);
        };
        </script>"#,
    );
    let password = by_id(&app, "p");
    app.focus_control(password);
    key(&mut app, "x");
    dispatch(&mut app);
    key(&mut app, "y");
    done(&mut app);
    assert_eq!(app.focused(), Some(password));
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "xy");
    assert_eq!(app.current.view.y, 0);
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn a_fragment_jump_keeps_its_own_scroll() {
    let app = search("<a id=b href=#end>Jump</a>", "");
    assert_ne!(app.focused(), Some(by_id(&app, "q")));
    assert!(app.current.view.y > 500);
}

#[test]
fn validation_of_an_explicit_form_owner_keeps_focus() {
    let app = search(
        "<button form=f id=b>Send</button><form id=f><input id=name required></form>",
        "",
    );
    assert_eq!(app.focused(), Some(by_id(&app, "name")));
    assert_eq!(app.current.view.y, 0);
}
