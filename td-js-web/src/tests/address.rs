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
fn address_storage_startup_never_loses_a_valid_base() {
    let path = format!("/{}", "a".repeat(48 << 10));
    let address = format!("https://app.test/{}", "b".repeat(8000));
    let markup = format!("<base href='{path}'><script>1</script>");
    let worker = WorkerScript {
        url: "https://app.test/test.js",
        source: "",
    };
    for policy in [false, true] {
        let start = |kib| -> Result<(), Termination> {
            let b = Budget::new(kib << 10).unwrap();
            let mut host = Clock::default();
            let mut prepared = if policy {
                Session::prepare_with_policy(
                    &markup,
                    &b,
                    &mut host,
                    false,
                    &address,
                    None,
                    |_, _| false,
                )
            } else {
                Session::prepare_scripts(&markup, &b, &mut host, false, &address)
            }?
            .unwrap();
            assert!(
                prepared.base().is_some_and(|b| b.path_and_query() == path),
                "{kib} KiB policy={policy}"
            );
            assert!(prepared.enable_workers(core::slice::from_ref(&worker))?);
            assert!(prepared.enable_sockets()?);
            Ok(())
        };
        assert_eq!(start(512usize), Ok(()));
        for kib in (64..257).step_by(8).rev() {
            let result = start(kib);
            assert!(
                matches!(result, Ok(()) | Err(Termination::OutOfMemory)),
                "{kib} KiB {result:?}"
            );
        }
    }
}

#[test]
fn address_storage_live_base_failure_does_not_freeze_a_fallback() {
    use td_alloc::{BudgetShared, BudgetString};
    for (long_page, policy) in [(true, false), (false, false), (false, true)] {
        let b = Budget::new(4 << 20).unwrap();
        let path = format!("/{}", "a".repeat(12000));
        let (page, href) = if long_page {
            (format!("https://app.test{path}"), "/ok")
        } else {
            (ADDRESS.to_owned(), path.as_str())
        };
        let limits = ParseLimits::default();
        let (doc, _) = parse_with_options(
            &format!("<base href='{href}'>"),
            limits,
            &b,
            ParseOptions { scripting: true },
        );
        let mut dom = Dom::new(doc.unwrap(), limits, [31, 17], false).unwrap();
        dom.address = Some(BudgetString::copy(&b, &page).unwrap());
        if policy {
            let page = crate::address::parse(&b, &page).unwrap();
            dom.rules = Some(
                BudgetShared::new(
                    &b,
                    crate::script::Resources::of(&b, &page, core::iter::empty()).unwrap(),
                )
                .unwrap(),
            );
        }
        let hold = b.charge(b.limit() - b.used() - 2048).unwrap();
        let mut host = Clock::default();
        assert_eq!(
            dom.settle_base(&mut host, |_| {}),
            Err(Termination::OutOfMemory),
            "long page={long_page} policy={policy}"
        );
        assert!(dom.base().unwrap().is_none());
        drop(hold);
        dom.settle_base(&mut host, |_| {}).unwrap();
        assert_eq!(dom.base().unwrap().unwrap().path_and_query(), href);
    }
}

#[test]
fn address_storage_worker_and_socket_grants_fail_closed_on_memory() {
    let b = Budget::new(1024).unwrap();
    let long = format!("https://app.test/{}", "x".repeat(8000));
    let script = WorkerScript {
        url: "https://app.test/test.js",
        source: "",
    };
    for (url, expected) in [
        (long.as_str(), Err(Termination::OutOfMemory)),
        ("https://invalid host/", Ok(false)),
    ] {
        let grants = [
            crate::workers::Pool::loader(&b, url).map(|v| v.is_some()),
            crate::workers::Pool::grant(&b, url, core::slice::from_ref(&script))
                .map(|v| v.is_some()),
            crate::socket::Queue::new(&b, url).map(|v| v.is_some()),
        ];
        assert_eq!(grants, [expected; 3]);
    }
}
#[test]
fn long_browser_address_stays_charged_while_the_judged_base_survives() {
    let b = Budget::new(32 << 20).unwrap();
    let before = b.used();
    let markup = format!("<base href='/{}'><script>1</script>", "x".repeat(6000));
    let page = Session::prepare_scripts(&markup, &b, &mut Clock::default(), false, ADDRESS)
        .unwrap()
        .unwrap();
    let base = page.base().unwrap().try_clone().unwrap();
    drop(page);
    assert!(b.used() - before >= base.retained_bytes());
    drop(base);
    assert_eq!(b.used(), before);
}

