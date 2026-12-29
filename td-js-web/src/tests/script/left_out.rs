//! Every script element that is not offered is told, with its reason.
use super::policy::digest;
use super::*;
use crate::script::{
    LeftOut::{self, Form, Insecure, Policy as Forbidden, Rules, Site},
    Policy, Step,
};

const OPTIONS: EngineOptions = EngineOptions {
    hash_key: [7, 8],
    stress: false,
    verify: true,
    print: false,
};

pub(in crate::tests) fn record(
    all: &mut Vec<(LeftOut, String)>,
    why: LeftOut,
    source: Option<&td_url::Url>,
) {
    let host = source.map_or("", |url| url.destination.host.as_str());
    all.push((why, host.into()));
}

pub(in crate::tests) fn step(all: &mut Vec<Step>, step: Step) {
    all.push(step);
}

fn told(markup: &str, policy: &str, external: bool) -> (Vec<(LeftOut, String)>, bool) {
    let b = Budget::new(32 << 20).unwrap();
    let mut fields = Policy::new(&b).unwrap();
    fields.header(policy);
    let mut host = Clock::default();
    let policy = (!policy.is_empty()).then_some(&fields);
    let url = if external {
        "https://app.test/"
    } else {
        "http://app.test/"
    };
    let page =
        Session::prepare_with_policy(markup, &b, &mut host, external, url, policy, digest).unwrap();
    (host.left_out, page.is_some())
}

#[test]
fn each_element_left_out_gives_one_reason() {
    const PIN: &str = "integrity=sha256-x crossorigin src=https://cdn.test/a.js";
    for (markup, policy, why, host) in [
        ("<script src=/a.js>", "", None, ""),
        ("<script>1", "", None, ""),
        (
            "<script type=application/json>{}",
            "script-src 'none'",
            None,
            "",
        ),
        ("<script nomodule src=https://cdn.test/a.js>", "", None, ""),
        ("<script></script>", "script-src 'none'", None, ""),
        ("<script>1", "script-src 'self'", Some(Forbidden), ""),
        (
            "<script src=/a.js>",
            "script-src 'none'",
            Some(Forbidden),
            "app.test",
        ),
        (
            "<script src=//cdn.test/a.js>",
            "script-src cdn.test",
            Some(Site),
            "cdn.test",
        ),
        (
            "<base href=https://cdn.test/><script src=a.js>",
            "script-src 'none'",
            Some(Site),
            "cdn.test",
        ),
        (
            "<script src=/a.js charset=utf-8>",
            "",
            Some(Form),
            "app.test",
        ),
        (
            "<script src=//cdn.test/a.js charset=utf-8>",
            "",
            Some(Site),
            "cdn.test",
        ),
        ("<script src=/a.js integrity=sha256-x>", "", None, ""),
        ("<script integrity=sha256-x>1", "", Some(Form), ""),
        (
            "<script src=//cdn.test/a.js integrity=sha256-x>",
            "",
            Some(Site),
            "cdn.test",
        ),
        // The page's own host over http is no other site.
        (
            "<script src=http://app.test/a.js charset=utf-8>",
            "",
            Some(Insecure),
            "app.test",
        ),
        (
            "<script src=http://cdn.test/a.js charset=utf-8>",
            "",
            Some(Site),
            "cdn.test",
        ),
        (
            "<script src=//app.test:8443/a.js charset=utf-8>",
            "",
            Some(Site),
            "app.test",
        ),
        ("<script src=/a.js>", "sandbox", Some(Rules), ""),
        ("<p>none", "sandbox", None, ""),
        (
            "<meta http-equiv=content-security-policy content='trusted-types x'><script>1",
            "",
            Some(Rules),
            "",
        ),
    ] {
        let (all, _) = told(markup, policy, true);
        let want: Vec<_> = why.map(|why| (why, host.to_string())).into_iter().collect();
        assert_eq!(all, want, "{markup} {policy}");
    }
    let pinned = format!("<script {PIN}></script><script async {PIN}></script>");
    let (all, runs) = told(&pinned, "", true);
    assert_eq!(all, [(Site, "cdn.test".into())]);
    assert!(runs);
    let (all, _) = told(&pinned, "script-src 'self'", true);
    assert_eq!(
        all,
        [(Forbidden, "cdn.test".into()), (Site, "cdn.test".into())]
    );
}

#[test]
fn a_page_without_https_tells_of_its_files_alone() {
    let markup =
        "<script>1</script><script src=/a.js></script><script type=module src=/b.js></script>";
    let (all, runs) = told(markup, "", false);
    assert_eq!(
        all,
        [(Insecure, "app.test".into()), (Insecure, "app.test".into())]
    );
    assert!(runs);
}

#[test]
fn a_page_without_https_tells_of_other_sites_and_not_of_what_is_empty() {
    for (markup, why) in [
        ("<script src=//cdn.test/a.js>", Some(Site)),
        ("<script async src=//cdn.test/a.js>", Some(Site)),
        ("<script type=module src=//cdn.test/a.js>", Some(Site)),
        ("<script src=https://app.test/a.js>", Some(Insecure)),
        ("<script type=module async>1", Some(Form)),
        ("<script type=module async></script>", None),
    ] {
        let (all, _) = told(markup, "", false);
        let all: Vec<_> = all.into_iter().map(|(why, _)| why).collect();
        assert_eq!(all, Vec::from_iter(why), "{markup}");
    }
}

