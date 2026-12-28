//! The changes of every push are a click away, whatever state its PR is in.
use super::*;
use below::{begins, listed, replace, says};
use review::{get, request};

const CLASHED: &str = "refs/heads/work/clashed";
const CONFLICTED: &str = "refs/heads/work/conflicted";
const RIVAL: &str = "refs/heads/work/rival";
const DRAFT: &str = "refs/heads/draft/idea";
const PART: &str = "refs/heads/work/part";

/// A push in every state that the queue names but by a check's: the branch,
/// the file it changes with a text of that name, its badge and, where the PR
/// has no page that opens, the reason.
const STATES: &[(&str, &str, &str, Option<&str>)] = &[
    (LOWER, "a/lower.rs", "Checks passed", None),
    (UPPER, "a/upper.rs", "On another PR", None),
    (PART, "a/part.rs", "Waiting for a builder", None),
    (
        "refs/heads/work/forced",
        "a/forced.rs",
        "Checks overridden",
        None,
    ),
    (
        CONFLICTED,
        "a/x.rs",
        "Merge conflict",
        Some("It conflicts with main"),
    ),
    (
        CLASHED,
        "a/base.rs",
        "Conflicts with the PR below",
        Some("It conflicts with the PR below it"),
    ),
    (
        "refs/heads/work/waiting",
        "a/waiting.rs",
        "Waiting for the PR below",
        Some("It goes on another PR"),
    ),
    (
        "refs/heads/work/merged",
        "a/merged.rs",
        "Nonlinear history",
        Some("Its history is not one line"),
    ),
    (
        "refs/heads/work/encoded",
        "a/encoded.rs",
        "Unsupported commit headers",
        Some("A commit has headers"),
    ),
    (
        "refs/heads/work/empty",
        "a/x.rs",
        "No commits to replay",
        Some("has all of its commits already"),
    ),
    (
        "refs/heads/work/changes",
        "a/changes.rs",
        "Changes requested",
        Some("Changes were requested."),
    ),
    (
        "refs/heads/work/deferred",
        "a/deferred.rs",
        "Deferred",
        Some("It was deferred."),
    ),
    (
        "refs/heads/work/rejected",
        "a/rejected.rs",
        "Rejected",
        Some("It was rejected."),
    ),
    (DRAFT, "a/idea.rs", "Draft", Some("A draft has no PR")),
    (
        "refs/heads/work/new",
        "a/new.rs",
        "Waiting for preparation",
        Some("The forge has yet to prepare it"),
    ),
];

/// Where the row's title leads.
fn title(row: &str, topic: &str) -> String {
    let short = topic.strip_prefix("refs/heads/").unwrap();
    let name = format!("\"><bdi>{short}</bdi></a>");
    assert!(
        row.contains(&name),
        "the title of {topic} leads nowhere: {row}"
    );
    let (head, _) = row.split_once(&name).unwrap();
    let (_, query) = head.rsplit_once("<a href=\"?").unwrap();
    query.to_owned()
}

/// Every link on a page to a part of the same changes opens.
fn parts(pile: &Pile, page: &str, query: &str) {
    let mut seen = 0;
    for part in page.split(&format!("href=\"?{query}&amp;")).skip(1) {
        let (rest, _) = part.split_once('"').unwrap();
        let rest = rest.split('#').next().unwrap().replace("&amp;", "&");
        let part = view(&pile.f, &format!("{query}&{rest}"));
        assert!(part.contains(&format!("href=\"?{query}")), "{part}");
        seen += 1;
    }
    // At least one commit and one file.
    assert!(seen > 1, "{page}");
}

/// The pages of the files that a page lists, from the first to the last by
/// the links between them.
fn files(pile: &Pile, page: &str) -> String {
    let link = |page: &str, mark: &str| {
        let (_, rest) = page.split_once(mark)?;
        let (_, rest) = rest.split_once("href=\"?")?;
        Some(rest.split_once('"').unwrap().0.replace("&amp;", "&"))
    };
    let rows = page.matches("<li id=\"f").count();
    let mut next = link(page, "<li id=\"f1\">");
    let (mut pages, mut seen) = (String::new(), 0);
    while let Some(query) = next {
        let page = view(&pile.f, &query);
        seen += 1;
        assert!(page.contains(&format!("{seen} of {rows}")), "{page}");
        next = link(&page, "<a rel=\"next\"");
        pages.push_str(&page);
    }
    assert!(seen > 0 && seen == rows, "{page}");
    pages
}

