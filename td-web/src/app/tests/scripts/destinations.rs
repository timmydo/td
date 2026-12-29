//! Only a live GET document may request a single public navigation.
use super::*;

const SECOND: &str = "https://example.org/b";
const LOCAL: &str = "https://10.0.0.1/private";

#[test]
fn long_browser_address_from_location_assign() {
    let prefix = "https://example.org/";
    let next = format!("{prefix}{}", "a".repeat(6000 - prefix.len()));
    let body = format!(
        r#"<p>next</p><script>
        document.onclick=()=>location.assign('{next}');
        </script>"#
    );
    let table = Arc::new(site().reply(HERE, 200, HTML, body.as_bytes()).reply(
        &next,
        200,
        HTML,
        b"<p>arrived</p>",
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    dispatch(&mut app);
    assert_eq!(table.urls(), [HERE, next.as_str()]);
    assert_eq!(app.address.text(), next);
    assert_eq!(page_text(&app).trim(), "arrived");
}

#[test]
fn next_uses_script_authority_even_on_a_link_to_the_same_site() {
    for call in [
        "location.assign('/b')",
        "location.href='/b'",
        "window.location='/b'",
    ] {
        let (mut app, table) = script_link(&format!(
            "<a href=/a>next</a><script>document.querySelector('a').onclick=e=>{{
                e.preventDefault(); location.assign('/c'); {call};
            }}</script>"
        ));
        dispatch(&mut app);
        assert_script_link(&table);
        assert_eq!(app.back.len(), 1);
        assert_eq!(app.back.last().unwrap().url.text(), HERE);
        app.step(Motion::Back);
        settle(&mut app);
        assert_eq!(app.address.text(), HERE);
    }
}

fn click_from_private_editor(app: &mut App) {
    let field = by_id(app, "f");
    app.focus_control(field);
    assert_eq!(app.current.field.as_ref().unwrap().node, field);
    assert!(laid(app).tree().public(field).is_none());
    let go = by_id(app, "go");
    let hit = if laid(app).tree().href(go).is_some() {
        point(app, 0, 1)
    } else {
        on_control(app, go)
    };
    app.click_at(hit, 5000);
    wait(app, |app| {
        app.current.task.is_none() && app.loading.is_none()
    });
}

#[test]
fn a_link_or_button_can_navigate_away_from_a_private_editor() {
    for (control, field) in [
        ("<a id=go href=/a>next</a>", "<input type=password id=f>"),
        (
            "<button id=go type=button>next</button>",
            "<input type=email id=f>",
        ),
        ("<a id=go href=/a>next</a>", "<textarea id=f></textarea>"),
    ] {
        let (mut app, table) = script_link(&format!(
            "{control}<p>{field}</p><script>document.getElementById('go').onclick=e=>{{
                e.preventDefault(); location.href='/b';
            }}</script>"
        ));
        click_from_private_editor(&mut app);
        assert_script_link(&table);
    }
}

#[test]
fn a_button_can_change_the_page_before_leaving_a_private_editor() {
    for button in [
        "<button id=go type=button>next</button>",
        "<input id=go type=button value=next>",
    ] {
        let (mut app, table) = script_link(&format!(
            "{button}<p>ready</p><input id=f type=password>
            <script>document.getElementById('go').onclick=()=>{{
                document.querySelector('p').textContent='loading';
                location.assign('/b');
            }}</script>"
        ));
        click_from_private_editor(&mut app);
        assert_script_link(&table);
    }
}

#[test]
fn a_canceled_link_can_change_its_href_and_leave_a_private_editor() {
    let (mut app, table) = script_link(
        "<a id=go href=/a>next</a><p><input id=f type=email></p>
        <script>document.getElementById('go').onclick=e=>{
            e.preventDefault(); e.currentTarget.href='/c';
            location.replace('/b');
        }</script>",
    );
    click_from_private_editor(&mut app);
    assert_script_link(&table);
    assert!(app.back.is_empty());
}

#[test]
fn leaving_a_private_editor_still_requires_the_same_base_and_an_enabled_button() {
    for change in [
        "document.querySelector('base').remove()",
        "document.getElementById('go').disabled=true",
    ] {
        let (mut app, table) = script_link(&format!(
            "<base href=/other/><button id=go type=button>next</button><p><input id=f type=password></p>
            <script>document.getElementById('go').onclick=()=>{{
                {change}; location.assign('/b');
            }}</script>"
        ));
        click_from_private_editor(&mut app);
        assert_eq!(table.urls(), [HERE], "{change}");
    }
}