#[test]
fn the_base_is_read_as_the_host_reads_it() {
    for (base, host) in [
        ("https://cdn.test/#top", "cdn.test"),
        ("https://cdn.test/a b/", "cdn.test"),
        (
            &format!("https://cdn.test/{}", "a".repeat(crate::address::MAX_URL)),
            "app.test",
        ),
    ] {
        let markup = format!("<base href='{base}'><script src=a.js charset=utf-8></script>");
        let (all, _) = told(&markup, "", true);
        let why = if host == "cdn.test" { Site } else { Form };
        assert_eq!(all, [(why, host.into())], "{base}");
    }
}

#[test]
fn an_empty_script_is_no_loss_to_a_policy_that_does_not_read() {
    for (markup, want) in [("<script></script>", 0), ("<script src=a.js></script>", 1)] {
        let (all, runs) = told(markup, "sandbox allow-scripts", true);
        assert_eq!(all.len(), want, "{markup}");
        assert!(!runs);
    }
}

/// The key of an isolated page.
const PAGE: u64 = 3;

fn on(isolated: bool, page: &mut crate::Prepared) {
    if isolated {
        page.isolate(crate::isolate::Link {
            key: PAGE,
            call: crate::tests::isolate::relay,
        });
    }
}

/// How many of `markup`'s elements have run and how many still wait, as
/// told, after each async one is gathered from `source`, or refused. Both
/// engines tell the same.
fn turns(markup: &str, source: fn() -> Modules) -> (usize, Option<usize>, bool) {
    let [here, isolated] = [false, true].map(|isolated| {
        let told = turns_on(isolated, markup, source());
        crate::tests::isolate::release(PAGE);
        told
    });
    assert_eq!(here, isolated, "{markup}");
    here
}

fn turns_on(isolated: bool, markup: &str, mut source: Modules) -> (usize, Option<usize>, bool) {
    let b = Budget::new(32 << 20).unwrap();
    let mut host = Clock::default();
    let mut page = Session::prepare_async_scripts(markup, &b, &mut host, true, "https://app.test/")
        .unwrap()
        .unwrap();
    on(isolated, &mut page);
    let _ = page.gather_modules(&mut source);
    page.enable_dynamic_import(8);
    let started = page.start(OPTIONS, &mut host);
    let begun = started.is_ok();
    if let Ok(mut session) = started {
        while let Some(mut import) = session.take_import().unwrap() {
            let _ = import.gather(&mut source);
            session.deliver_import(&mut host, import).unwrap();
        }
    }
    let ran = host.steps.iter().filter(|step| **step == Step::Ran);
    let waiting = host.steps.iter().rev().find_map(|step| match step {
        Step::Waiting(count) => Some(*count),
        _ => None,
    });
    assert_eq!(host.steps.first(), Some(&Step::Found(2)), "{markup}");
    (ran.count(), waiting, begun)
}

#[test]
fn an_element_is_told_to_have_run_only_when_it_has() {
    const ONE: &str = "<div id=x></div><script>var output=x</script>";
    for (element, ran) in [
        ("<script>1</script>", 2),
        ("<script>throw 1</script>", 2),
        ("<script>)</script>", 1),
        ("<script type=module>)</script>", 1),
        ("<script type=module>throw 1</script>", 2),
        ("<script type=module>await 1; throw 1</script>", 2),
        ("<script src=/a.js></script>", 1),
        ("<script type=module>1</script>", 2),
        ("<script type=module>import './none'</script>", 1),
        ("<script type=module>import './syntax'</script>", 1),
        ("<script type=module src=./none></script>", 1),
        ("<script type=module async>1</script>", 2),
        ("<script type=module async>import './none'</script>", 1),
        ("<script type=module async src=./none></script>", 1),
        ("<script async src=./none></script>", 1),
        ("<script async src=classic></script>", 2),
    ] {
        let markup = format!("{ONE}{element}");
        assert_eq!(
            turns(&markup, Modules::default),
            (ran, Some(0), true),
            "{element}"
        );
    }
}

#[test]
fn a_page_given_up_before_its_scripts_tells_of_none_that_ran() {
    for element in [
        "<script type=module>import './main'</script>",
        "<script type=module src=./main></script>",
    ] {
        let source = || Modules {
            cancel_after: Some(0),
            ..Default::default()
        };
        let markup = format!("<script>1</script>{element}");
        assert_eq!(turns(&markup, source), (0, None, false), "{element}");
    }
}

#[test]
fn a_module_of_a_page_without_https_that_imports_is_told() {
    let markup = "<script type=module>import '/a.js'</script><script type=module>)</script>
        <script type=module>1</script>";
    for isolated in [false, true] {
        let b = Budget::new(32 << 20).unwrap();
        let mut host = Clock::default();
        let mut page =
            Session::prepare_async_scripts(markup, &b, &mut host, false, "http://app.test/")
                .unwrap()
                .unwrap();
        on(isolated, &mut page);
        page.start(OPTIONS, &mut host).unwrap();
        crate::tests::isolate::release(PAGE);
        assert_eq!(host.left_out, [(Insecure, String::new())], "{isolated}");
        let steps = [Step::Found(3), Step::Ran, Step::Waiting(0)];
        assert_eq!(host.steps, steps, "{isolated}");
    }
}

#[test]
fn a_script_in_noscript_is_none_of_a_page_shown_without() {
    let markup = "<body><noscript><script>1</script></noscript><script>1</script>
        <noscript><p><script src=/a.js></script></p></noscript>";
    let doc = td_html::document::parse(markup).unwrap();
    assert_eq!(crate::script::elements(&doc), 1);
}
