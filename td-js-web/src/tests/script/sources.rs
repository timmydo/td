//! The url-matching rules of CSP3 §6.7.2, by its algorithms' steps.
use super::policy::prepare;
use crate::script::{
    Policy,
    Resource::{self, Font, Image, Style},
    Resources,
};
use td_alloc::Budget;
use td_url::Url;

const SCRIPT: &str = "<script>1</script>";

/// Each policy also lets the page's one inline script run, without which
/// there is no scripted page to ask.
fn admits(fields: &[&str], kind: Resource, url: &str, redirected: bool) -> bool {
    let fields: Vec<String> = fields
        .iter()
        .map(|field| {
            let all = field.split(',');
            let all: Vec<_> = all
                .map(|policy| format!("{policy}; script-src 'unsafe-inline'"))
                .collect();
            all.join(",")
        })
        .collect();
    let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
    let page = prepare(SCRIPT, &fields).unwrap();
    let url = Url::parse(url).unwrap();
    page.resources().unwrap().admits(kind, &url, redirected)
}

#[test]
fn a_source_expression_matches_scheme_host_port_and_path() {
    for (source, url, matches) in [
        // Without a list everything goes, with an empty one nothing.
        ("*", "https://cdn.test/a.png", true),
        ("*", "https://cdn.test:8443/a.png", true),
        ("", "https://app.test/a.png", false),
        ("'none'", "https://app.test/a.png", false),
        // The page's own origin, whole.
        ("'self'", "https://app.test/a.png", true),
        ("'SELF'", "https://app.test/a.png", true),
        ("'self'", "https://app.test:8443/a.png", false),
        ("'self'", "https://www.app.test/a.png", false),
        // Schemes.
        ("https:", "https://cdn.test/a.png", true),
        ("HTTPS:", "https://cdn.test:8443/a.png", true),
        ("http:", "https://cdn.test/a.png", true),
        ("data:", "https://cdn.test/a.png", false),
        ("ftp://cdn.test", "https://cdn.test/a.png", false),
        ("http://cdn.test", "https://cdn.test/a.png", true),
        ("https://cdn.test", "https://cdn.test/a.png", true),
        // Hosts.
        ("cdn.test", "https://cdn.test/a.png", true),
        ("CDN.test", "https://cdn.test/a.png", true),
        ("cdn.test", "https://a.cdn.test/a.png", false),
        ("cdn.test", "https://cdn.test.evil.test/a.png", false),
        ("cdn.test", "https://notcdn.test/a.png", false),
        ("*.cdn.test", "https://a.cdn.test/a.png", true),
        ("*.cdn.test", "https://a.b.cdn.test/a.png", true),
        ("*.cdn.test", "https://cdn.test/a.png", false),
        ("*.cdn.test", "https://notcdn.test/a.png", false),
        ("https://*.cdn.test", "https://a.cdn.test/a.png", true),
        ("https://*", "https://a.cdn.test/a.png", true),
        ("a.*.test", "https://a.cdn.test/a.png", false),
        ("*cdn.test", "https://a.cdn.test/a.png", false),
        ("203.0.113.7", "https://203.0.113.7/a.png", false),
        ("*.0.113.7", "https://203.0.113.7/a.png", false),
        ("[2001:db8::1]", "https://[2001:db8::1]/a.png", false),
        ("127.0.0.1", "https://127.0.0.1/a.png", true),
        ("*.0.0.1", "https://127.0.0.1/a.png", false),
        ("*.1", "https://127.0.0.1/a.png", false),
        ("*..cdn.test", "https://a.cdn.test/a.png", false),
        // An address is no domain, so no host stands for it, while the
        // wildcard and a scheme take any.
        ("https://*", "https://203.0.113.7/a.png", false),
        ("*:*", "https://203.0.113.7/a.png", false),
        ("*/", "https://[2001:db8::1]/a.png", false),
        ("*", "https://203.0.113.7/a.png", true),
        ("*", "https://[2001:db8::1]/a.png", true),
        ("https:", "https://203.0.113.7/a.png", true),
        // Ports.
        ("cdn.test", "https://cdn.test:8443/a.png", false),
        ("cdn.test:8443", "https://cdn.test:8443/a.png", true),
        ("cdn.test:8443", "https://cdn.test/a.png", false),
        ("cdn.test:443", "https://cdn.test/a.png", true),
        ("cdn.test:*", "https://cdn.test:8443/a.png", true),
        ("*:*", "https://cdn.test:8443/a.png", true),
        ("cdn.test:", "https://cdn.test/a.png", false),
        ("cdn.test:+443", "https://cdn.test/a.png", false),
        ("cdn.test:99999", "https://cdn.test/a.png", false),
        // Paths.
        ("cdn.test/", "https://cdn.test/a.png", true),
        ("cdn.test/img/", "https://cdn.test/img/a.png", true),
        ("cdn.test/img/", "https://cdn.test/img/b/a.png", true),
        ("cdn.test/img/", "https://cdn.test/img", false),
        ("cdn.test/img/", "https://cdn.test/images/a.png", false),
        ("cdn.test/img", "https://cdn.test/img/a.png", false),
        ("cdn.test/a.png", "https://cdn.test/a.png?v=2", true),
        ("cdn.test/A.png", "https://cdn.test/a.png", false),
        ("cdn.test/%61.png", "https://cdn.test/a.png", true),
        ("cdn.test/%zz", "https://cdn.test/%zz", false),
        ("cdn.test/%6", "https://cdn.test/%6", false),
        ("cdn.test//a", "https://cdn.test//a", false),
        ("cdn.test/a.png?v=2", "https://cdn.test/a.png?v=2", false),
        // What is no URL grants none.
        ("'nonce-abc'", "https://app.test/a.png", false),
        ("'unsafe-inline'", "https://app.test/a.png", false),
        ("'strict-dynamic'", "https://app.test/a.png", false),
        ("//cdn.test", "https://cdn.test/a.png", false),
        ("https://", "https://cdn.test/a.png", false),
        ("cdn.test other.test", "https://other.test/a.png", true),
        ("nonsense! cdn.test", "https://cdn.test/a.png", true),
    ] {
        let policy = format!("img-src {source}");
        assert_eq!(
            admits(&[&policy], Image, url, false),
            matches,
            "{source} for {url}"
        );
    }
}

