//! The issue pages through the session handler.
use super::*;

pub(in super::super::super) struct Site {
    pub(in super::super::super) fd: fs::File,
    pub(in super::super::super) token: String,
}

impl Site {
    pub(in super::super::super) fn get(&self, query: &str, status: u16) -> String {
        visit(&self.fd, query, &self.token, "", HOST, status)
    }

    pub(in super::super::super) fn post(&self, form: &str, status: u16) -> String {
        self.post_from(&format!("https://{HOST}"), form, status)
    }

    /// The same from a page of `origin`.
    pub(in super::super::super) fn post_from(
        &self,
        origin: &str,
        form: &str,
        status: u16,
    ) -> String {
        let site = if origin.ends_with(HOST) {
            "same-origin"
        } else {
            "cross-site"
        };
        let head = format!("CONTENT_LENGTH\0{}\0SCGI\x001\0REQUEST_METHOD\0POST\0PATH_INFO\0/issue\0QUERY_STRING\0\0HTTPS\0on\0HTTP_HOST\0{HOST}\0HTTP_COOKIE\0{}\0CONTENT_TYPE\0application/x-www-form-urlencoded\0HTTP_ORIGIN\0{origin}\0HTTP_SEC_FETCH_SITE\0{site}\0", form.len(), self.token);
        send(&self.fd, &head, form.as_bytes(), status)
    }

    fn saved(&self, form: &str, number: u64) {
        let text = self.post(form, 303);
        let to = format!("\r\nLocation: /?issue={number}\r\n");
        assert!(text.contains(&to), "{text}");
    }
}

pub(in super::super::super) fn site(f: &Fixture) -> (schedule::Service, Site) {
    let (service, fd) = handler(f);
    let token = pair(f, &fd);
    (service, Site { fd, token })
}

/// The same with its store at `run`.
pub(in super::super::super) fn site_over(f: &Fixture, run: &Path) -> (schedule::Service, Site) {
    let mut command = f.command(&["review-scgi", "repo", HOST, USER, "gateway"]);
    let (service, fd) = listening(f, command.env("TD_FORGE_RUN", run));
    let token = pair(f, &fd);
    (service, Site { fd, token })
}

fn part(all: &[u64], of: std::ops::Range<usize>) -> &[u64] {
    all.get(of).unwrap()
}