/// The row of a branch and the page it leads to show what it changes.
fn reads(pile: &Pile, topic: &str, file: &str, why: Option<&str>) -> String {
    let row = listed(pile, topic);
    let query = title(&row, topic);
    let page = view(&pile.f, &query);
    let text = visible(&page);
    // The file's own page, with the text it was given.
    let short = topic.rsplit('/').next().unwrap();
    let name = file.rsplit('/').next().unwrap();
    assert!(
        page.contains(&format!("<bdi>{name}</bdi></span>")),
        "{topic}: {text}"
    );
    let files = files(pile, &page);
    assert!(files.contains(&format!("<h2 class=\"path\"><bdi>{file}</bdi></h2>")));
    let line = format!("</i>+{short} wrote this</span>");
    assert!(files.contains(&line), "{topic}: {files}");
    let link = format!("<a href=\"?{query}\">Review the changes</a>");
    assert_eq!(row.contains(&link), why.is_some(), "{topic}: {row}");
    assert_eq!(query.starts_with("push="), why.is_some(), "{topic}");
    if let Some(why) = why {
        let (_, said) = page.split_once("id=\"why\"><strong>").unwrap();
        let (said, _) = said.split_once("</p>").unwrap();
        assert!(said.contains(why), "{topic}: {said}");
        // What it is compared with, in one line.
        assert_eq!(
            page.matches("id=\"compared\"").count(),
            1,
            "{topic}: {page}"
        );
        assert!(!page.contains("<form"), "{topic}: {page}");
    }
    parts(pile, &page, &query);
    page
}

/// Write a file with a text that names the branch, and push it.
fn push(pile: &Pile, topic: &str, on: &str, file: &str) {
    pile.start(topic, on);
    pile.push(topic, file, &text(topic));
}

fn text(topic: &str) -> String {
    format!("{} wrote this\n", topic.rsplit('/').next().unwrap())
}

fn in_every_state(scope: &str) -> Pile {
    let pile = Pile::new(scope);
    let f = &pile.f;
    let file = |topic: &str| {
        let found = STATES.iter().find(|(name, ..)| *name == topic);
        found.unwrap().1
    };
    // What the clashing PR is on changes under it.
    let base = "refs/heads/work/base";
    push(&pile, base, &pile.base, "a/base.rs");
    push(&pile, CLASHED, &local(base), "a/base.rs");
    // Main gets a file of two pushes, and another part of one more file.
    pile.start(RIVAL, &pile.base);
    let mut lines = lines("b/y.rs", 9);
    pile.commit(RIVAL, "b/y.rs", &format!("{lines}last\n"));
    pile.push(RIVAL, "a/x.rs", "empty wrote this\n");
    // Another branch has the very commits that land.
    let empty = "refs/heads/work/empty";
    pile.start(empty, &local(RIVAL));
    pile.send(empty);
    pile.prepare();
    pile.land(RIVAL);
    pile.amend(base, "a/base.rs", "amended\n");

    pile.start(CONFLICTED, &pile.base);
    lines.insert_str(0, "first\n");
    pile.commit(CONFLICTED, "b/y.rs", &lines);
    pile.push(CONFLICTED, "a/x.rs", &text(CONFLICTED));
    push(&pile, LOWER, &pile.base, file(LOWER));
    push(&pile, UPPER, &local(LOWER), file(UPPER));
    pile.start(PART, &pile.base);
    pile.commit(PART, "a/first.rs", "first\n");
    pile.push(PART, file(PART), &text(PART));
    let waiting = "refs/heads/work/waiting";
    push(&pile, waiting, &local(CONFLICTED), file(waiting));
    for name in ["forced", "changes", "deferred", "rejected"] {
        let topic = format!("refs/heads/work/{name}");
        push(&pile, &topic, &pile.base, file(&topic));
    }
    let merged = "refs/heads/work/merged";
    pile.start(merged, &pile.base);
    pile.commit(merged, file(merged), &text(merged));
    f.git(&["checkout", "-q", &local(merged)]);
    f.git(&["merge", "-q", "--no-ff", "-m", "merge", &local(RIVAL)]);
    f.git(&["checkout", "-q", "work"]);
    pile.send(merged);
    let encoded = "refs/heads/work/encoded";
    pile.start(encoded, &pile.base);
    f.git(&["config", "i18n.commitEncoding", "ISO-8859-1"]);
    pile.push(encoded, file(encoded), &text(encoded));
    f.git(&["config", "--unset", "i18n.commitEncoding"]);
    push(&pile, DRAFT, &pile.base, file(DRAFT));
    pile.prepare();

    for name in ["changes", "deferred", "rejected"] {
        let topic = format!("refs/heads/work/{name}");
        let pin = pin_on(f, &topic);
        f.run(&["mark-review", "repo", &topic, &pin, "0", name]);
    }
    pile.plan(LOWER).pass_on(f, LOWER, &pin_on(f, LOWER), 0);
    let forced = "refs/heads/work/forced";
    let (ticket, result) = (pile.ticket(forced), pile.result(forced));
    f.run(&["override-checks", "repo", &ticket, &result, "why"]);
    let new = "refs/heads/work/new";
    push(&pile, new, &pile.base, file(new));
    pile
}