#[test]
fn a_redirect_is_judged_without_the_path_but_with_all_else() {
    for (source, url, matches) in [
        ("cdn.test/img/", "https://cdn.test/else/a.png", true),
        ("cdn.test/img/", "https://other.test/img/a.png", false),
        ("cdn.test:8443/img", "https://cdn.test/img", false),
        ("https://*/img/", "https://203.0.113.7/a.png", false),
        // A path that does not read is no path left out.
        ("cdn.test/a.png?v=2", "https://cdn.test/a.png", false),
        ("cdn.test/a#b", "https://cdn.test/a", false),
        ("cdn.test/%zz", "https://cdn.test/a", false),
        ("cdn.test/[a]/", "https://cdn.test/a", false),
        ("'self'", "https://cdn.test/", false),
    ] {
        let policy = format!("img-src {source}");
        assert_eq!(admits(&[&policy], Image, url, true), matches, "{source}");
    }
}

#[test]
fn each_kind_takes_its_own_directive_then_the_fallbacks_and_all_policies_agree() {
    let url = "https://cdn.test/x";
    for (fields, image, style, font) in [
        (&[][..], true, true, true),
        (&["object-src 'none'"], true, true, true),
        (&["connect-src 'none'"], true, true, true),
        (&["default-src 'self'"], false, false, false),
        (
            &["default-src 'none'; img-src cdn.test"],
            true,
            false,
            false,
        ),
        (&["default-src cdn.test; img-src 'self'"], false, true, true),
        (
            &["default-src 'none'; style-src cdn.test"],
            false,
            true,
            false,
        ),
        (
            &["style-src cdn.test; style-src-elem 'self'"],
            true,
            false,
            true,
        ),
        (&["img-src cdn.test; img-src 'none'"], true, true, true),
        (&["img-src 'none'; img-src cdn.test"], false, true, true),
        (&["img-src cdn.test, img-src 'self'"], false, true, true),
        (&["font-src cdn.test", "font-src 'self'"], true, true, false),
        (
            &["font-src https:", "default-src cdn.test"],
            true,
            true,
            true,
        ),
    ] {
        for (kind, want) in [(Image, image), (Style, style), (Font, font)] {
            assert_eq!(
                admits(fields, kind, url, false),
                want,
                "{fields:?} {kind:?}"
            );
        }
    }
    let html =
        format!("{SCRIPT}<meta http-equiv=content-security-policy content=\"img-src 'self'\">");
    let page = prepare(&html, &["img-src cdn.test"]).unwrap();
    let both = |url| {
        let url = Url::parse(url).unwrap();
        page.resources().unwrap().admits(Image, &url, false)
    };
    assert!(!both(url) && !both("https://app.test/x"));
}

#[test]
fn a_policy_that_refused_a_field_allows_nothing() {
    let b = Budget::new(1 << 20).unwrap();
    let page = Url::parse("https://app.test/").unwrap();
    for (fields, allowed) in [
        (&["img-src *; style-src *; font-src *"][..], true),
        (&["sandbox"], false),
        (&["img-src *; style-src *; font-src *", "sandbox"], false),
        (&["img-src *, "], false),
    ] {
        let mut policy = Policy::new(&b).unwrap();
        let read = fields.iter().all(|field| policy.header(field));
        assert_eq!(read, allowed, "{fields:?}");
        let rules = Resources::of(&b, page.clone(), std::iter::once(&policy)).unwrap();
        for kind in [Image, Style, Font] {
            assert_eq!(rules.admits(kind, &page, false), allowed, "{fields:?}");
        }
    }
}