/// The issues a list shows, in its order.
fn numbers(page: &str) -> Vec<u64> {
    page.split(r#"<article><div><a href="/?issue="#)
        .skip(1)
        .map(|s| s.split_once('"').unwrap().0.parse().unwrap())
        .collect()
}

#[test]
#[ignore = "requires host Git"]
fn an_issue_is_filed_sorted_edited_and_closed_in_the_browser() {
    let (f, _) = start("sha1", "branch");
    f.run(&["issue-area", "repo", "add", "td-web"]);
    let (_service, site) = site(&f);
    let anon = visit(&site.fd, "issues=open", "", "", HOST, 401);
    assert!(!anon.contains("New issue"));
    let queue = site.get("", 200);
    assert!(
        queue.contains(r#"<a href="?issues=open">Issues</a>"#),
        "{queue}"
    );
    assert!(site.get("issues=open", 200).contains("No issues here."));
    let new = site.get("issues=new&area=td-web", 200);
    assert!(new.contains("<option selected>td-web</option>"), "{new}");
    assert!(new.contains("<option>other</option>"), "{new}");

    // A browser sends two bytes for a line end, and may send markup.
    site.saved(
        "new=issue&area=td-web&title=Dark+%3Cb%3Emode&text=One%0D%0A%0D%0A%09%3Cscript%3E%26amp%3B%0D%0A",
        1001,
    );
    let shown = f.run(&["issue", "repo", "1001"]);
    assert!(
        shown.starts_with("1 open unsorted td-web\nfiled alex "),
        "{shown}"
    );
    assert!(
        shown.ends_with("\n\nDark <b>mode\n\nOne\n\n\t<script>&amp;\n"),
        "{shown}"
    );
    let page = site.get("issue=1001", 200);
    assert!(page.contains("<h1>#1001 Dark &lt;b&gt;mode</h1>"), "{page}");
    let text = "One\n\n\t&lt;script&gt;&amp;amp;";
    assert!(page.contains(&format!("<pre class=\"commit\">{text}</pre>")));
    assert!(page.contains(&format!("maxlength=\"4096\">\n{text}</textarea>")));
    assert!(site.get("", 200).contains(">Issues (1)</a>"));

    site.saved("priority=1001.1&to=next", 1001);
    assert!(!site.get("", 200).contains(">Issues ("));
    let page = site.get("issue=1001", 200);
    assert!(
        page.contains(r#"<span class="badge">Next</span>"#),
        "{page}"
    );
    assert!(page.contains(r#"value="now""#) && !page.contains(r#"value="next""#));
    // An edit goes back to the area the issue has.
    let refused = site.post("edit=1001.2&area=gone&title=One&text=", 409);
    assert!(
        refused.contains("<option selected>td-web</option>"),
        "{refused}"
    );
    site.saved("edit=1001.2&area=other&title=Dark&text=", 1001);

    // A refused form comes back with what was typed.
    let stale = site.post("edit=1001.2&area=td-web&title=Mine&text=My+text", 409);
    assert!(stale.contains("Not saved: the issue changed"), "{stale}");
    assert!(stale.contains("<h1>#1001 Dark</h1>"), "{stale}");
    assert!(stale.contains(r#"value="Mine""#) && stale.contains("\nMy text</textarea>"));
    assert!(stale.contains(r#"name="edit" value="1001.3""#), "{stale}");
    assert!(
        stale.contains("<option selected>td-web</option>"),
        "{stale}"
    );
    // Its links work from /issue too.
    assert!(!stale.contains(r#"href="?"#) && !stale.contains(r#"action="?"#));
    let long = "t".repeat(121);
    let refused = site.post(&format!("new=issue&area=other&title={long}&text=Kept"), 422);
    assert!(refused.contains("Not saved: a title is") && refused.contains(&long));
    assert!(refused.contains("\nKept</textarea>"), "{refused}");
    let refused = site.post("new=issue&area=gone&title=One&text=", 409);
    assert!(refused.contains("not on the list"), "{refused}");
    assert!(refused.contains("<option selected>other</option>"));
    let new = site.get("issues=new&area=gone", 200);
    assert!(new.contains("<option selected>other</option>"), "{new}");
    let refused = site.post("close=1001.3&reason=a%0Ab", 422);
    assert!(refused.contains("Not saved: a reason is"), "{refused}");
    site.post("priority=1001.3&to=urgent", 400);
    for form in [
        "",
        "other=1",
        "new=1&area=other&title=One&text=",
        "new=issue&title=One&area=other&text=",
        "edit=1001&area=other&title=One&text=",
        "edit=1001.03&area=other&title=One&text=",
        "close=1001.3&reason=%zz",
        "reopen=1001.3&x=1",
    ] {
        site.post(form, 400);
    }
    site.post("reopen=1009.1", 404);

    // The owner sees who holds it and can end that.
    f.run(&["issue-claim", "repo", "1001", "work/a"]);
    let list = site.get("issues=open", 200);
    assert!(
        list.contains("claimed by ") && list.contains("work/a"),
        "{list}"
    );
    assert!(site
        .get("issues=open&find=dark", 200)
        .contains("claimed by "));
    let page = site.get("issue=1001", 200);
    assert!(
        page.contains(r#" UTC unless renewed. <button name="release" value="1001""#),
        "{page}"
    );
    site.saved("release=1001", 1001);
    assert!(!site.get("issue=1001", 200).contains("Claimed by"));
    let none = site.post("release=1001", 409);
    assert!(none.contains("no such claim"), "{none}");

    site.saved("close=1001.3&reason=done+%26+dusted", 1001);
    let page = site.get("issue=1001", 200);
    assert!(page.contains("Closed: done &amp; dusted</p>"), "{page}");
    assert!(page.contains(r#"name="reopen" value="1001.4""#) && !page.contains("<textarea"));
    let late = site.post("edit=1001.4&area=other&title=Late&text=Words", 409);
    assert!(late.contains("the issue is closed"), "{late}");
    assert!(late.contains("Late\n\nWords</pre>"), "{late}");
    assert_eq!(numbers(&site.get("issues=closed", 200)), [1001]);
    assert_eq!(numbers(&site.get("issues=open", 200)), []);
    site.saved("reopen=1001.4", 1001);
    assert_eq!(numbers(&site.get("issues=open", 200)), [1001]);
}

#[test]
#[ignore = "requires host Git"]
fn lists_are_paged_filtered_and_searched() {
    use td_db_types::Value::{self, Text, Uint};
    const SCHEMA: &[u8] = include_bytes!("../../../../forge.tdb");
    let (f, _) = start("sha1", "branch");
    f.run(&["issue-area", "repo", "add", "td-web"]);
    // 1001 to 1130, the odd ones of td-web, each tenth with a word.
    let titles: Vec<String> = (1001..=1130).map(|n| format!("Title {n}")).collect();
    let file: Vec<[Value<'_>; 4]> = (1001..=1130)
        .zip(&titles)
        .map(|(n, title)| {
            let area = if n % 2 == 1 { "td-web" } else { "other" };
            let text = if n % 10 == 0 {
                "It is a Zebra+100%"
            } else {
                ""
            };
            [Text(area), Text(title), Text(text), Text("operator")]
        })
        .collect();
    let calls: Vec<(&str, &[Value<'_>])> = file.iter().map(|a| ("file_issue", &a[..])).collect();
    assert!(f.db.txn_as(SCHEMA, &calls).1);
    f.run(&["issue-priority", "repo", "1005", "1", "now"]);
    f.run(&["issue-priority", "repo", "1010", "1", "later"]);
    let (_service, site) = site(&f);
    let list = |query: &str| numbers(&site.get(&format!("issues={query}"), 200));

    let first = site.get("issues=open", 200);
    let rest = (1001..=1130).rev().filter(|n| ![1005, 1010].contains(n));
    let all: Vec<u64> = [1005, 1010].into_iter().chain(rest).collect();
    assert_eq!(numbers(&first), part(&all, 0..50));
    for heading in ["<h2>Now</h2>", "<h2>Later</h2>", "<h2>Not sorted</h2>"] {
        assert_eq!(first.matches(heading).count(), 1);
    }
    assert!(first.contains(r#"href="/?issues=open&amp;page=2">Next page"#));
    assert!(!first.contains("Previous page"));
    assert_eq!(list("open&page=2"), part(&all, 50..100));
    let last = site.get("issues=open&page=3", 200);
    assert_eq!(numbers(&last), part(&all, 100..130));
    assert!(last.contains("Previous page") && !last.contains("Next page"));
    assert!(site
        .get("issues=open&page=4", 200)
        .contains("No issues here."));

    let web: Vec<u64> = all.iter().copied().filter(|n| n % 2 == 1).collect();
    assert_eq!(list("open&area=td-web&find=&page=2"), part(&web, 50..65));
    assert_eq!(list("open&area=&find=title+1005"), [1005]);
    let zebra: Vec<u64> = all.iter().copied().filter(|n| n % 10 == 0).collect();
    assert_eq!(list("open&find=zEBRA%2B100%25"), zebra);
    assert_eq!(list("open&area=td-web&find=zebra"), []);
    let page = site.get("issues=open&find=%22+t%26", 200);
    assert!(page.contains(r#"value="&quot; t&amp;""#), "{page}");
    let page = site.get("issues=open&find=title+1&page=2", 200);
    assert!(page.contains(r#"href="/?issues=open&amp;find=title%201&amp;page=3""#));

    // Closed in one transaction, so at one time: by number.
    let close: Vec<[Value<'_>; 4]> = (1011..=1130)
        .map(|n| [Uint(n), Uint(1), Text("done"), Text("operator")])
        .collect();
    let calls: Vec<(&str, &[Value<'_>])> = close.iter().map(|a| ("close_issue", &a[..])).collect();
    assert!(f.db.txn_as(SCHEMA, &calls).1);
    let page = site.get("issues=closed", 200);
    assert_eq!(numbers(&page), (1011..=1060).collect::<Vec<_>>());
    assert!(page.contains("Next page"));
    let page = site.get("issues=closed&page=3", 200);
    assert_eq!(numbers(&page), (1111..=1130).collect::<Vec<_>>());
    assert!(!page.contains("Next page"));
    let zebra: Vec<u64> = (1011..=1130).filter(|n| n % 10 == 0).collect();
    assert_eq!(list("closed&find=zebra"), zebra);

    for query in [
        "issues=",
        "issues=all",
        "issues=open&page=0",
        "issues=open&page=1&page=2",
        "issues=open&area=Web",
        "issues=open&other=1",
        "issues=open&find=%",
        "issues=closed&area=other",
        "issues=new&area=",
        "issue=01001",
    ] {
        site.get(query, 400);
    }
    site.get("issue=1200", 404);
    // An issue keeps an area that is gone, and its form offers it.
    f.run(&["issue-area", "repo", "remove", "td-web"]);
    assert!(site
        .get("issue=1001", 200)
        .contains("<option selected>td-web</option>"));
    assert!(!site.get("issues=new", 200).contains("td-web"));
}

/// The text shows a mark in place of what its reader would not see; the
/// form that edits it holds the text as it is.
#[test]
#[ignore = "requires host Git"]
fn invisible_characters_in_an_issue_are_marked_outside_its_form() {
    let (f, _) = start("sha1", "branch");
    let (_service, site) = site(&f);
    site.saved(
        "new=issue&area=other&title=A%E2%80%8Bb&text=c%F3%A0%81%81d",
        1001,
    );
    assert!(site
        .get("issues=open", 200)
        .contains(">A<em>U+200B</em>b</a>"));
    let page = site.get("issue=1001", 200);
    assert!(page.contains("<h1>#1001 A<em>U+200B</em>b</h1>"), "{page}");
    assert!(page.contains("<pre class=\"commit\">c<em>U+E0041</em>d</pre>"));
    assert!(page.contains("value=\"A\u{200b}b\"") && page.contains("\nc\u{e0041}d</textarea>"));
}