#[test]
#[ignore = "requires host Git"]
fn every_state_leads_to_the_changes() {
    let pile = in_every_state("branch");
    let mut pages = Vec::new();
    for &(topic, file, badge, why) in STATES {
        assert!(says(&pile, topic).contains(badge), "{}", says(&pile, topic));
        pages.push((topic, reads(&pile, topic, file, why)));
    }
    let page = |topic: &str| {
        let (_, page) = pages.iter().find(|(name, _)| *name == topic).unwrap();
        page.clone()
    };
    let said = |topic: &str| visible(&page(topic));
    // Nothing on the queue is left without a link.
    let queue = view(&pile.f, "");
    for row in queue.split("<article").skip(1) {
        assert!(row.contains("\"><bdi>"), "{row}");
    }
    // The file in conflict, in which commit, and what else main changed.
    let text = said(CONFLICTED);
    assert!(
        text.contains("The replay stops at commit 2, with a conflict in a/x.rs. Main changed these files of the push as well since: b/y.rs."),
        "{text}"
    );
    assert!(text.contains("2 commits · 2 files"), "{text}");
    assert!(
        text.contains("the newest commit that it shares with main"),
        "{text}"
    );
    let short = |id: &str| id.get(..12).unwrap().to_owned();
    assert!(text.contains(&format!("Compared with {}", short(&pile.base))));
    let text = said(CLASHED);
    assert!(text.contains("with a conflict in a/base.rs."), "{text}");
    assert!(!text.contains("Main changed these"), "{text}");
    assert!(text.contains("The PR below: work/base"), "{text}");
    assert!(
        text.contains("the last commit of the PR below it, work/base"),
        "{text}"
    );
    assert!(text.contains("1 commit · 1 file"), "{text}");
    // On top of another PR it shows its own commit only.
    let text = said("refs/heads/work/waiting");
    assert!(text.contains("1 commit · 1 file"), "{text}");
    assert!(text.contains("The PR below: work/conflicted"), "{text}");
    // A merge of main brings nothing of main.
    let text = said("refs/heads/work/merged");
    assert!(text.contains("2 commits · 1 file"), "{text}");
    assert!(text.contains(&format!("Compared with {}", short(&pile.tip(RIVAL)))));
    let query = title(
        &listed(&pile, "refs/heads/work/merged"),
        "refs/heads/work/merged",
    );
    let merge = visible(&view(&pile.f, &format!("{query}&commit=2")));
    assert!(merge.contains("This is a merge."), "{merge}");
    assert!(said("refs/heads/work/encoded").contains("The headers are those of commit 1."));
    let text = said("refs/heads/work/empty");
    assert!(text.contains("None of its commits is left."), "{text}");

    // An approval lasts until the conflict is gone.
    stand(&pile.f, &pile.plan(LOWER));
    assert!(!said(CONFLICTED).contains("The approval stands"));
    // Main moves: nothing is prepared on it, and the first of two commits
    // is on it.
    let first = pile.f.git(&["rev-parse", &format!("{}~1", local(PART))]);
    pile.select(PART, &first);
    pile.land(PART);
    // A PR on another one waits for that one instead.
    let stale = |topic: &str, why| match topic.rsplit('/').next().unwrap() {
        "changes" | "deferred" | "rejected" | "idea" => why,
        "upper" | "clashed" | "waiting" => Some("It goes on another PR"),
        _ => Some("The forge has yet to prepare it"),
    };
    for &(topic, file, _, why) in STATES.iter().filter(|(name, ..)| *name != PART) {
        reads(&pile, topic, file, stale(topic, why));
    }
    assert!(says(&pile, PART).contains("Prefix landed"));
    let page = visible(&reads(
        &pile,
        PART,
        "a/part.rs",
        Some("Its first commits landed."),
    ));
    assert!(page.contains("1 commit · 1 file"), "{page}");
    assert!(
        page.contains("the last of its commits that are on main"),
        "{page}"
    );
}

