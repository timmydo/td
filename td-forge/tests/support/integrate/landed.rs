//! The page of what landed on main.
use super::*;
use crate::inbox::integrate::review::{get, request, sessions::issues};

const RULES: &str = "auto-land 1\napprove-agents\nkeep a/key\nkeep b/\n";
const SAID: &str =
    "## For the owner\n\nIt adds a <b>file</b>.\n\n## Findings\n\n- Low: a name & more.\n";

fn pile() -> Pile {
    Pile::on(world("candidate", RULES))
}

/// Push one file on a branch of its own and prepare it.
fn propose(pile: &Pile, topic: &str, file: &str) {
    pile.start(topic, &pile.base);
    pile.push(topic, file, "new\n");
    pile.prepare();
}

/// Let it land by itself, with a review.
fn by_itself(pile: &Pile, topic: &str, text: &str) {
    let main = pile.main();
    pile.f.run(LAND);
    pile.plan(topic)
        .pass_on(&pile.f, topic, &pin_on(&pile.f, topic), 0);
    opinion::review_on(&pile.f, topic, "comment", text);
    pile.f.run(LAND);
    assert_ne!(pile.main(), main);
}

/// The page's entries, the newest first.
fn entries(page: &str) -> Vec<String> {
    let parts = page.split(r#"<section class="landing""#).skip(1);
    parts.map(str::to_owned).collect()
}

fn page(pile: &Pile) -> String {
    view(&pile.f, "landed")
}

#[test]
#[ignore = "requires host Git"]
fn what_landed_is_listed_with_who_decided_and_what_its_review_says() {
    let pile = pile();
    let f = &pile.f;
    assert!(page(&pile).contains("Nothing has landed yet."));
    // The policy approves one, the owner another, and one lands by hand.
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/one.rs", "one\n");
    pile.push(LOWER, "a/two.rs", "two\n");
    pile.prepare();
    by_itself(&pile, LOWER, SAID);
    pile.start(UPPER, &pile.base);
    pile.commit(UPPER, "a/key", "changed\n");
    pile.push(UPPER, "b/new.rs", "new\n");
    pile.prepare();
    stands(&pile, UPPER);
    by_itself(&pile, UPPER, "No headings.");
    propose(&pile, TOP, "a/top.rs");
    pile.land(TOP);

    let html = page(&pile);
    let [top, upper, lower] = &entries(&html).try_into().unwrap();
    // One day, or two around midnight.
    assert!((1..=2).contains(&html.matches("<h2>").count()), "{html}");
    for (entry, title) in [
        (top, "a/top.rs: new"),
        (upper, "a/key: changed"),
        (lower, "a/one.rs: one"),
    ] {
        let (head, rest) = entry.split_once("</h3>").unwrap();
        assert!(head.contains(title), "{entry}");
        assert!(rest.contains(r#">See the changes</a>"#), "{entry}");
    }
    assert!(top.contains("Landed by hand without checks, without a review."));
    assert!(top.contains("work/top"), "{top}");
    assert!(top.contains("1 file "), "{top}");
    assert!(upper.contains("You approved it."), "{upper}");
    assert!(lower.contains("The policy approved it."), "{lower}");
    assert!(lower.contains("2 files "), "{lower}");
    assert!(lower.contains(r#"<b class="add">+2</b>"#), "{lower}");
    // The review's first part is there to read, the findings are folded.
    let shown = visible(&format!("<main>{lower}"));
    assert!(
        shown.contains("It adds a &lt;b&gt;file&lt;/b&gt;."),
        "{shown}"
    );
    assert!(
        shown.contains("Findings: Approved with comments"),
        "{shown}"
    );
    assert!(shown.contains("1 more commit"), "{shown}");
    assert!(!shown.contains("a name &amp; more"), "{shown}");
    assert!(lower.contains("a name &amp; more"), "{lower}");
    assert!(lower.contains("<li>a/two.rs: two</li>"), "{lower}");
    assert!(upper.contains("The review: Approved with comments"));
    // What the owner keeps comes before anything else, and only there.
    let kept = "Changes what you keep for yourself:";
    assert!(upper.contains(kept) && upper.contains("<code>a/key</code>, <code>b/</code>"));
    assert!(upper.find(kept) < upper.find("work/upper"), "{upper}");
    assert!(!lower.contains(kept) && !top.contains(kept));
    // The link leads to what the push changed.
    let link = lower.split_once(r#"href="?"#).unwrap().1;
    let push = view(f, link.split_once('"').unwrap().0);
    assert!(push.contains("a/two.rs"), "{push}");
    // Lines are counted once: what was kept of them is what is shown.
    let root = f.scratch.join("repo");
    let kept = fs::read_dir(&root).unwrap().map(|e| e.unwrap().path());
    let kept = kept.filter(|p| p.to_str().unwrap().contains("landed-size-"));
    let kept: Vec<_> = kept.collect();
    assert_eq!(kept.len(), 3);
    for path in &kept {
        fs::write(path, "9 8 7 0\n").unwrap();
    }
    let again = page(&pile);
    assert_eq!(again.matches("9 files ").count(), 3, "{again}");
    // One that is torn is counted anew.
    for path in &kept {
        fs::write(path, "9 8").unwrap();
    }
    assert_eq!(page(&pile), html);
    // Old notes go with a view that counts, and only then.
    let old = root.join(format!("landed-size-{}", "0".repeat(64)));
    fs::write(&old, "1 1 1 0\n").unwrap();
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 86_400);
    let file = fs::File::options().append(true).open(&old).unwrap();
    file.set_modified(long_ago).unwrap();
    page(&pile);
    assert!(old.exists());
    fs::remove_file(kept.first().unwrap()).unwrap();
    assert_eq!(page(&pile), html);
    assert!(!old.exists() && kept.iter().all(|path| path.exists()));
    // Nothing the forge counts for itself is shown.
    let words = visible(&html);
    for hidden in [pile.main(), "revision".into(), "generation".into()] {
        assert!(!words.contains(&hidden), "{hidden}: {words}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn what_landed_since_the_owner_looked_is_marked() {
    let pile = pile();
    let f = &pile.f;
    let new = r#"<span class="badge good">New</span>"#;
    propose(&pile, LOWER, "a/one.rs");
    pile.land(LOWER);
    let queue = view(f, "");
    assert!(queue.contains(r#"<a href="?landed">Landed</a>"#), "{queue}");
    // Reading marks nothing, and nothing is new until all was seen once.
    let first = page(&pile);
    assert_eq!(page(&pile), first);
    assert!(!first.contains(new), "{first}");
    let seen = form(&first, "seen");
    assert_eq!(done(f, &seen), "landed");
    assert!(page(&pile).contains("Nothing new since you marked all as seen, "));

    propose(&pile, UPPER, "a/two.rs");
    pile.land(UPPER);
    propose(&pile, TOP, "a/three.rs");
    pile.land(TOP);
    let queue = view(f, "");
    let link = r#"<a href="?landed">Landed (2 new)</a>"#;
    assert!(queue.contains(link), "{queue}");
    let html = page(&pile);
    let marks: Vec<_> = entries(&html).iter().map(|e| e.contains(new)).collect();
    assert_eq!(marks, [true, true, false]);
    assert!(html.contains("<strong>2 new</strong>"), "{html}");
    // Every device reads the same mark, and an old page takes none back.
    done(f, &form(&html, "seen"));
    let note = fs::read_dir(f.scratch.join("repo"))
        .unwrap()
        .map(|e| e.unwrap().path());
    let mut note = note.filter(|p| p.to_str().unwrap().contains("landed-seen-"));
    let note = note.next().unwrap();
    let marked = fs::read(&note).unwrap();
    done(f, &seen);
    assert_eq!(fs::read(&note).unwrap(), marked);
    assert!(!page(&pile).contains(new));
    // Before the first landing there is nothing, and no link on.
    let html = view(f, "landed=1");
    assert!(html.contains("Nothing landed in this stretch."), "{html}");
    assert!(!html.contains("Earlier landings"), "{html}");
    get(&mut request(f, "landed=0"), 400);
    get(&mut request(f, "landed=x"), 400);
    // What has not landed cannot be seen.
    post(f, "seen=999999", 409);
    for bad in ["seen=", "seen=0", "seen=x"] {
        post(f, bad, 400);
    }
    let mut other = submit(f, &seen);
    other.env("HTTP_ORIGIN", "https://elsewhere.test");
    get(&mut other, 403);
    // A mark that cannot be read marks nothing.
    let root = f.scratch.join("repo");
    let note = fs::read_dir(&root).unwrap().map(|e| e.unwrap().path());
    let note = note.filter(|p| p.to_str().unwrap().contains("landed-seen-"));
    let [note] = note.collect::<Vec<_>>().try_into().unwrap();
    fs::write(note, "torn").unwrap();
    assert!(page(&pile).contains("Nothing is marked as new yet."));
}

/// Main was set back, so its history lacks what landed.
#[test]
#[ignore = "requires host Git"]
fn a_landing_that_main_no_longer_has_is_still_listed() {
    let pile = pile();
    let f = &pile.f;
    propose(&pile, LOWER, "a/one.rs");
    pile.land(LOWER);
    let main = pile.main();
    let text = page(&pile);
    assert!(text.contains("a/one.rs: new"), "{text}");
    f.git(&["checkout", "-q", "-B", "rewind", &pile.base]);
    fs::write(f.scratch.join("a/x.rs"), "back\n").unwrap();
    f.git(&["commit", "-q", "-am", "rewound"]);
    f.git(&[
        "bundle",
        "create",
        "-q",
        "rewind.bundle",
        "refs/heads/rewind",
    ]);
    f.run(&[
        "update-refs",
        "repo",
        "refs/heads/rewind",
        "-",
        "rewind.bundle",
    ]);
    f.run(&["set-main", "repo", "refs/heads/rewind", &main, "why"]);
    let html = page(&pile);
    let [entry] = entries(&html).try_into().unwrap();
    assert!(entry.contains("Main no longer has it"), "{entry}");
    let (head, _) = entry.split_once("</h3>").unwrap();
    assert!(head.contains("work/lower"), "{entry}");
}

/// The rest of the push was prepared at another time than what landed of it.
#[test]
#[ignore = "requires host Git"]
fn a_landed_prefix_has_the_time_of_its_own_candidate() {
    let pile = pile();
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/one.rs", "one\n");
    pile.push(LOWER, "a/two.rs", "two\n");
    pile.prepare();
    let first = f.git(&["rev-parse", &format!("{}~1", local(LOWER))]);
    pile.select(LOWER, &first);
    let plan = pile.plan(LOWER);
    plan.pass_on(f, LOWER, &pin_on(f, LOWER), 0);
    plan.approve(f, "1");
    f.run(&plan.land());
    let html = page(&pile);
    let [before] = entries(&html).try_into().unwrap();
    assert!(before.contains("Only the first commits of the push"));
    assert!(before.contains("Landed by hand,"), "{before}");
    assert!(before.contains(" &middot; after "), "{before}");
    // Stored with a time of 1970.
    pretend(&pile, LOWER, &pile.tip(LOWER));
    assert_eq!(page(&pile), html);
}

/// Post a form about one entry and return where it leads.
fn fix(site: &issues::Site, entry: &str, words: &str) -> String {
    let answer = site.post(&format!("{}&text={words}", form(entry, "fix")), 303);
    let to = answer.split_once("\r\nLocation: /?").unwrap().1;
    to.split_once("\r\n").unwrap().0.to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn an_entry_files_an_issue_and_shows_what_becomes_of_it() {
    let pile = pile();
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/one.rs", "one\n");
    pile.push(LOWER, "a/two.rs", "two\n");
    pile.prepare();
    pile.land(LOWER);
    propose(&pile, UPPER, "a/three.rs");
    pile.land(UPPER);
    assert!(!page(&pile).contains("name=\"fix\""));

    let (_service, site) = issues::site(f);
    let html = site.get("landed", 200);
    let [upper, lower] = entries(&html).try_into().unwrap();
    let words = "Name+it+%3Cb%3Eplainly%3C%2Fb%3E.%0D%0ATwice+is+enough.";
    let to = fix(&site, &lower, words);
    // Back to the same entry, which says so.
    let (query, anchor) = to.split_once('#').unwrap();
    assert_eq!(query, "landed");
    assert!(lower.starts_with(&format!(r#" id="{anchor}""#)), "{lower}");
    let html = site.get(query, 200);
    let [first, second] = entries(&html).try_into().unwrap();
    let link = r##"Fix forward: <a href="/?issue=1001">#1001 Name it &lt;b&gt;plainly&lt;/b&gt;.</a> &middot; open</p>"##;
    assert!(second.contains(link), "{second}");
    assert!(!first.contains("#1001"), "{first}");
    // What an agent reads names the landing, the commits and the files.
    let issue = f.run(&["issue", "repo", "1001"]);
    let short = |id: &str| id.get(..12).unwrap().to_owned();
    let commit = anchor.strip_prefix('c').unwrap();
    let (head, text) = issue.split_once("\n\n").unwrap();
    assert!(head.contains("open unsorted other"), "{head}");
    assert!(text.starts_with(&format!(
        "Name it <b>plainly</b>.\n\nLanded PR: work/lower, commit {commit}\n\nName it <b>plainly</b>.\nTwice is enough.\n\nIts commits on main:\n- "
    )), "{text}");
    assert!(
        text.contains(&format!("\n- {commit} a/two.rs: two\n")),
        "{text}"
    );
    assert!(text.contains(" a/one.rs: one\n"), "{text}");
    let files = "Files it changed:\n- a/one.rs\n- a/two.rs\n";
    assert!(text.ends_with(files), "{text}");
    assert!(!text.contains(&pile.main()) && short(&pile.main()) != commit);

    // Who works on it, and that it is done.
    let state = |says: &str| {
        let html = site.get("landed", 200);
        let [_, lower] = entries(&html).try_into().unwrap();
        assert!(
            lower.contains(&format!("</a> &middot; {says}</p>")),
            "{lower}"
        );
    };
    f.run(&["issue-claim", "repo", "1001", "work/fix"]);
    state("open, worked on in <bdi>work/fix</bdi>");
    site.post("close=1001.1&reason=Done", 303);
    state("closed");
    site.post("reopen=1001.2", 303);
    state("open");
    // An issue that anyone files with that first line is found as well, and
    // one whose text names it no more is not.
    let line = format!("Landed PR: work/upper, commit {}", short(&pile.main()));
    let body = format!(
        "new=issue&area=other&title=By+hand&text={}",
        line.replace(' ', "+")
            .replace(',', "%2C")
            .replace(':', "%3A")
            .replace('/', "%2F")
    );
    site.post(&body, 303);
    site.post("edit=1001.3&area=other&title=Apart&text=Apart", 303);
    let [first, second] = entries(&site.get("landed", 200)).try_into().unwrap();
    assert!(first.contains("#1002 By hand"), "{first}");
    assert!(!second.contains("#1001"), "{second}");
    // From an earlier page the way back is to that page.
    let next = form(&first, "fix");
    let generation = next
        .strip_prefix("fix=")
        .unwrap()
        .split_once('.')
        .unwrap()
        .0;
    let html = site.get(&format!("landed={generation}"), 200);
    let [only] = entries(&html).try_into().unwrap();
    let to = fix(&site, &only, "Again");
    assert_eq!(to, format!("landed={generation}#{anchor}"));
    assert!(upper.contains("name=\"fix\""));
}

#[test]
#[ignore = "requires host Git"]
fn a_refused_fix_keeps_what_was_typed() {
    let pile = pile();
    propose(&pile, LOWER, "a/one.rs");
    pile.land(LOWER);
    let (_service, site) = issues::site(&pile.f);
    let [entry] = entries(&site.get("landed", 200)).try_into().unwrap();
    let value = form(&entry, "fix");
    let send = |text: &str, status| site.post(&format!("{value}&text={text}"), status);
    let long = "w".repeat(4090);
    for (text, typed, why) in [
        ("+%0A", "", "say what should be different"),
        (&long, &long, "it is too long. An issue holds 4096 bytes"),
        ("a%01%3Ci%3E", "a", "the text holds a control character"),
    ] {
        let html = send(text, 422);
        assert!(html.contains(&format!("Not saved: {why}")), "{html}");
        assert!(html.contains(&format!("{value}\"").replace("fix=", "name=\"fix\" value=\"")));
        assert!(html.contains(typed) && !html.contains("<i>"), "{html}");
        assert!(html.contains(r#"<a href="/?landed#c"#), "{html}");
    }
    // One that names no landing, or another than the log has there.
    let (start, commit) = value.rsplit_once('.').unwrap();
    let other = "0".repeat(commit.len());
    for form in [format!("{start}.{other}"), format!("fix=999999.0.{commit}")] {
        let html = site.post(&format!("{form}&text=My+words"), 409);
        assert!(html.contains("does not have this landing"), "{html}");
        assert!(html.contains("\nMy words</textarea>"), "{html}");
    }
    // As many characters as the field takes, at nine bytes each.
    let html = send(&"%E8%AA%9E".repeat(4096), 422);
    assert!(html.contains(&"\u{8a9e}".repeat(4096)));
    for bad in [
        "fix=1",
        "fix=1&text=x",
        "fix=0.0.a&text=x",
        "fix=1.x.a&text=x",
        "fix=1.0.%22x&text=x",
    ] {
        site.post(bad, 400);
    }
    assert_eq!(pile.f.run(&["issues", "repo"]), "");
}

#[test]
#[ignore = "requires host Git"]
fn a_fix_that_the_store_refuses_keeps_what_was_typed() {
    let pile = pile();
    propose(&pile, LOWER, "a/one.rs");
    pile.land(LOWER);
    let gate = stalled::Gate::new(&pile.f);
    let (_service, site) = issues::site_over(&pile.f, gate.run.path());
    let [entry] = entries(&site.get("landed", 200)).try_into().unwrap();
    let send = format!("{}&text=My+%3Cwords", form(&entry, "fix"));
    for (shut, status, why) in [(false, 507, "has no room now"), (true, 503, "is busy")] {
        if shut {
            gate.shut();
        } else {
            gate.always(stalled::Says::Room);
        }
        let html = stalled::all_at_once(&site, status, &[&send]).remove(0);
        assert!(html.contains(&format!("store {why}, so this was not done.")));
        assert!(html.contains("\nMy &lt;words</textarea>"), "{html}");
        assert!(!html.contains("not certain"), "{html}");
    }
    gate.next(&[]);
    site.post(&send, 303);
}

#[test]
#[ignore = "requires host Git"]
fn a_fix_finds_an_entry_that_left_the_first_page() {
    let pile = pile();
    propose(&pile, LOWER, "a/one.rs");
    pile.land(LOWER);
    let (_service, site) = issues::site(&pile.f);
    let [old] = entries(&site.get("landed", 200)).try_into().unwrap();
    for n in 0..16 {
        let topic = format!("refs/heads/work/later{n}");
        propose(&pile, &topic, &format!("a/later{n}.rs"));
        pile.land(&topic);
    }
    assert!(!site.get("landed", 200).contains("work/lower"));
    let to = fix(&site, &old, "Late");
    let (query, anchor) = to.split_once('#').unwrap();
    let [first] = entries(&site.get(query, 200)).try_into().unwrap();
    assert!(first.starts_with(&format!(r#" id="{anchor}""#)), "{first}");
    assert!(first.contains("#1001 Late"), "{first}");
}

/// The notes decide nothing, so one that cannot be read fails no page.
#[test]
#[ignore = "requires host Git"]
fn a_note_that_cannot_be_read_says_nothing() {
    let pile = pile();
    let f = &pile.f;
    propose(&pile, LOWER, "a/one.rs");
    pile.land(LOWER);
    let html = page(&pile);
    let seen = form(&html, "seen");
    done(f, &seen);
    let root = f.scratch.join("repo");
    let notes = fs::read_dir(&root).unwrap().map(|e| e.unwrap().path());
    let notes = notes.filter(|p| p.to_str().unwrap().contains("landed-"));
    let notes: Vec<_> = notes.collect();
    assert_eq!(notes.len(), 2, "{notes:?}");
    // Longer than any note may be.
    let spoil = || {
        for path in &notes {
            fs::write(path, vec![b'9'; 65 << 10]).unwrap();
        }
    };
    spoil();
    assert!(view(f, "").contains(r#"<a href="?landed">Landed</a>"#));
    assert_eq!(page(&pile), html);
    // Both are written anew.
    spoil();
    done(f, &seen);
    assert!(page(&pile).contains("Nothing new since you marked all as seen, "));
}

/// Main's index is dropped, and then the whole repository is out of reach.
#[test]
#[ignore = "requires host Git"]
fn what_was_typed_outlives_what_the_forge_cannot_do() {
    let pile = pile();
    let f = &pile.f;
    propose(&pile, LOWER, "a/one.rs");
    pile.land(LOWER);
    let (_service, site) = issues::site(f);
    let [entry] = entries(&site.get("landed", 200)).try_into().unwrap();
    let body = format!("{}&text=My+words", form(&entry, "fix"));
    let (repo, away) = (f.scratch.join("repo"), f.scratch.join("away"));
    fs::rename(&repo, &away).unwrap();
    let html = site.post(&body, 503);
    fs::rename(&away, &repo).unwrap();
    assert!(html.contains("Not saved: the forge could not do it just now."));
    assert!(html.contains("\nMy words</textarea>"), "{html}");
    assert_eq!(f.run(&["issues", "repo"]), "");
    // The form that came back does what the first one did not. Without the
    // index it files the words, and where they belong.
    let again = format!("{}&text=My+words", form(&html, "fix"));
    assert_eq!(again, body);
    review::drop_indexes(f);
    let to = site.post(&again, 303);
    let commit = to.split_once("\r\nLocation: /?landed#c").unwrap().1;
    let commit = commit.split_once("\r\n").unwrap().0;
    let issue = f.run(&["issue", "repo", "1001"]);
    let (_, text) = issue.split_once("\n\n").unwrap();
    let line = format!("Landed PR: work/lower, commit {commit}");
    assert_eq!(text, format!("My words\n\n{line}\n\nMy words\n"));
}

#[test]
#[ignore = "requires host Git"]
fn an_entry_links_eight_issues_the_open_ones_first() {
    let pile = pile();
    propose(&pile, LOWER, "a/one.rs");
    pile.land(LOWER);
    let (_service, site) = issues::site(&pile.f);
    let links = |rest: &str| {
        let [entry] = entries(&site.get("landed", 200)).try_into().unwrap();
        assert_eq!(entry.contains(" about it.</p>"), !rest.is_empty());
        assert!(entry.contains(rest), "{entry}");
        let shown = entry.split("Fix forward: <a").skip(1);
        shown
            .map(|link| link.contains("</a> &middot; open</p>"))
            .collect::<Vec<_>>()
    };
    let [entry] = entries(&site.get("landed", 200)).try_into().unwrap();
    for n in 1..=8 {
        fix(&site, &entry, &format!("Fix+{n}"));
    }
    assert_eq!(links(""), [true; 8]);
    fix(&site, &entry, "Fix+9");
    assert_eq!(links("<p>And 1 more issue about it.</p>"), [true; 8]);
    fix(&site, &entry, "Fix+10");
    assert_eq!(links("<p>And 2 more issues about it.</p>"), [true; 8]);
    // The newest are closed, so by number alone they would come first.
    for number in 1007..=1010 {
        site.post(&format!("close={number}.1&reason=Done"), 303);
    }
    let some = [true, true, true, true, true, true, false, false];
    assert_eq!(links("<p>And 2 more issues about it.</p>"), some);
}
