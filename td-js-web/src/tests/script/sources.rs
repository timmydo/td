//! The url-matching rules of CSP3 §6.7.2, by its algorithms' steps.
use super::policy::prepare;
use crate::script::{
    Policy,
    Resource::{self, Base, Font, Form, Image, Style},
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
        let rules = Resources::of(&b, &page, std::iter::once(&policy)).unwrap();
        for kind in [Image, Style, Font, Base, Form] {
            assert_eq!(rules.admits(kind, &page, false), allowed, "{fields:?}");
        }
    }
}

/// CSP3 §6.3.1 and §6.3.2: neither directive has a fallback, and each of
/// several policies must agree.
#[test]
fn a_base_and_a_form_are_judged_by_their_own_lists_alone() {
    let (own, cdn) = ("https://app.test/x", "https://cdn.test/x");
    for (fields, base, form) in [
        (&["default-src 'none'"][..], [true, true], [true, true]),
        (&["base-uri 'none'"], [false, false], [true, true]),
        (&["base-uri"], [false, false], [true, true]),
        (&["base-uri 'self'"], [true, false], [true, true]),
        (&["base-uri *.test"], [true, true], [true, true]),
        (&["base-uri https:"], [true, true], [true, true]),
        (&["form-action 'none'"], [true, true], [false, false]),
        (&["form-action"], [true, true], [false, false]),
        (&["form-action 'self'"], [true, true], [true, false]),
        (&["form-action 'self' cdn.test"], [true, true], [true, true]),
        (&["form-action cdn.test"], [true, true], [false, true]),
        (&["form-action cdn.test/y"], [true, true], [false, false]),
        (
            &["form-action *, form-action 'self'"],
            [true, true],
            [true, false],
        ),
        (
            &["form-action 'self'; form-action *"],
            [true, true],
            [true, false],
        ),
    ] {
        for (kind, want) in [(Base, base), (Form, form)] {
            let got = [own, cdn].map(|url| admits(fields, kind, url, false));
            assert_eq!(got, want, "{fields:?} {kind:?}");
        }
    }
    assert!(admits(&["form-action cdn.test/y"], Form, cdn, true));
}

/// One host over each scheme and port, with which of its servers it is.
const PORTS: [(&str, &str); 8] = [
    ("http://app.test/", "http"),
    ("http://app.test:80/", "http"),
    ("http://app.test:443/", "http 443"),
    ("http://app.test:8080/", "http 8080"),
    ("https://app.test/", "https"),
    ("https://app.test:80/", "https 80"),
    ("https://app.test:443/", "https"),
    ("https://app.test:8080/", "https 8080"),
];

#[test]
fn a_page_over_http_is_itself_over_https_too() {
    let b = Budget::new(1 << 20).unwrap();
    let mut policy = Policy::new(&b).unwrap();
    assert!(policy.header("form-action 'self'"));
    for (page, at) in PORTS {
        let from = Url::parse(page).unwrap();
        let rules = Resources::of(&b, &from, std::iter::once(&policy)).unwrap();
        for (url, to) in PORTS {
            let own =
                at == to || matches!((at, to), ("http", "https") | ("http 8080", "https 8080"));
            let admitted = rules.admits(Form, &Url::parse(url).unwrap(), false);
            assert_eq!(admitted, own, "{page} {url}");
        }
        let other = Url::parse("https://www.app.test/").unwrap();
        assert!(!rules.admits(Form, &other, false), "{page}");
    }
}

#[test]
fn an_upgrade_binds_requests_and_forms_but_only_links_to_the_page_itself() {
    let rules = |fields: &[&str]| {
        let page = prepare(SCRIPT, fields).unwrap();
        page.rules().unwrap().try_clone().unwrap()
    };
    let url = |text: &str| Url::parse(text).unwrap();
    let plain = rules(&["img-src *"]);
    let upgrading = rules(&["img-src *", "Upgrade-Insecure-Requests"]);
    assert!(!plain.upgrades() && upgrading.upgrades());
    for (asked, request, link) in [
        ("http://app.test/a", "https://app.test/a", true),
        ("http://cdn.test/a", "https://cdn.test/a", false),
        ("http://app.test:8080/a", "https://app.test:8080/a", false),
        ("http://127.0.0.1/a", "http://127.0.0.1/a", false),
        ("https://cdn.test/a", "https://cdn.test/a", false),
    ] {
        assert_eq!(plain.upgraded(url(asked)), url(asked));
        assert_eq!(upgrading.upgraded(url(asked)), url(request));
        let followed = if link { request } else { asked };
        assert_eq!(upgrading.followed(url(asked)), url(followed), "{asked}");
    }
}

#[test]
fn a_link_is_the_pages_own_over_the_schemes_own_ports_alone() {
    let b = Budget::new(1 << 20).unwrap();
    let mut policy = Policy::new(&b).unwrap();
    assert!(policy.header("upgrade-insecure-requests"));
    for (page, at) in PORTS {
        let from = Url::parse(page).unwrap();
        let rules = Resources::of(&b, &from, std::iter::once(&policy)).unwrap();
        for (link, to) in PORTS {
            let link = Url::parse(link).unwrap();
            let followed = match (at, to) {
                ("http" | "https", "http") | ("http 443", "http 443") => "https://app.test/",
                ("http 8080" | "https 8080", "http 8080") => "https://app.test:8080/",
                _ => &link.text(),
            };
            let got = rules.followed(link.clone());
            assert_eq!(got.text(), followed, "{page} {}", link.text());
        }
    }
}

#[test]
fn a_forms_navigation_keeps_only_what_its_page_said_of_forms() {
    let b = Budget::new(1 << 20).unwrap();
    let kept = |fields: &[&str]| {
        let page = prepare(SCRIPT, fields).unwrap();
        page.rules().unwrap().forms(&b).unwrap()
    };
    assert!(kept(&["img-src 'none'; base-uri 'none'"]).is_none());
    let rules = kept(&["img-src 'none'; form-action cdn.test"]).unwrap();
    let to = |text: &str| rules.admits(Form, &Url::parse(text).unwrap(), true);
    assert!(to("https://cdn.test/") && !to("https://app.test/"));
    assert!(!rules.judges(Image));
    let upgrading = kept(&["upgrade-insecure-requests"]).unwrap();
    assert!(upgrading.upgrades() && !upgrading.judges(Form));
}