/// The page of a push that left the queue.
fn over(pile: &Pile, pin: &str) -> String {
    let (revision, _) = pin.split_once(':').unwrap();
    let query = format!("push={revision}");
    let page = view(&pile.f, &query);
    parts(pile, &page, &query);
    visible(&(files(pile, &page) + &page))
}

#[test]
#[ignore = "requires host Git"]
fn a_push_that_is_over_still_shows_its_changes() {
    let pile = Pile::new("branch");
    let f = &pile.f;
    push(&pile, LOWER, &pile.base, "a/lower.rs");
    push(&pile, UPPER, &pile.base, "a/upper.rs");
    push(&pile, TOP, &pile.base, "a/top.rs");
    pile.prepare();
    let topics = [LOWER, UPPER, TOP];
    let pins = topics.map(|topic| pin_on(f, topic));
    let tickets = topics.map(|topic| pile.ticket(topic));
    let [lower, upper, top] = &pins;
    // One lands as it is, one is replayed first, one is replaced.
    pile.land(LOWER);
    pile.prepare();
    let result = pile.result(UPPER);
    assert_ne!(result, pile.tip(UPPER));
    pile.land(UPPER);
    pile.amend(TOP, "a/top.rs", "amended\n");
    pile.prepare();
    for (pin, name, main) in [
        (lower, "lower", &pile.base),
        (upper, "upper", &pile.tip(LOWER)),
    ] {
        let page = over(&pile, pin);
        assert!(page.contains("This landed on main."), "{page}");
        assert!(page.contains(&format!("{name} wrote this")), "{page}");
        assert!(page.contains("1 commit · 1 file"), "{page}");
        let main = main.get(..12).unwrap();
        assert!(page.contains(&format!(
            "Compared with {main}, which was main just before."
        )));
    }
    let page = over(&pile, top);
    assert!(page.contains("A later push took its place."), "{page}");
    assert!(
        page.contains("top wrote this") && !page.contains("amended"),
        "{page}"
    );
    assert!(page.contains("The newest push of this branch"), "{page}");
    // Their PRs' own links lead there, also from the history.
    for ticket in &tickets {
        assert!(review::moved(f, &format!("pr={ticket}")).contains("id=\"why\""));
        let history = view(f, &format!("history={ticket}"));
        assert!(history.contains("\">Review the changes</a>"), "{history}");
    }
    // The branch goes on from a push, lands, and another is deleted.
    let second = pin_on(f, TOP);
    pile.push(TOP, "a/more.rs", "more\n");
    let page = over(&pile, &second);
    assert!(
        page.contains("amended") && !page.contains("more.rs"),
        "{page}"
    );
    pile.prepare();
    pile.land(TOP);
    let page = over(&pile, &second);
    assert!(page.contains("the branch landed with that"), "{page}");
    assert!(page.contains("amended"), "{page}");
    push(&pile, CLASHED, &pile.base, "a/clashed.rs");
    let gone = pin_on(f, CLASHED);
    f.run(&["update-refs", "repo", CLASHED, &pile.tip(CLASHED), "-"]);
    let page = over(&pile, &gone);
    assert!(page.contains("The branch was deleted"), "{page}");
    assert!(page.contains("clashed wrote this"), "{page}");
    assert!(!view(f, "")
        .split("<article")
        .any(|row| begins(row, CLASHED)));
    // What names no push is refused.
    for (query, status) in [
        ("push=0", 400),
        ("push=x", 400),
        ("push=", 400),
        ("push=999999", 404),
        // The first change of main is none.
        ("push=1", 404),
    ] {
        get(&mut request(f, query), status);
    }
    let (revision, _) = gone.split_once(':').unwrap();
    for part in [
        "&commit=2",
        "&commit=0",
        "&step=0&file=2",
        "&step=2&file=1",
        "&x",
    ] {
        get(&mut request(f, &format!("push={revision}{part}")), 400);
    }
}

