//! Offline public-page patterns. Drive the browser from markup through
//! user input, script publication and layout.
use super::*;

#[test]
fn a_chart_measures_tick_labels_with_the_containing_pages_variables() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html>
        <style>body {--tick:.75rem} body.large {--tick:14px}</style>
        <body><svg width="100" height="40"><g><text id="tick" y="20" font-size="var(--tick,6px)">1234</text></g></svg>
        <p id="report"></p><script>
          const tick=document.getElementById("tick");
          const style=getComputedStyle(tick);
          function measure() {
              const box=tick.getBBox();
              document.getElementById("report").textContent =
                  "size="+style.fontSize+"/"+box.height+"/"+tick.getComputedTextLength();
          }
          measure();
          document.onclick=()=>{document.body.className="large";measure()};
        </script>"#,
    );
    pictured(&mut app);
    assert!(
        page_text(&app).contains("size=12px/12/24"),
        "{}",
        page_text(&app)
    );
    dispatch(&mut app);
    pictured(&mut app);
    assert!(
        page_text(&app).contains("size=14px/14/28"),
        "{}",
        page_text(&app)
    );
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn documentation_navigation_tracks_css_breakpoints_and_zoom() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html>
        <style>
          nav{width:120px}
          @media screen and (min-width: 850px){ nav{width:220px} }
        </style>
        <nav>Guides</nav><p>Starting</p>
        <script>
          const panel = document.querySelector('nav'), output = document.querySelector('p');
          const wide = matchMedia('screen and (min-width: 850px)');
          const dense = matchMedia('(min-resolution: 1.1dppx)');
          const log = [];
          function render() {
            if (wide.matches !== (panel.offsetWidth === 220)) throw 'style';
            if (wide.matches !== (innerWidth >= 850) || innerHeight <= 0) throw 'viewport';
            if (dense.matches !== (devicePixelRatio >= 1.1)) throw 'resolution';
            output.textContent = log.join(',') + ':' + (wide.matches?'wide':'compact');
          }
          wide.addEventListener('change', e => {
            if (!e.isTrusted || e.target !== wide || e.media !== wide.media ||
                e.matches !== wide.matches) throw 'event';
            log.push('toggle');
            render();
          });
          dense.onchange = () => {log.push('zoom');render()};
          addEventListener('resize', () => {log.push('resize');render()}, {once:true});
          render();
        </script>"#,
    );
    assert!(page_text(&app).contains(":compact"), "{}", page_text(&app));
    resize(&mut app, 960);
    wait(&mut app, |a| page_text(a).contains("resize,toggle:wide"));
    key(&mut app, "C-+");
    relaid(&mut app);
    wait(&mut app, |a| {
        page_text(a).contains("resize,toggle,zoom:wide")
    });
    key(&mut app, "C-+");
    relaid(&mut app);
    wait(&mut app, |a| {
        page_text(a).contains("resize,toggle,zoom,toggle:compact")
    });
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn storefront_stock_filter_updates_rendered_cards_and_their_controls() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html>
        <p id=toggle>In stock</p>
        <section><article data-stock=yes>Apples</article><article data-stock=no>Pears</article></section>
        <script>
          const toggle = document.getElementById('toggle');
          toggle.role = "button";
          toggle.ariaPressed = "false";
          toggle.title = 'In stock only';
          toggle.addEventListener('click', () => {
            const active = toggle.getAttribute('aria-pressed') !== 'true';
            toggle.ariaPressed = active;
            document.querySelectorAll('article').forEach(item => {
              item.hidden = active && item.dataset.stock === 'no';
              item.ariaHidden = item.hidden;
            });
            toggle.textContent = toggle.ariaPressed === 'true' ? 'Show all' : 'In stock';
          });
        </script>"#,
    );
    assert!(page_text(&app).contains("Pears"));
    dispatch(&mut app);
    let text = page_text(&app);
    assert!(
        text.contains("Show all") && text.contains("Apples") && !text.contains("Pears"),
        "{text}"
    );
    dispatch(&mut app);
    assert!(page_text(&app).contains("Pears"));
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn news_feed_inserts_literal_headlines_and_keeps_closed_dialogs_out_of_layout() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<!doctype html>
        <p id=toggle>Latest</p>
        <main><article>Yesterday</article></main>
        <dialog>Subscribe now</dialog><dialog open>Bulletin</dialog>
        <script>
          const start=document.querySelector('article');
          document.getElementById('toggle').onclick=()=>{
            const card=document.createElement('article');
            card.insertAdjacentText('beforeend','Today <live>');
            start.insertAdjacentElement('beforebegin',card);
            card.insertAdjacentText('afterbegin','Breaking: ');
          };
        </script>"#,
    );
    dispatch(&mut app);
    let text = page_text(&app);
    assert!(text.contains("Breaking: Today <live>"), "{text}");
    assert!(text.find("Today").unwrap() < text.find("Yesterday").unwrap());
    assert!(
        text.contains("Bulletin") && !text.contains("Subscribe now"),
        "{text}"
    );
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn a_pending_hover_survives_a_timer_publishing_before_a_queued_click() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <style>article:hover .tip {display:none}</style>
        <article>Rate <span class=tip>preview</span></article>
        <p id=score>one</p>
        <script>
        document.onclick=()=>{};
        document.addEventListener('click',()=>{
            setTimeout(()=>document.getElementById('score').textContent='two',0);
        },{once:true});
        </script>"#,
    );
    let at = point(&app, 0, 1);
    app.motion(Some(at));
    relaid(&mut app);
    assert!(!page_text(&app).contains("preview"));
    app.click_at(at, 4000);
    app.renderer.idle();
    app.poll(0);
    assert!(app.current.task.is_some());
    app.click_at(at, 6000);
    app.motion(None);
    app.renderer.idle();
    app.poll(0);
    assert!(page_text(&app).contains("two"));
    assert!(app.current.task.is_some());
    computed::poll_until_idle(&mut app);
    assert!(page_text(&app).contains("preview"));
}

