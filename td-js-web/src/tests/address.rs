use super::*;

const ADDRESS: &str = "https://app.test:8443/path/page?q=test";

fn prepared(markup: &str, url: &str) -> Option<Prepared> {
    let budget = Budget::new(32 << 20).unwrap();
    Session::prepare_scripts(markup, &budget, &mut Clock::default(), false, url).unwrap()
}

fn check(markup: &str) {
    check_queue(prepared(markup, ADDRESS).unwrap());
}

fn check_queue(queue: Prepared) {
    let mut session = queue
        .start(
            EngineOptions {
                hash_key: [161, 761],
                stress: false,
                verify: true,
                print: false,
            },
            &mut Clock::default(),
        )
        .unwrap();
    assert_eq!(session.errors(), 0);
    assert_timer_text(&mut session, "ok");
}

#[test]
fn document_address_is_read_only_and_shared_with_modules() {
    check(
        r#"<base href="../assets/"><p id=x></p>
        <script>
          const address='https://app.test:8443/path/page?q=test', loc=window.location;
          if(document.URL!==address || document.documentURI!==address || document.referrer!=='') throw 1;
          if(String(loc)!==address || loc.href!==address || loc!==location ||
             loc!==document.location || !(loc instanceof Location)) throw 2;
          if(loc.origin!=='https://app.test:8443' || loc.protocol!=='https:' ||
             loc.host!=='app.test:8443' || loc.hostname!=='app.test' || loc.port!=='8443' ||
             loc.pathname!=='/path/page' || loc.search!=='?q=test' || loc.hash) throw 3;
          if(Reflect.set(window,'location','/x') || Reflect.set(document,'location','/x') ||
             Reflect.set(loc,'href','/x') || Reflect.set(loc,'pathname','/x') ||
             Reflect.set(document,'URL','/x') || Reflect.set(document,'documentURI','/x')) throw 4;
          if(loc.assign || loc.reload || loc.replace || location.href!==address) throw 5;
          let fails=0;
          for (const read of [()=>new Location(), ()=>Object.create(window).location,
                  ()=>Object.create(document).location, ()=>loc.toString.call({}),
                  ()=>Object.create(loc).href, ()=>Object.create(document).URL,
                  ()=>Object.create(document).baseURI]) {
              try {read()} catch(e) {if(e instanceof TypeError) fails++}
          }
          if(fails!==7) throw 7;
          document.getElementById('x').textContent='o';
        </script>
        <script type=module>
          if(import.meta.url!==document.URL || document.baseURI!=='https://app.test:8443/assets/')
             throw 6;
          document.getElementById('x').textContent+='k';
        </script>"#,
    );
}

#[test]
fn live_base_uses_first_applicable_href_and_leaves_location_alone() {
    check(
        r#"<template><base href="/inert"></template>
        <svg><foreignObject><base href="/foreign"></foreignObject></svg>
        <base id="bad" href="javascript:never"><base id="a" href="./changed/">
        <base id="b" href="../fallback/"><base id="last" href="https://other.test/#fragment">
        <p id=x></p><script>
          const a=document.getElementById('a'), b=document.getElementById('b');
          const detached=document.createTextNode('');
          if(document.baseURI!==location.href || detached.baseURI!==document.URL) throw 1;
          document.getElementById('bad').remove();
          if(detached.baseURI!==location.origin+'/path/changed/' ||
             document.baseURI!==detached.baseURI || document.body.baseURI!==detached.baseURI) throw 2;
          a.remove();
          if(a.baseURI!==location.origin+'/fallback/' || b.baseURI!==a.baseURI) throw 3;
          b.remove();
          if(document.baseURI!=='https://other.test/' ||
             location.href!=='https://app.test:8443/path/page?q=test') throw 4;
          document.getElementById('last').remove();
          if(document.baseURI!==document.URL) throw 5;
          document.getElementById('x').textContent='ok';
        </script>"#,
    );
}

#[test]
fn address_requires_a_canonical_host_supplied_fetch_url() {
    for bad in [
        "",
        "relative",
        "file:///home/private",
        "https://user:password@site/",
        "https://site/path#secret",
        "https://site:443/path",
        "https://site/../path",
    ] {
        assert!(prepared("<script>1</script>", bad).is_none());
    }
    let mut bare = page("<base href='https://site/'>", false);
    run(
        &mut bare,
        r#"if ('location' in window || 'location' in document || 'URL' in document ||
              'baseURI' in document || 'documentURI' in document ||
              'referrer' in document || 'Location' in window) throw 1"#,
    );
}

#[test]
fn base_length_includes_the_normalized_leading_slash() {
    for count in [2029, 2030] {
        let query = "a".repeat(count);
        let html = format!(
            r#"<base href="https://other.test?{query}"><p id=x></p>
          <script>if(document.baseURI===document.URL)
             document.getElementById('x').textContent='ok';</script>"#
        );
        check(&html);
    }
}

#[test]
fn module_graph_and_dom_skip_foreign_bases() {
    let html = r#"<svg><foreignObject><base href="/foreign"></foreignObject></svg>
       <base target="_blank"><base href="/usable"><p id=x></p><script>
       if(location.hostname==='[::1]' && location.port==='8443' &&
          location.href==='https://[::1]:8443/?' && location.search==='' &&
          document.baseURI==='https://[::1]:8443/usable')
          document.getElementById('x').textContent='ok';
       </script>"#;
    let memory = Budget::new(32 << 20).unwrap();
    let graph = |url| {
        Session::prepare_module_graph(html, &memory, &mut Clock::default(), true, url).unwrap()
    };
    assert!(graph("https://site/#fragment").is_none());
    let queue = graph("https://[::1]:8443/?").unwrap();
    assert_eq!(queue.base(), Some("/usable"));
    check_queue(queue);
}

#[test]
fn link_base_walk_accounts_for_visits_and_observes_cancellation() {
    let p = page(
        "<p>abc</p><base id=b href='/used'><base href='/ignored'>",
        false,
    );
    let mut host = Clock::default();
    let mut units = 0;
    let base = dom::page_base(p.document(), &mut host, |n| units += n).unwrap();
    assert_eq!(base.map(|(_, href)| href), Some("/used"));
    assert!(units >= 6);
    host.stop = true;
    let mut spent = 0;
    assert!(matches!(
        dom::page_base(p.document(), &mut host, |n| spent += n),
        Err(Termination::Cancelled)
    ));
    assert!(spent < units);
}