/// An operator's replacement of a branch is another PR.
#[test]
#[ignore = "requires host Git"]
fn an_approved_conflict_says_that_the_approval_stands() {
    let pile = Pile::new("branch");
    push(&pile, LOWER, &pile.base, "a/lower.rs");
    pile.prepare();
    let approved = pin_on(&pile.f, LOWER);
    stand(&pile.f, &pile.plan(LOWER));
    push(&pile, RIVAL, &pile.base, "a/lower.rs");
    pile.prepare();
    pile.land(RIVAL);
    pile.prepare();
    let page = reads(&pile, LOWER, "a/lower.rs", Some("It conflicts with main"));
    assert!(
        page.contains("The approval stands, so it then lands when ready."),
        "{page}"
    );
    replace(&pile, LOWER, "b/theirs.rs");
    let page = over(&pile, &approved);
    assert!(
        page.contains("did not land") || page.contains("took its place"),
        "{page}"
    );
    assert!(page.contains("lower wrote this"), "{page}");
}

/// A new push of an approved branch that the forge cannot prepare has no
/// candidate, but the approval is the branch's.
#[test]
#[ignore = "requires host Git"]
fn a_new_push_that_is_blocked_keeps_the_approval() {
    let pile = Pile::new("branch");
    let f = &pile.f;
    push(&pile, LOWER, &pile.base, "a/lower.rs");
    let names = ["conflicted", "clashed", "merged", "encoded"];
    let [conflicted, clashed, merged, encoded] = &names.map(|n| format!("refs/heads/work/{n}"));
    for topic in [conflicted, merged, encoded] {
        push(
            &pile,
            topic,
            &pile.base,
            &topic.replace("refs/heads/work", "a"),
        );
    }
    push(&pile, clashed, &local(LOWER), "a/clashed.rs");
    pile.prepare();
    for topic in [conflicted, clashed, merged, encoded] {
        stand(f, &pile.plan(topic));
    }
    push(&pile, RIVAL, &pile.base, "a/x.rs");
    pile.prepare();
    pile.land(RIVAL);

    push(&pile, conflicted, &pile.base, "a/x.rs");
    push(&pile, clashed, &local(LOWER), "a/lower.rs");
    pile.amend(LOWER, "a/lower.rs", "amended\n");
    f.git(&["checkout", "-q", &local(merged)]);
    f.git(&["merge", "-q", "--no-ff", "-m", "merge", &local(RIVAL)]);
    f.git(&["checkout", "-q", "work"]);
    pile.send(merged);
    f.git(&["config", "i18n.commitEncoding", "ISO-8859-1"]);
    pile.push(encoded, "a/encoded.rs", "encoded wrote this\n");
    f.git(&["config", "--unset", "i18n.commitEncoding"]);
    pile.prepare();
    for (topic, why) in [
        (conflicted, "It conflicts with main"),
        (clashed, "It conflicts with the PR below it"),
        (merged, "Its history is not one line"),
        (encoded, "A commit has headers"),
    ] {
        let page = over(&pile, &pin_on(f, topic));
        assert!(page.contains(why), "{topic}: {page}");
        assert!(
            page.contains("The approval stands, so it then lands when ready."),
            "{topic}: {page}"
        );
        // It was never prepared, so only the branch's name leads there.
        assert!(!page.contains("Decision history"), "{topic}: {page}");
    }
}

/// Every file of the store, with what a write changes of it.
fn stored(pile: &Pile) -> Vec<(std::path::PathBuf, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let mut found = Vec::new();
    let mut open = vec![pile.f.scratch.join("repo")];
    while let Some(dir) = open.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                open.push(path.clone());
            }
            found.push((path, meta.ino(), meta.mtime(), meta.mtime_nsec()));
        }
    }
    found.sort();
    found
}

