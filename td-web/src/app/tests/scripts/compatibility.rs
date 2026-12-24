//! Offline public-page patterns. Drive the browser from markup through
//! user input, script publication and layout.
use super::*;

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
