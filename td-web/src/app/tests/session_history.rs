//! Live document entries stay inside their tab's renderer session.
use super::*;

const DOC: &str = "https://example.org/article";
const NEXT: &str = "https://example.org/next";

fn visit(markup: &str) -> (App, Arc<Table>) {
    let table = Arc::new(site().page(DOC, "text/html", markup).page(
        NEXT,
        "text/html",
        "<p>next</p>",
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    (app, table)
}

fn idle(app: &mut App) {
    let end = std::time::Instant::now() + WAIT;
    loop {
        app.poll(0);
        if app.current.task.is_none() && app.current.relayout.is_none() && app.loading.is_none() {
            return;
        }
        assert!(
            std::time::Instant::now() < end,
            "history task did not finish"
        );
        std::thread::yield_now();
    }
}

#[test]
fn same_document_steps_do_not_fetch_or_rewrite_network_identity() {
    let (mut app, table) = visit(
        r#"<p id=x>initial</p><script>
    history.replaceState({text:'old'},'', '?first');
    history.pushState({text:'new'},'', '/folder/a?q#last');
    addEventListener('popstate',e=>document.getElementById('x').textContent=e.state.text);
    </script>"#,
    );
    assert_eq!(app.address.text(), "https://example.org/folder/a?q#last");
    assert_eq!(app.current.doc.url.as_ref().unwrap().text(), DOC);
    assert_eq!(
        app.base().unwrap().join("b").unwrap().text(),
        "https://example.org/folder/b"
    );
    app.click_at((20, 10), 100);
    idle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/article?first");
    assert_eq!(page_text(&app).trim(), "old");
    app.click_at((48, 10), 200);
    idle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/folder/a?q#last");
    assert_eq!(page_text(&app).trim(), "new");
    assert_eq!(table.sent().len(), 1);
    assert!(app.back.is_empty() && app.forward.is_empty());
    app.open(NEXT);
    settle(&mut app);
    assert_eq!(app.back.len(), 1);
    let leaving = app.back.last().unwrap();
    assert_eq!(leaving.url.text(), "https://example.org/folder/a?q");
    assert_eq!(leaving.fragment.as_deref(), Some("last"));
    assert!(leaving.posted.is_none());
}

#[test]
fn fragment_navigation_scrolls_and_restores_without_reloads() {
    let (mut app, table) = visit(
        r#"<p>top</p>
    <div style="height:2000px"></div><p id=end>target</p><script>
    history.pushState(null,'','#other');
    </script>"#,
    );
    assert_eq!(app.current.view.y, 0);
    app.open("https://example.org/article#end");
    idle(&mut app);
    assert_eq!(app.current.fragment.as_deref(), Some("end"));
    let y = app.current.view.y;
    assert!(y > 100);
    app.step(Motion::Back);
    idle(&mut app);
    assert_eq!(app.current.fragment.as_deref(), Some("other"));
    assert_eq!(app.current.view.y, 0);
    app.step(Motion::Forward);
    idle(&mut app);
    assert_eq!(app.current.view.y, y);
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn long_browser_address_keeps_its_fragment_local() {
    let table = Arc::new(site().page(
        DOC,
        "text/html",
        r#"<p>loading</p><script>
        document.querySelector('p').textContent=location.hash.length+' '+typeof location.assign;
        </script>"#,
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(&format!("{DOC}#{}", "x".repeat(6000)));
    settle(&mut app);
    idle(&mut app);
    assert_eq!(page_text(&app).trim(), "6001 function");
    assert_eq!(table.urls(), [DOC]);
}

#[test]
fn startup_fragment_and_hashchange_tasks_use_the_current_address() {
    let table = Arc::new(site().redirect(DOC, "https://example.org/next#start").page(
        NEXT,
        "text/html",
        r#"<p id=x>before</p><div style="height:2000px"></div>
        <p id="last place">target</p><script>
        const old=location.hash;
        onhashchange=()=>document.getElementById('x').textContent=old+' to '+location.hash;
        location.hash='last place';
        </script>"#,
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open("https://example.org/article#initial");
    settle(&mut app);
    idle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/next#last%20place");
    assert!(page_text(&app).contains("#start to #last%20place"));
    assert!(app.current.view.y > 100);
    assert_eq!(table.sent().len(), 2);
}

#[test]
fn script_traversal_stays_local_and_a_new_push_discards_forward() {
    let (mut app, table) = visit(
        r#"<p id=x>click</p><script>
      document.getElementById('x').onclick=()=>{
        history.pushState(null,'','/new');
        history.back();
        history.back();
      };
      </script>"#,
    );
    app.open(NEXT);
    settle(&mut app);
    app.step(Motion::Back);
    settle(&mut app);
    assert_eq!(app.forward.len(), 1);
    app.click_at(point(&app, 0, 1), 5000);
    idle(&mut app);
    assert_eq!(app.address.text(), DOC);
    assert!(app.forward.is_empty());
    assert_eq!(table.sent().len(), 3);
    app.step(Motion::Forward);
    idle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/new");
    assert_eq!(table.sent().len(), 3);
}

#[test]
fn a_post_answer_keeps_its_prompt_and_original_url() {
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<form method=post action=/next>
          <input type=submit id=go></form>"#,
            )
            .reply(
                "POST https://example.org/next",
                200,
                &[("content-type", "text/html")],
                br#"
          <p id=x>before</p><script>
          document.getElementById('x').textContent=typeof history;
          try { location.href='/not-a-get' } catch (_) {}
          try { location.replace('/wrong') } catch (_) {}
          try { location.reload() } catch (_) {}
          history.replaceState(null,'','/wrong');
          </script>"#,
            ),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    let at = on_control(&app, by_id(&app, "go"));
    app.mouse(PointerPhase::Press, at, false);
    app.mouse(PointerPhase::Release, at, false);
    idle(&mut app);
    assert_eq!(app.address.text(), NEXT);
    assert_eq!(page_text(&app).trim(), "undefined");
    assert!(app.current.posted.is_some());
    app.reload();
    assert!(app.current.pending.is_some());
    assert_eq!(table.sent().len(), 2);
}

#[test]
fn fetch_stays_relative_to_the_document_after_push() {
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
        history.pushState(null,'','/other/directory/');
        fetch('data').then(r=>r.text()).then(t=>document.getElementById('x').textContent=t);
        </script>"#,
            )
            .page("https://example.org/data", "text/plain", "ok"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    let end = Instant::now() + WAIT;
    while app
        .current
        .doc
        .script
        .as_ref()
        .is_some_and(|s| s.request.is_some())
        || app.current.task.is_some()
    {
        app.poll(0);
        assert!(Instant::now() < end);
        std::thread::yield_now();
    }
    assert_eq!(page_text(&app).trim(), "ok");
    assert_eq!(table.sent().len(), 2);
}

#[test]
fn a_url_change_without_a_layout_cannot_retarget_a_link() {
    let (mut app, table) = visit(
        r#"<a href="next" id=x>click</a><script>
        document.getElementById('x').onclick=()=>history.replaceState(null,'','/other/dir');
        </script>"#,
    );
    app.click_at(point(&app, 0, 1), 5000);
    idle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/other/dir");
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn toolbar_back_preserves_pending_history() {
    let (mut app, table) = visit(
        r#"<a href="/next">click</a><script>
        document.onclick=()=>{};
        history.pushState(null,'','?two');
        </script>"#,
    );
    app.click_at(point(&app, 0, 1), 5000);
    assert!(app.current.task.is_some());
    app.mouse(PointerPhase::Press, (20, 10), false);
    idle(&mut app);
    assert_eq!(table.sent().len(), 1);
    app.mouse(PointerPhase::Release, (20, 10), false);
    idle(&mut app);
    assert_eq!(app.address.text(), DOC);
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn back_while_a_click_is_out_takes_precedence_over_the_default_action() {
    let (mut app, table) = visit(
        r#"<a href="/next">click</a><script>
        document.onclick=()=>{};
        history.pushState(null,'','?two');
        </script>"#,
    );
    app.click_at(point(&app, 0, 1), 5000);
    assert!(app.current.task.is_some());
    key(&mut app, "M-Left");
    idle(&mut app);
    assert_eq!(app.address.text(), DOC);
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn only_a_user_step_can_leave_for_an_unrelated_page() {
    let table = Arc::new(site().page(
        DOC,
        "text/html",
        r#"<p>page</p><script>
        history.back();
        </script>"#,
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open("https://example.org/a");
    settle(&mut app);
    app.open(DOC);
    settle(&mut app);
    idle(&mut app);
    assert_eq!(app.address.text(), DOC);
    assert_eq!(table.sent().len(), 2);
    key(&mut app, "M-Left");
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/a");
    assert_eq!(table.sent().len(), 3);
}

#[test]
fn a_cross_origin_hop_discards_even_an_intermediate_fragment() {
    let start = "https://initial.example/go";
    let table = Arc::new(
        Table::default()
            .redirect(start, "/intermediate#private")
            .redirect("https://initial.example/intermediate", DOC)
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
        const first = location.href;
        history.pushState(null, "", "?new");
        const second = location.href;
        onpopstate = () => document.getElementById('x').textContent =
            [first, second, location.href].join(" ");
        </script>"#,
            ),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open("https://initial.example/go#start");
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/article?new");
    app.step(Motion::Back);
    idle(&mut app);
    assert_eq!(app.address.text(), DOC);
    assert_eq!(page_text(&app).trim(), format!("{DOC} {DOC}?new {DOC}"));
    assert!(app.entry().unwrap().fragment.is_none());
    assert_eq!(table.sent().len(), 3);
}

#[test]
fn fragments_wait_for_clicks_and_repeated_names_scroll_without_a_second_push() {
    let (mut app, table) = visit(
        r#"<p id=x>click</p><div style="height:2000px"></div><p id="100% done">here</p><script>
        document.onclick=()=>{};
        onhashchange = () => document.getElementById('x').textContent=String(history.length);
        </script>"#,
    );
    app.click_at(point(&app, 0, 1), 5000);
    assert!(app.current.task.is_some());
    app.open("https://example.org/article#100% done");
    idle(&mut app);
    assert!(page_text(&app).contains('2'));
    assert!(app.current.view.y > 100);
    app.current.view.home();
    app.open("https://example.org/article#100% done");
    idle(&mut app);
    assert!(app.current.view.y > 100);
    app.open(&format!(
        "{DOC}#{}",
        "é".repeat((crate::address::MAX_URL - DOC.len() - 1) / 6 + 1)
    ));
    idle(&mut app);
    assert_eq!(app.message.as_deref(), Some("fragment not opened"));
    assert_eq!(
        app.address.text(),
        "https://example.org/article#100%%20done"
    );
    app.step(Motion::Back);
    idle(&mut app);
    assert_eq!(app.address.text(), DOC);
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn back_leaves_reader_and_supersedes_a_pending_load() {
    let (mut app, _) = visit(
        r#"<article><h1>Heading</h1><p>an article to read</p></article>
        <script>history.pushState(null,'','?new');</script>"#,
    );
    app.toggle_reader();
    settle(&mut app);
    assert!(app.reading.is_some());
    assert_eq!(app.address.text(), "https://example.org/article?new");
    key(&mut app, "M-Left");
    idle(&mut app);
    assert!(app.reading.is_none());
    assert_eq!(app.address.text(), DOC);
    app.open(NEXT);
    assert!(app.loading.is_some());
    key(&mut app, "M-Right");
    idle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/article?new");
}

#[test]
fn attaching_state_does_not_suppress_the_original_fragment() {
    let table = Arc::new(site().page(
        DOC,
        "text/html",
        r#"<p>top</p><div style="height:2000px"></div><p id="last place">target</p>
        <script>history.replaceState(1,'');</script>"#,
    ));
    let mut app = app_over(table);
    app.script = true;
    app.open("https://example.org/article#last place");
    settle(&mut app);
    idle(&mut app);
    assert!(app.current.view.y > 100);
}