#[test]
fn hacker_news_story_hover_survives_a_live_score_update() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
        <style>article:hover .tip {display:none}</style>
        <article><a href="/story">Read story</a> <span class=tip>preview</span></article>
        <p id=score>one</p><canvas id=c width=2 height=2>fallback</canvas>
        <script>
        const score=document.getElementById('score');
        const c=document.getElementById('c');
        c.getContext('2d').fillRect(0,0,2,2);
        document.addEventListener('click',e=>{
          e.preventDefault();
          score.textContent='two';
          if(!document.querySelector('.tip').offsetWidth) score.textContent='rated';
        })
        </script>"#,
    );
    let at = point(&app, 0, 1);
    assert!(page_text(&app).contains("preview"));
    app.motion(Some(at));
    relaid(&mut app);
    assert!(!page_text(&app).contains("preview"));
    assert_eq!(images(&mut app).len(), 1);
    app.click_at(at, 5000);
    computed::poll_until_idle(&mut app);
    assert!(page_text(&app).contains("rated"));
    assert!(!page_text(&app).contains("preview"));
    app.motion(None);
    relaid(&mut app);
    assert!(page_text(&app).contains("preview"));
    assert_eq!(images(&mut app).len(), 1);
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn mdn_search_keeps_focus_across_a_result_and_a_pending_style_change() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
        <style>input:focus ~ #f,input:focus-visible ~ #k{display:none}</style>
        <input id=q type=search><span id=f>blurred</span><span id=k>quiet</span>
        <p id=results>start</p>
        <script>
        const q=document.getElementById('q');
        q.oninput=()=>{document.getElementById('results').textContent='results '+q.value}
        </script>"#,
    );
    let q = by_id(&app, "q");
    key(&mut app, "Tab");
    key(&mut app, "r");
    computed::poll_until_idle(&mut app);
    assert_eq!(app.focused(), Some(q));
    let text = page_text(&app);
    assert!(
        text.contains("results r") && !text.contains("blurred") && !text.contains("quiet"),
        "{text}"
    );
    key(&mut app, "C-l");
    computed::poll_until_idle(&mut app);
    let text = page_text(&app);
    assert!(text.contains("blurred") && text.contains("quiet"), "{text}");
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn a_superseded_label_click_keeps_early_input_private() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<label>Password <input id=p type=password></label>
        <input id=old><p id=m>waiting</p>
        <script>
        const m=document.getElementById('m');
        setTimeout(()=>m.textContent='changed',0);
        document.onclick=()=>{};
        document.addEventListener('keydown',()=>m.textContent='leaked');
        </script>"#,
    );
    assert!(app.current.task.is_some());
    let old = by_id(&app, "old");
    app.focus_control(old);
    app.click_at(point(&app, 0, 1), 5000);
    app.renderer.idle();
    app.poll(0);
    assert!(page_text(&app).contains("changed"));
    assert!(app.current.task.is_some());
    key(&mut app, "x");
    assert_eq!(app.status_text(), "wait for the field to take focus");
    computed::poll_until_idle(&mut app);
    assert!(page_text(&app).contains("changed"));
    assert_eq!(
        laid(&app).tree().public(old),
        Some(td_page::controls::Public::Text(""))
    );
}

#[test]
fn wikipedia_preferences_label_click_is_cancelable_at_either_stage() {
    for (handler, expected) in [
        ("", "label check input change"),
        (
            "label.onclick=e=>{e.preventDefault();report.textContent='blocked'}",
            "blocked",
        ),
        (
            "check.onclick=e=>{e.preventDefault();report.textContent=log.join(' ')}",
            "label check",
        ),
        (
            "label.onclick=()=>{check.disabled=true;report.textContent='disabled'}",
            "disabled",
        ),
    ] {
        let html = format!(
            r#"<label for=c>Show references</label>
            <input id=c type=checkbox><p id=report>waiting</p>
            <script>
            const log=[],label=document.querySelector("label"),check=document.getElementById("c"),report=document.getElementById("report");
            label.addEventListener('click',()=>log.push('label'));
            check.addEventListener('click',e=>{{if(e.isTrusted)log.push('check')}});
            check.oninput=()=>log.push('input');
            check.onchange=()=>{{if(check.checked)report.textContent=log.join(' ')+' change'}};
            {handler}
            </script>"#
        );
        let (mut app, table) = visit(true, 200, HTML, &html);
        let check = by_id(&app, "c");
        app.click_at(point(&app, 0, 1), 5000);
        computed::poll_until_idle(&mut app);
        let text = page_text(&app);
        assert!(text.contains(expected), "{handler} {text}");
        assert_eq!(
            laid(&app).tree().public(check),
            Some(td_page::controls::Public::Checkbox(
                expected.ends_with("change")
            ))
        );
        assert_eq!(table.urls(), [HERE]);
    }
}

