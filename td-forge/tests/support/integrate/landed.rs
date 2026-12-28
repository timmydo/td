//! The page of what landed on main.
use super::*;
use crate::inbox::integrate::review::{get, request};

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
    let parts = page.split(r#"<section class="landing">"#).skip(1);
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