#[test]
fn refused_navigation_after_a_private_edit_does_not_replay_the_changed_link() {
    let (mut app, table) = visit(
        true,
        200,
        &[HTML[0], ("content-security-policy", "form-action 'none'")],
        "<a id=go href=/a>next</a><p><input id=f type=password></p>
        <script>document.getElementById('go').onclick=e=>{
            e.currentTarget.href='/c'; location.assign('/b');
        }</script>",
    );
    click_from_private_editor(&mut app);
    assert_eq!(table.urls(), [HERE]);
    assert_eq!(
        app.message.as_deref(),
        Some("page navigation blocked by content security policy")
    );
}

#[test]
fn private_editing_blocks_the_field_label_plain_clicks_and_a_stale_link() {
    for control in [
        "<p>next</p>",
        "<label for=f>next</label>",
        "<a id=go href=/a>next</a>",
        "",
    ] {
        let (mut app, table) = script_link(&format!(
            "{control}<p><input type=password id=f></p>
            <script>document.addEventListener('click', e=>{{
                e.preventDefault();
                const a = document.getElementById('go');
                if (a) a.style.display = 'none';
                location.assign('/b');
            }})</script>"
        ));
        let field = by_id(&app, "f");
        app.focus_control(field);
        let hit = if control.is_empty() {
            on_control(&app, field)
        } else {
            point(&app, 0, 1)
        };
        app.click_at(hit, 5000);
        assert!(app.current.task.is_some());
        wait(&mut app, |app| {
            app.current.task.is_none() && app.loading.is_none()
        });
        assert_eq!(table.urls(), [HERE], "{control}");
    }
}

#[test]
fn a_timer_cannot_navigate_away_from_a_private_editor() {
    let (mut app, table) = script_link(
        "<input type=password id=f><p>editing</p><script>document.getElementById('f').onclick=e=>{
            e.preventDefault(); setTimeout(()=>{
                document.querySelector('p').textContent='timer ran';
                location.assign('/b');
            },0);
        }</script>",
    );
    let field = by_id(&app, "f");
    app.focus_control(field);
    app.click_at(on_control(&app, field), 5000);
    assert!(app.current.task.is_some());
    wait(&mut app, |app| {
        app.current.task.is_none() && app.timer_wait().is_none() && app.loading.is_none()
    });
    assert_eq!(table.urls(), [HERE]);
    assert!(page_text(&app).contains("timer ran"));
    assert_eq!(app.current.field.as_ref().unwrap().node, field);
}

#[test]
fn a_checkpoint_during_replace_only_saves_a_restorable_destination() {
    let restricted = [HTML[0], ("content-security-policy", "form-action 'self'")];
    for (headers, expected) in [
        (HTML, Some("https://example.org/b#next")),
        (restricted.as_slice(), None),
    ] {
        let (gate, release) = gate(
            site().reply(
                HERE,
                200,
                headers,
                b"<script>location.replace('/b#next')</script>",
            ),
            &[SECOND],
        );
        let mut app = app_over(gate.clone());
        app.script = true;
        app.open(HERE);
        wait(&mut app, |_| out(&gate) == 2);
        let mut buffer = [0; td_url::MAX_URL];
        let saved = app.session_row(0, &mut buffer).map(|(_, text)| text);
        release.send(()).unwrap();
        settle(&mut app);
        assert_eq!(saved, expected);
    }
}

#[test]
fn a_changed_document_can_replace_its_entry_and_send_no_fragment() {
    let (mut app, table) = script_link(
        "<p id=x>next</p><script>document.addEventListener('click',()=>{
        document.getElementById('x').textContent='leaving';
        location.replace('/b#end')})</script>",
    );
    dispatch(&mut app);
    assert_script_link(&table);
    assert_eq!(app.address.text(), "https://example.org/b#end");
    assert!(app.back.is_empty());
}

#[test]
fn startup_uses_the_approved_base_and_keeps_hash_changes_local() {
    let (app, table) = visit(
        true,
        200,
        HTML,
        "<base href=/b><script>location.href='#part'</script>",
    );
    assert_eq!(table.reach(), [(HERE.into(), false), (SECOND.into(), true)]);
    assert_eq!(app.address.text(), "https://example.org/b#part");
    assert_eq!(app.back.len(), 1);
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        "<p id=end>end</p><script>location.assign('#end')</script>",
    );
    wait(&mut app, |app| {
        app.current.task.is_none() && app.timer_wait().is_none()
    });
    assert_eq!(table.urls(), [HERE]);
    assert_eq!(app.current.fragment.as_deref(), Some("end"));
}

#[test]
fn reload_uses_the_visible_address_without_a_post_or_a_back_entry() {
    let (mut app, table) = script_link(
        "<base href=/a><p>click</p><script>document.addEventListener('click',()=>{
        history.replaceState(null,'','/b#end');location.reload()})</script>",
    );
    dispatch(&mut app);
    assert_script_link(&table);
    assert_eq!(app.address.text(), "https://example.org/b#end");
    assert!(app.back.is_empty());
    assert!(table.posts.lock().unwrap().is_empty());
}

struct PublicOnly(Table);