#[test]
fn a_scripted_label_protects_private_input_during_both_clicks() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<label>Password <input id=p type=password></label>
        <input id=old><p id=m>waiting</p>
        <script>
        document.onclick=()=>{};
        document.addEventListener("keydown",()=>document.getElementById('m').textContent='leaked')
        </script>"#,
    );
    let p = by_id(&app, "p");
    let old = by_id(&app, "old");
    app.focus_control(old);
    app.click_at(point(&app, 0, 1), 5000);
    for _ in 0..2 {
        assert!(app.current.task.is_some());
        key(&mut app, "x");
        assert_eq!(app.status_text(), "wait for the field to take focus");
        app.renderer.idle();
        app.poll(0);
    }
    computed::poll_until_idle(&mut app);
    assert_eq!(app.focused(), Some(p));
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "");
    assert!(page_text(&app).contains("waiting"));
}

#[test]
fn cancelling_a_labelled_submitter_never_sends_the_form() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
    <form action=/submitted method=post><label for=b>Approve</label>
       <button id=b>Send</button>
    </form><p id=report>waiting</p>
    <script>
    const b=document.getElementById('b');
    document.querySelector('form').onsubmit=e=>{
       e.preventDefault();
       if(e.submitter===b)document.getElementById('report').textContent='cancelled'
    }
    </script>"#,
    );
    app.click_at(point(&app, 0, 1), 5000);
    computed::poll_until_idle(&mut app);
    assert!(page_text(&app).contains("cancelled"));
    assert_eq!(table.urls(), [HERE]);
    assert!(table.posts.lock().unwrap().is_empty());
}

#[test]
fn github_file_summary_updates_open_and_preserves_the_filter() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
      <style>details[open]+p{display:none}</style>
      <details id=d><summary id=s>Files changed</summary>patch<input id=q></details>
      <p>closed</p><p id=status>start</p>
      <script>
      const d=document.getElementById("d"),statusNode=document.getElementById("status");
      d.addEventListener("toggle",e=>{
         if (e.isTrusted && !e.bubbles && e.target===d)
           statusNode.textContent=d.open?'expanded':'collapsed';
      })
      </script>"#,
    );
    let s = by_id(&app, "s");
    let q = by_id(&app, "q");
    let d = by_id(&app, "d");
    assert!(!page_text(&app).contains("patch"));
    assert!(app.current.view.index_of(laid(&app), q).is_none());
    assert!(painted(&mut app).iter().any(|g| g.1 == '▶'));
    app.click_at(on_control(&app, s), 5000);
    computed::poll_until_idle(&mut app);
    let text = page_text(&app);
    assert!(
        text.contains("patch") && text.contains("expanded") && !text.contains("closed"),
        "{text}"
    );
    assert_eq!(laid(&app).tree().attribute(d, "open"), Some(""));
    assert_eq!(app.focused(), Some(s));
    key(&mut app, "Tab");
    key(&mut app, "x");
    computed::poll_until_idle(&mut app);
    assert_eq!(app.focused(), Some(q));
    key(&mut app, "S-Tab");
    computed::poll_until_idle(&mut app);
    key(&mut app, "space");
    computed::poll_until_idle(&mut app);
    assert!(!page_text(&app).contains("patch"));
    assert!(page_text(&app).contains("collapsed"));
    assert_eq!(laid(&app).tree().attribute(d, "open"), None);
    key(&mut app, "Return");
    computed::poll_until_idle(&mut app);
    assert_eq!(
        laid(&app).tree().public(q),
        Some(td_page::controls::Public::Text("x"))
    );
    assert!(page_text(&app).contains("patch"));
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn forge_log_preview_respects_prevent_default_and_scripted_open() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
        <details open><summary id=s>Builder output</summary>latest</details>
        <noscript>fallback</noscript>
        <script>
        const d=document.querySelector('details');
        d.open=false;
        document.querySelector('summary').onclick=e=>e.preventDefault();
        </script>"#,
    );
    let s = by_id(&app, "s");
    assert!(!page_text(&app).contains("latest"));
    app.click_at(on_control(&app, s), 5000);
    computed::poll_until_idle(&mut app);
    assert!(!page_text(&app).contains("latest"));
    assert!(!page_text(&app).contains("fallback"));
    assert_eq!(table.urls(), [HERE]);
}