#[test]
fn long_browser_address_reaches_the_document() {
    let address = format!("https://app.test/{}", "a".repeat(65536 - 17));
    let markup = r#"<p id=x></p><script>
        if (location.href.length===65536 && document.URL===location.href)
            document.getElementById('x').textContent='ok';
        </script>"#;
    check_queue(prepared(markup, &address).unwrap());
    assert!(prepared(markup, &format!("{address}x")).is_none());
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
    let fits = crate::address::MAX_URL - "https://other.test/?".len();
    for count in [fits, fits + 1, fits + 2] {
        let query = "a".repeat(count);
        let refused = count > fits;
        let html = format!(
            r#"<base href="https://other.test?{query}"><p id=x></p>
          <script>if((document.baseURI===document.URL)==={refused})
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
    assert_eq!(queue.base().unwrap().text(), "https://[::1]:8443/usable");
    check_queue(queue);
}

#[test]
fn link_base_walk_takes_the_first_and_observes_cancellation() {
    let p = page(
        "<p>abc</p><base id=b href='/used'><base href='/ignored'>",
        false,
    );
    let mut host = Clock::default();
    let base = dom::page_base(p.document(), &mut host).unwrap();
    assert_eq!(base.map(|(_, href)| href), Some("/used"));
    host.stop = true;
    let cancelled = dom::page_base(p.document(), &mut host);
    assert!(matches!(cancelled, Err(Termination::Cancelled)));
}

#[test]
fn wide_attribute_lists_are_charged_when_settling_a_moved_base() {
    use td_html::document::mutable::Fuel;
    let mut p = page("<p id=x></p><base id=a href=a/><base id=b href=b/>", false);
    let [a, b] = ["a", "b"].map(|id| by_id(p.document(), id));
    let parent = p.document().node(a).unwrap().parent().unwrap();
    let mut fuel = Fuel::new(8 << 20);
    for n in 0..512 {
        p.dom
            .tree
            .set_attribute(b, &format!("data-{n}"), "", &mut fuel)
            .unwrap();
    }
    p.dom
        .tree
        .insert_before(parent, b, Some(a), &mut fuel)
        .unwrap();
    let mut cost = 0;
    p.dom
        .settle_base(&mut Clock::default(), |n| cost += n)
        .unwrap();
    assert!(cost >= 1024, "finding and judging the new base cost {cost}");
}

/// Two bases, none of them in the document, cost no walk of it. With
/// both in it the walk that tells the first can be stopped.
#[test]
fn looking_for_the_first_of_two_bases_is_bounded() {
    use td_html::document::mutable::Fuel;
    let paragraphs = "<p>.".repeat(4096);
    let markup = format!("{paragraphs}<i id=x></i><base id=a href=a/><base id=b href=b/>");
    let mut p = page(&markup, false);
    let [x, a, b] = ["x", "a", "b"].map(|id| by_id(p.document(), id));
    let remove = |p: &mut Page, id| {
        let parent = p.document().node(id).unwrap().parent().unwrap();
        let fuel = &mut Fuel::new(64);
        p.dom.tree.remove_child(parent, id, fuel).unwrap();
    };
    let mut host = Clock::default();
    remove(&mut p, x);
    host.stop = true;
    let stopped = p.dom.settle_base(&mut host, |_| {});
    assert_eq!(stopped, Err(Termination::Cancelled));
    host.stop = false;
    let mut looked = 0;
    p.dom.settle_base(&mut host, |n| looked += n).unwrap();
    assert!(looked > 4096, "{looked}");
    remove(&mut p, a);
    remove(&mut p, b);
    looked = 0;
    p.dom.settle_base(&mut host, |n| looked += n).unwrap();
    assert_eq!(looked, 2);
}

#[test]
fn anchor_links_use_the_live_judged_base() {
    check(
        r#"<base href="/assets/"><a href="docs#where"></a><p id=x></p><script>
      const a=document.querySelector("a");
      if(a.href!==location.origin+"/assets/docs#where" || String(a)!==a.href)throw 1;
      document.querySelector("base").remove();
      if(a.href!==location.origin+"/path/docs#where" || a.getAttribute("href")!=="docs#where")throw 2;
      a.href="javascript:never";
      if(a.href!=="javascript:never")throw 3;
      document.getElementById("x").textContent="ok";
    </script>"#,
    );
}