impl Fetcher for PublicOnly {
    fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
        if url == LOCAL && ask.public {
            self.0.asked.lock().unwrap().push((url.into(), ask));
            return Err("private address refused".into());
        }
        self.0.get(url, ask, cookie)
    }
}

#[test]
fn a_private_destination_is_refused_directly_and_after_a_redirect() {
    for target in [LOCAL, "/jump"] {
        let table = Arc::new(PublicOnly(
            site()
                .page(
                    HERE,
                    "text/html",
                    &format!("<script>location.replace('{target}')</script>"),
                )
                .redirect("https://example.org/jump", LOCAL)
                .page(LOCAL, "text/html", "<p>private response"),
        ));
        let mut app = app_over(table.clone());
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        assert_eq!(table.0.reach().last(), Some(&(LOCAL.into(), true)));
        assert!(table.0.reach().iter().skip(1).all(|(_, public)| *public));
        assert!(!table.0.sent().iter().any(|(url, _)| url == LOCAL));
        assert!(page_text(&app).contains("private address refused"));
    }
}

#[test]
fn script_destinations_keep_policy_through_redirects() {
    for (target, sent) in [
        ("https://elsewhere.test/", 1),
        ("http://example.org/jump", 2),
    ] {
        let table = Arc::new(
            site()
                .reply(
                    HERE,
                    200,
                    &[
                        HTML[0],
                        (
                            "content-security-policy",
                            "form-action 'self'; upgrade-insecure-requests",
                        ),
                    ],
                    format!("<script>location.assign('{target}')</script>").as_bytes(),
                )
                .redirect("https://example.org/jump", "https://elsewhere.test/"),
        );
        let mut app = app_over(table.clone());
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        assert_eq!(table.urls().len(), sent);
        if sent == 2 {
            assert_eq!(table.urls()[1], "https://example.org/jump");
            let message = page_text(&app);
            assert!(message.contains("redirect blocked by content security policy"));
            assert!(!message.contains("form redirect"));
        } else {
            assert!(app
                .message
                .as_deref()
                .is_some_and(|text| text.contains("content security policy")));
        }
    }
}

#[test]
fn escape_stops_a_chain_of_reloads_and_its_source_timer() {
    let (gate, release) = gate(
        site().page(
            HERE,
            "text/html",
            "<p>loop</p><script>setInterval(()=>location.reload(),20);location.reload()</script>",
        ),
        &[HERE],
    );
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    for turn in 1..=3 {
        release.send(()).unwrap();
        wait(&mut app, |app| app.loading.is_none() || out(&gate) > turn);
        assert!(app.loading.is_some(), "reload {turn} did not start");
        assert_eq!(out(&gate), turn + 1);
        assert!(app.back.is_empty());
    }
    key(&mut app, "Escape");
    assert!(app.loading.is_none());
    release.send(()).unwrap();
    wait(&mut app, |app| app.workers.load(Ordering::SeqCst) == 0);
    assert!(app.timer_wait().is_none());
    assert_eq!(app.address.text(), HERE);
    assert_eq!(out(&gate), 4);
}

#[test]
fn the_address_editor_supersedes_a_click_even_after_it_is_dismissed() {
    let (mut app, table) = script_link(
        "<p>click</p><script>document.addEventListener('click',()=>location.href='/b')</script>",
    );
    app.click_at(point(&app, 0, 1), 5000);
    assert!(app.current.task.is_some());
    key(&mut app, "C-l");
    key(&mut app, "Escape");
    wait(&mut app, |app| {
        app.current.task.is_none() && app.loading.is_none()
    });
    assert_eq!(table.urls(), [HERE]);
    dispatch(&mut app);
    assert_script_link(&table);
}

#[test]
fn replacing_only_the_fragment_reveals_it_without_a_history_step() {
    let (mut app, table) = script_link(
        "<p id=t>next</p><div style='height:2000px'></div><p id=end>end</p>
        <script>document.addEventListener('click',()=>location.replace('#end'))</script>",
    );
    dispatch(&mut app);
    wait(&mut app, |app| {
        app.current.task.is_none() && app.timer_wait().is_none()
    });
    assert_eq!(table.urls(), [HERE]);
    assert_eq!(app.current.fragment.as_deref(), Some("end"));
    assert!(app.current.view.y > 500);
    assert_eq!(app.script_delta(Motion::Back), None);
}

#[test]
fn input_while_the_first_page_loads_supersedes_its_navigation() {
    let (gate, release) = gate(
        site().page(HERE, "text/html", "<script>location.assign('/b')</script>"),
        &[HERE],
    );
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    key(&mut app, "C-l");
    key(&mut app, "Escape");
    release.send(()).unwrap();
    settle(&mut app);
    assert_eq!(gate.table.urls(), [HERE]);
    assert_eq!(app.address.text(), HERE);
}