#[test]
#[ignore = "requires host Git"]
fn a_page_of_a_blocked_push_on_another_pr_stores_nothing() {
    let pile = Pile::new("branch");
    let f = &pile.f;
    // Main goes on, so the PR below is replayed and has no snapshot itself.
    push(&pile, RIVAL, &pile.base, "a/rival.rs");
    push(&pile, LOWER, &pile.base, "a/lower.rs");
    let encoded = "refs/heads/work/encoded";
    f.git(&["config", "i18n.commitEncoding", "ISO-8859-1"]);
    push(&pile, encoded, &local(LOWER), "a/encoded.rs");
    f.git(&["config", "--unset", "i18n.commitEncoding"]);
    pile.start(CLASHED, &local(LOWER));
    pile.commit(CLASHED, "a/first.rs", "first\n");
    pile.push(CLASHED, "a/lower.rs", &text(CLASHED));
    pile.prepare();
    pile.land(RIVAL);
    pile.amend(LOWER, "a/lower.rs", "amended\n");
    pile.prepare();
    assert_ne!(pile.result(LOWER), pile.tip(LOWER));
    // What the attempts to prepare them kept of it is not needed.
    for entry in fs::read_dir(f.scratch.join("repo")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.starts_with("verified-on-") {
            fs::remove_file(path).unwrap();
        }
    }
    let before = stored(&pile);
    for (topic, said) in [
        (
            CLASHED,
            "The replay stops at commit 2, with a conflict in a/lower.rs.",
        ),
        (encoded, "The headers are those of commit 1."),
    ] {
        let page = over(&pile, &pin_on(f, topic));
        assert!(page.contains(said), "{topic}: {page}");
    }
    assert_eq!(stored(&pile), before);
}

#[test]
#[ignore = "requires host Git"]
fn a_push_of_which_only_a_prefix_landed_has_not_landed() {
    let pile = Pile::new("branch");
    let f = &pile.f;
    let topics = [LOWER, UPPER];
    for topic in topics {
        pile.start(topic, &pile.base);
        pile.commit(topic, &topic.replace("refs/heads/work", "a"), "first\n");
        pile.push(topic, "a/rest.rs", &text(topic));
    }
    pile.prepare();
    let pins = topics.map(|topic| pin_on(f, topic));
    for topic in topics {
        let first = f.git(&["rev-parse", &format!("{}~1", local(topic))]);
        pile.select(topic, &first);
        let ticket = pile.ticket(topic);
        pile.land(topic);
        // Nothing prepares the rest before the push is over.
        if topic == LOWER {
            pile.amend(topic, "a/rest.rs", "amended\n");
        } else {
            f.run(&["update-refs", "repo", topic, &pile.tip(topic), "-"]);
        }
        assert!(review::moved(f, &format!("pr={ticket}")).contains("had landed before."));
        if topic == LOWER {
            pile.prepare();
        }
    }
    for (pin, why, name) in [
        (&pins[0], "A later push took its place.", "lower"),
        (&pins[1], "this push did not land.", "upper"),
    ] {
        let page = over(&pile, pin);
        assert!(!page.contains("This landed on main."), "{page}");
        assert!(
            page.contains(&format!("{why} Its first commits had landed before.")),
            "{page}"
        );
        assert!(page.contains("2 commits · 2 files"), "{page}");
        assert!(page.contains(&format!("{name} wrote this")), "{page}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_older_push_that_main_has_needs_no_index_of_its_own() {
    let pile = Pile::new("branch");
    push(&pile, LOWER, &pile.base, "a/lower.rs");
    pile.prepare();
    let first = pin_on(&pile.f, LOWER);
    pile.push(LOWER, "a/more.rs", "more\n");
    pile.prepare();
    pile.land(LOWER);
    let before = stored(&pile);
    let page = over(&pile, &first);
    assert!(page.contains("the branch landed with that"), "{page}");
    assert!(page.contains("lower wrote this"), "{page}");
    assert!(!page.contains("more.rs"), "{page}");
    assert_eq!(stored(&pile), before);
}
