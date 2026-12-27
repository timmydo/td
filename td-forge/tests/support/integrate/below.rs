//! Every state of the PR below with every use of the one on top.
use super::*;

const BOTTOM: &str = "refs/heads/work/bottom";

/// What the upper PR comes to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Comes {
    /// On the lower one, with its own commit.
    Stacked,
    /// On what the lower one sits on, with its own commit.
    Past,
    /// The same, with the lower one's commit as well.
    Takes,
    /// Nowhere, until the lower one is ready again.
    Waits,
}
use Comes::*;

const STATES: &[(&str, Comes)] = &[
    ("open", Stacked),
    ("amended", Stacked),
    ("reset", Takes),
    ("other work", Takes),
    ("empty", Past),
    ("changes", Waits),
    ("deferred", Waits),
    ("rejected", Waits),
    ("conflict", Waits),
    ("closed", Takes),
    ("draft", Takes),
    ("landed", Past),
    // As it was prepared, so those above keep their candidates.
    ("the lowest landed", Stacked),
    ("replaced", Takes),
    ("made main", Past),
    // The name ended, and is another PR since.
    ("closed again", Takes),
    ("landed again", Past),
    ("replaced again", Takes),
    ("made main again", Past),
];

/// Pushed to a name that ended.
const AGAIN: &str = " again";

/// A stack whose lower PR sits on main, or on another PR. Main's newest
/// landing brought two commits.
fn stack(tall: bool) -> Pile {
    let pile = Pile::new("candidate");
    pile.start(OTHER, &pile.base);
    pile.commit(OTHER, "b/one.rs", "one\n");
    pile.push(OTHER, "b/two.rs", "two\n");
    pile.prepare();
    pile.land(OTHER);
    let mut below = local(OTHER);
    let mut push = |topic: &str, file: &str, text: &str| {
        pile.start(topic, &below);
        pile.push(topic, file, text);
        below = local(topic);
    };
    if tall {
        push(BOTTOM, "a/bottom.rs", "bottom\n");
    }
    push(LOWER, "a/lower.rs", "lower\n");
    push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    assert_eq!(pile.state(UPPER), "stacked");
    pile
}

/// Bring the lower PR into a state.
fn change(pile: &Pile, tall: bool, state: &str) {
    let f = &pile.f;
    if let Some(end) = state.strip_suffix(AGAIN) {
        change(pile, tall, end);
        pile.start(LOWER, &pile.base);
        pile.commit(LOWER, "b/new.rs", "new\n");

        pile.send(LOWER);
        return;
    }
    // Main never had the first of its two new commits as its tip.
    let below = if tall {
        local(BOTTOM)
    } else {
        format!("{}~1", local(OTHER))
    };
    let close = || f.run(&["update-refs", "repo", LOWER, &pile.tip(LOWER), "-"]);
    match state {
        "open" => {}
        "the lowest landed" => {
            if tall {
                pile.land(BOTTOM);
            }
        }
        "amended" => {
            pile.amend(LOWER, "a/lower.rs", "again\n");
        }
        "reset" | "other work" => {
            pile.start(LOWER, &below);
            pile.send(LOWER);
            if state == "other work" {
                pile.prepare();
                pile.push(LOWER, "b/new.rs", "new\n");
            }
        }
        "empty" => {
            // The operator makes a branch with all of it main.
            pile.start(OTHER, &local(LOWER));
            pile.push(OTHER, "b/other.rs", "other\n");
            f.run(&["set-main", "repo", OTHER, &pile.main(), "why"]);
            if tall {
                pile.start(BOTTOM, &format!("{}~1", local(BOTTOM)));
                pile.push(BOTTOM, "b/bottom.rs", "again\n");
            }
        }
        "conflict" => {
            // Another PR lands the same file.
            let rival = "refs/heads/work/rival";
            pile.start(rival, &pile.base);
            pile.push(rival, "a/lower.rs", "rival\n");
            pile.prepare();
            pile.land(rival);
        }
        "closed" => {
            close();
        }
        "draft" => {
            let draft = "refs/heads/draft/lower";
            pile.start(draft, &local(LOWER));
            close();
            pile.send(draft);
        }
        "landed" => {
            if tall {
                pile.land(BOTTOM);
            }
            pile.land(LOWER);
        }
        "replaced" => {
            replace(pile, LOWER, "b/theirs.rs");
        }
        "made main" => {
            f.run(&["set-main", "repo", LOWER, &pile.main(), "why"]);
        }
        _ => {
            f.run(&["mark-review", "repo", LOWER, &pin_on(f, LOWER), "0", state]);
        }
    }
}

/// The operator puts other work in place of a branch.
pub(super) fn replace(pile: &Pile, topic: &str, file: &str) {
    let (f, tip, name) = (&pile.f, pile.tip(topic), local(topic));
    pile.start(topic, &pile.base);
    pile.commit(topic, file, "theirs\n");
    // The branch `work` leaves no room for the name here.
    f.git(&["init", "-q", "--bare", "theirs.git"]);
    f.git(&[
        "push",
        "-q",
        "--force",
        "theirs.git",
        &format!("{name}:{topic}"),
    ]);
    let bundle = ["bundle", "create", "../theirs.bundle", topic];
    f.git(&[&["-C", "theirs.git"], &bundle[..]].concat());
    f.run(&["update-refs", "repo", topic, &tip, "theirs.bundle"]);
}

/// Every link to a PR or its history opens.
fn links(pile: &Pile, html: &str) {
    for part in html.split("href=\"?").skip(1) {
        let (query, _) = part.split_once('"').unwrap();
        let query = query.split('#').next().unwrap();
        if ["pr=", "push=", "history="]
            .iter()
            .any(|q| query.starts_with(q))
        {
            view(&pile.f, &query.replace("&amp;", "&"));
        }
    }
}

/// A PR's row in the queue.
pub(super) fn listed(pile: &Pile, topic: &str) -> String {
    let html = view(&pile.f, "");
    let mut rows = html.split("<article").skip(1);
    rows.find(|row| begins(row, topic)).unwrap().to_owned()
}

/// Whether a row is this PR's: its name comes first, others' in its text.
pub(super) fn begins(row: &str, topic: &str) -> bool {
    let short = topic.strip_prefix("refs/heads/").unwrap();
    let name = row.split("<small>").next().unwrap();
    name.contains(&format!("<bdi>{short}</bdi>"))
}

/// What the row says.
pub(super) fn says(pile: &Pile, topic: &str) -> String {
    visible(&format!("<main>{}", listed(pile, topic)))
}

/// The branch such a row says the PR lands after.
fn after(row: &str) -> Option<String> {
    let (_, said) = row.split_once("Lands after <bdi>")?;
    Some(format!("refs/heads/{}", said.split_once('<').unwrap().0))
}

fn each(tall: bool, check: impl Fn(&Pile, &str, Comes, Option<&str>)) {
    each_since(
        tall,
        |_| (),
        |pile, (), state, comes, on| check(pile, state, comes, on),
    );
}

/// The same, with what `before` did or read while the lower PR was as pushed.
fn each_since<T>(
    tall: bool,
    before: impl Fn(&Pile) -> T,
    check: impl Fn(&Pile, T, &str, Comes, Option<&str>),
) {
    for &(state, comes) in STATES {
        let pile = stack(tall);
        let then = before(&pile);
        change(&pile, tall, state);
        // Before the forge has looked again, too.
        links(&pile, &view(&pile.f, ""));
        agree(&pile, state);
        pile.prepare();
        let whole = ["landed", "made main"].iter().any(|s| state.starts_with(s));
        let on = match comes {
            Stacked | Waits => Some(LOWER),
            Past | Takes => (tall && !whole).then_some(BOTTOM),
        };
        check(&pile, then, state, comes, on);
    }
}

/// An agent reads of the upper PR what the queue says.
fn agree(pile: &Pile, state: &str) {
    let [_, below] = told(pile, UPPER);
    let row = after(&listed(pile, UPPER));
    assert_eq!(row.as_deref().unwrap_or("-"), below, "{state}");
}

/// The pages, the queue and the candidate say the same.
fn shown(pile: &Pile, state: &str, comes: Comes, on: Option<&str>) {
    let is = match (comes, on) {
        (Waits, _) => "stale",
        (_, None) => "unchecked",
        (_, Some(_)) => "stacked",
    };
    assert_eq!(pile.state(UPPER), is, "{state}");
    // It is prepared once.
    let again = pile.prepare();
    assert!(!again.iter().any(|(_, t)| t == UPPER), "{state}: {again:?}");
    links(pile, &view(&pile.f, ""));
    let row = listed(pile, UPPER);
    assert_eq!(after(&row).as_deref(), on, "{state}");
    assert_eq!(told(pile, UPPER), [is, on.unwrap_or("-")], "{state}");
    if comes == Waits {
        assert!(row.contains("Waiting for the PR below"), "{state}: {row}");
        assert!(row.contains("Decision history"), "{state}: {row}");
        return undecidable(pile, UPPER);
    }
    let own: &[&str] = match comes {
        Takes => &["a/lower.rs: lower", "a/upper.rs: upper"],
        _ => &["a/upper.rs: upper"],
    };
    assert_eq!(pile.own(UPPER), own, "{state}");
    assert_eq!(
        pile.under(UPPER),
        on.map_or(pile.main(), |t| pile.result(t))
    );
    // The operator's own preparation there gives the same.
    let ground = pile.ground(UPPER);
    pile.again(UPPER);
    assert_eq!(pile.ground(UPPER), ground, "{state}");
    assert_eq!(pile.own(UPPER), own, "{state}");
    let page = pile.page(UPPER);
    links(pile, &page);
    let said = on.map(|t| format!("Lands after {}", t.strip_prefix("refs/heads/").unwrap()));
    let page = visible(&page);
    match said {
        Some(said) => assert!(page.contains(&said), "{state}: {page}"),
        None => assert!(!page.contains("Lands after"), "{state}: {page}"),
    }
    let left = page.contains("of work/lower, which did not land.");
    assert_eq!(left, comes == Takes, "{state}: {page}");
    if on.is_some() {
        undecidable(pile, UPPER);
    }
}

/// Main ends with the upper PR's work, and all of the lower one's that
/// anybody still offers.
fn lands(pile: &Pile, state: &str, comes: Comes) {
    if comes == Waits {
        return;
    }
    for topic in [BOTTOM, LOWER, UPPER] {
        pile.prepare();
        if pile.state(topic) == "unchecked" {
            pile.land(topic);
        }
    }
    let main = pile.main();
    let text = |file: &str| pile.f.run(&["cat-path", "repo", MAIN, &main, file]);
    assert_eq!(text("a/upper.rs"), "upper\n", "{state}");
    let lower = match state {
        "amended" => "again\n",
        _ => "lower\n",
    };
    assert_eq!(text("a/lower.rs"), lower, "{state}");
    if state == "other work" || state.ends_with(AGAIN) {
        assert_eq!(text("b/new.rs"), "new\n");
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_upper_pr_follows_every_state_of_the_one_below() {
    each(false, |pile, state, comes, on| {
        shown(pile, state, comes, on);
        lands(pile, state, comes);
    });
}

#[test]
#[ignore = "requires host Git"]
fn an_upper_pr_follows_the_one_below_on_a_third() {
    each(true, |pile, state, comes, on| {
        shown(pile, state, comes, on);
        lands(pile, state, comes);
    });
}

/// Past an empty PR it conflicts with the next one, which all name.
#[test]
#[ignore = "requires host Git"]
fn a_conflict_past_an_empty_pr_names_the_next_one() {
    let pile = stack(true);
    let f = &pile.f;
    pile.start(OTHER, &local(LOWER));
    pile.push(OTHER, "b/other.rs", "other\n");
    f.run(&["set-main", "repo", OTHER, &pile.main(), "why"]);
    pile.start(BOTTOM, &format!("{}~1", local(BOTTOM)));
    pile.push(BOTTOM, "a/upper.rs", "bottom's own\n");
    pile.prepare();
    assert_eq!(told(&pile, UPPER), ["stale", BOTTOM]);
    let row = says(&pile, UPPER);
    assert!(row.contains("Conflicts with work/bottom"), "{row}");
}

/// Push the upper PR as an agent with a task for it, who gets comments.
fn assigned(pile: &Pile) {
    let f = &pile.f;
    f.run(&["set-agent", "repo", "gamma", "0", UPPER, "trusted-sha1"]);
    let (grant, main) = (ssh::grant_of(f, "gamma "), pile.main());
    let task = [
        "assign-task",
        "repo",
        "gamma",
        &grant,
        &main,
        "desk",
        "tools",
        "one",
    ];
    let said = review::send(&mut f.command(&task), "Write it");
    assert!(said.status.success(), "{said:?}");
    f.git(&["checkout", "-q", &local(UPPER)]);
    f.git(&["commit", "-q", "--amend", "-m", "mine"]);
    f.git(&["checkout", "-q", "work"]);
    let to = format!("{}:{UPPER}", local(UPPER));
    let mut push = channel(f.scratch.path(), f.db.run(), &f.scratch.join("repo"));
    push.env("TD_TEST_AGENT", "gamma");
    let said = push.args(["push", "-q", "--force", "host:td.git", &to]);
    let said = said.output().unwrap();
    assert!(said.status.success(), "{said:?}");
    pile.prepare();
    assert_eq!(pile.state(UPPER), "stacked");
}

/// Comment on the first line of a candidate's first new file.
fn comments(pile: &Pile, ticket: &str, previous: &str) -> bool {
    let args = ["comment", "repo", ticket, previous, "1", "1", "new", "1"];
    let said = review::send(&mut pile.f.command(&args), "Needs a test\n");
    said.status.success()
}

/// Read before the lower PR changed and said after, a comment and a decision
/// count only if the candidate still stands.
fn decided(tall: bool) {
    let read = |pile: &Pile| {
        assigned(pile);
        (pile.ticket(UPPER), form(&pile.page(UPPER), "changes"))
    };
    each_since(tall, read, |pile, (ticket, changes), state, comes, _| {
        let same = comes != Waits && pile.ticket(UPPER) == ticket;
        assert_eq!(comments(pile, &ticket, "0"), same, "{state}");
        if !same {
            post(&pile.f, &changes, 409);
        }
        if comes == Waits {
            return;
        }
        let now = pile.ticket(UPPER);
        assert!(same || comments(pile, &now, "0"), "{state}");
        done(&pile.f, &form(&pile.page(UPPER), "share"));
        assert_eq!(pile.said(UPPER), "changes", "{state}");
    });
}

/// Reviewed and approved while it sat on the lower PR as pushed, the upper
/// one lands without another click, never before those below it, and never
/// with commits its review did not see.
fn approved_once(tall: bool) {
    let give = |pile: &Pile| {
        pile.f.run(&["review-request", "repo", UPPER]);
        let (offer, _) = offered(pile, "one").unwrap();
        answers(pile, "one", &offer, "approve");
        assert!(reviewed(pile, UPPER));
        stands(pile, UPPER);
        (pile.ticket(UPPER), pile.result(UPPER))
    };
    each_since(tall, give, |pile, (ticket, result), state, comes, _| {
        let f = &pile.f;
        let holds = || {
            let main = pile.main();
            f.run(LAND);
            assert_eq!(pile.main(), main, "{state}");
            assert_eq!(approvals(pile).len(), 1, "{state}");
        };
        holds();
        // A click on the page as it was is for the PR, and says no more.
        f.run(&["land-when-ready", "repo", &ticket, &result]);
        holds();
        if comes == Waits {
            assert!(offered(pile, "one").is_none(), "{state}");
            return;
        }
        assert_eq!(reviewed(pile, UPPER), comes != Takes, "{state}");
        for topic in [BOTTOM, LOWER] {
            if pile.state(topic) == "unchecked" {
                pile.land(topic);
                pile.prepare();
                holds();
            }
        }
        assert_eq!(pile.state(UPPER), "unchecked", "{state}");
        let pin = pin_on(f, UPPER);
        schedule::latest_on(f, UPPER, &pin).pass_on(f, UPPER, &pin, 0);
        if comes == Takes {
            assert_eq!(moves::place(pile, UPPER), "held", "{state}");
            moves::release(pile, UPPER);
            holds();
            let (offer, _) = offered(pile, "one").unwrap();
            assert_eq!(offer.first().unwrap(), UPPER, "{state}");
            answers(pile, "one", &offer, "approve");
        }
        assert!(offered(pile, "one").is_none(), "{state}");
        f.run(LAND);
        let main = pile.main();
        let text = f.run(&["cat-path", "repo", MAIN, &main, "a/upper.rs"]);
        assert_eq!(text, "upper\n", "{state}");
    });
}

#[test]
#[ignore = "requires host Git"]
fn an_upper_pr_is_decided_only_as_it_stands() {
    decided(false);
}

#[test]
#[ignore = "requires host Git"]
fn an_upper_pr_on_a_third_is_decided_only_as_it_stands() {
    decided(true);
}

#[test]
#[ignore = "requires host Git"]
fn an_approved_upper_pr_lands_after_every_state_of_the_one_below() {
    approved_once(false);
}

#[test]
#[ignore = "requires host Git"]
fn an_approved_upper_pr_lands_after_the_one_below_on_a_third() {
    approved_once(true);
}

/// What the forge gives as the commits of an offer.
fn bundled(pile: &Pile, reviewer: &str, offer: &[String; 4]) -> Vec<u8> {
    let [topic, tip, main, result] = offer;
    let line = format!("review-bundle td.git {topic} {tip} {main}");
    let mut ask = pile
        .f
        .command(&["ssh-reviewer", "repo", "td.git", reviewer]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", line).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let head = String::from_utf8_lossy(&out.stdout);
    let (head, _) = head.split_once("\n\n").unwrap();
    assert!(head.contains(&format!("\n-{main}")), "{head}");
    assert!(head.contains(&format!("\n{result} ")), "{head}");
    out.stdout
}

/// How many commits an offer holds that main lacks.
fn brings(pile: &Pile, bundle: &[u8], main: &str) -> String {
    let f = &pile.f;
    fs::write(f.scratch.join("offer.bundle"), bundle).unwrap();
    ssh::git_ssh(f, &["fetch", "-q", "host:td.git", MAIN], true);
    let spec = "+refs/heads/candidate:refs/heads/offer";
    f.git(&["fetch", "-q", "offer.bundle", spec]);
    f.git(&["rev-list", "--count", &format!("{main}..offer")])
}

/// Have a review of each PR taken by a reviewer of its own, who is told what
/// main is now.
fn all_offered(pile: &Pile, open: &[String]) -> Vec<(String, [String; 4])> {
    for topic in open {
        pile.f.run(&["review-request", "repo", topic]);
    }
    let main = pile.main();
    let mut taken: Vec<_> = (0..open.len())
        .map(|n| {
            let who = format!("reader{n}");
            let (offer, _) = offered(pile, &who).unwrap();
            (who, offer)
        })
        .collect();
    taken.sort_by(|(_, a), (_, b)| a.cmp(b));
    for (n, (topic, (who, offer))) in open.iter().zip(&taken).enumerate() {
        let own = [topic, &pile.tip(topic), &main, &pile.result(topic)];
        assert_eq!(offer.each_ref(), own);
        let bundle = bundled(pile, who, offer);
        if n + 1 == open.len() {
            let all = open.len().to_string();
            assert_eq!(brings(pile, &bundle, &main), all, "{topic}");
        }
    }
    taken
}

/// What pages, queue and agents' `checks` say of a stack from its bottom.
fn told_all(pile: &Pile, open: &[String]) {
    let mut below: Option<&String> = None;
    for topic in open {
        let state = below.map_or("unchecked", |_| "stacked");
        let on = below.map_or("-", String::as_str);
        assert_eq!(told(pile, topic), [state, on]);
        let row = after(&listed(pile, topic));
        assert_eq!(row.as_ref(), below, "{topic}");
        let page = visible(&pile.page(topic));
        let said = on.replace("refs/heads/", "Lands after ");
        assert_eq!(page.contains("Lands after"), below.is_some(), "{page}");
        assert!(below.is_none() || page.contains(&said), "{page}");
        assert!(!page.contains("did not land them"), "{page}");
        assert_eq!(pile.own(topic).len(), 1, "{topic}");
        if below.is_some() {
            undecidable(pile, topic);
        }
        below = Some(topic);
    }
}

/// Twelve PRs, each on the one before, land one after another as they were
/// prepared, with `high` of them open at a time. Every candidate goes on
/// naming the one that landed below it.
fn a_long_line(high: usize) {
    let pile = Pile::new("candidate");
    let f = &pile.f;
    let topic = |n: usize| format!("refs/heads/work/n{n:02}");
    let file = |n: usize| format!("a/n{n:02}.rs");
    let mut at = pile.base.clone();
    let mut open: Vec<String> = Vec::new();
    let mut pushed = 0;
    while pushed < 12 || !open.is_empty() {
        while pushed < 12 && open.len() < high {
            pushed += 1;
            let topic = topic(pushed);
            pile.start(&topic, &at);
            at = pile.push(&topic, &file(pushed), "text\n");
            pile.prepare();
            stands(&pile, &topic);
            open.push(topic);
        }
        let tickets = |open: &[String]| -> Vec<_> { open.iter().map(|t| pile.ticket(t)).collect() };
        let before = tickets(&open);
        told_all(&pile, &open);
        let taken = all_offered(&pile, &open);
        // The lowest one lands while all are read.
        let lowest = open.remove(0);
        let result = pile.result(&lowest);
        pile.land(&lowest);
        assert_eq!(pile.main(), result);
        // Before the forge has looked again, too.
        told_all(&pile, &open);
        assert!(pile.prepare().is_empty());
        assert_eq!(before.get(1..).unwrap(), tickets(&open));
        for (who, offer) in taken.iter().skip(1) {
            answers(&pile, who, offer, "approve");
        }
        let line: Vec<_> = open
            .iter()
            .zip(1..)
            .map(|(topic, n)| {
                // By as many reviewers as have read it so far.
                let said = f.run(&["reviews", "repo", topic]);
                assert!(said.lines().next().unwrap().ends_with(" none"), "{said}");
                let state = if n == 1 { "unchecked" } else { "stacked" };
                [topic.clone(), state.to_owned(), format!("{n}")]
            })
            .collect();
        let mut said = approvals(&pile);
        said.sort();
        assert_eq!(said, line);
        assert!(offered(&pile, "one").is_none());
    }
    for n in 1..=12 {
        f.run(&["cat-path", "repo", MAIN, &pile.main(), &file(n)]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn twelve_prs_land_in_a_line_two_open_at_a_time() {
    a_long_line(2);
}

#[test]
#[ignore = "requires host Git"]
fn twelve_prs_land_in_a_line_eight_open_at_a_time() {
    a_long_line(8);
}

/// A review begun before the lower PR changed counts for what it read, and
/// the next one is told what main is by then.
fn read_across(tall: bool) {
    let take = |pile: &Pile| {
        pile.f.run(&["review-request", "repo", UPPER]);
        offered(pile, "one").unwrap().0
    };
    each_since(tall, take, |pile, offer, state, comes, _| {
        answers(pile, "one", &offer, "approve");
        if comes == Waits {
            return;
        }
        assert_eq!(reviewed(pile, UPPER), comes != Takes, "{state}");
        pile.f.run(&["review-request", "repo", UPPER]);
        let (offer, _) = offered(pile, "two").unwrap();
        let own = [UPPER, &pile.tip(UPPER), &pile.main(), &pile.result(UPPER)];
        assert_eq!(offer, own.map(str::to_owned), "{state}");
        bundled(pile, "two", &offer);
    });
}

#[test]
#[ignore = "requires host Git"]
fn a_review_of_an_upper_pr_outlives_every_change_below() {
    read_across(false);
}

#[test]
#[ignore = "requires host Git"]
fn a_review_of_an_upper_pr_on_a_third_outlives_every_change_below() {
    read_across(true);
}

/// Approved, reviewed and checked together, a stack lands from its bottom,
/// and the pass covers nothing of the upper PR once the lower one changed.
fn grouped(tall: bool) {
    let stack: &[&str] = if tall {
        &[BOTTOM, LOWER, UPPER]
    } else {
        &[LOWER, UPPER]
    };
    let pass = |pile: &Pile| {
        approved(pile, stack);
        assert_eq!(named(&pile.check("pass")), Some(UPPER));
    };
    let has = |pile: &Pile, file: &str| {
        let args = ["cat-path", "repo", MAIN, &pile.main(), file];
        pile.f.command(&args).output().unwrap().status.success()
    };
    each_since(tall, pass, |pile, (), state, comes, _| {
        // Commits of the lower one that it took over wait for the owner.
        let held = approvals(pile).iter().any(|[_, _, place]| place == "held");
        assert_eq!(held, comes == Takes, "{state}");
        if held {
            moves::release(pile, UPPER);
        }
        let first = pile.line.land();
        let whole = matches!(
            state,
            "open" | "the lowest landed" | "landed" | "landed again"
        );
        assert_eq!(first.contains(&UPPER.to_owned()), whole, "{state}");
        assert_eq!(has(pile, "a/upper.rs"), whole, "{state}");
        let mut landed = first;
        for _ in 0..4 {
            for &topic in stack {
                if matches!(&*pile.state(topic), "unchecked" | "stacked") {
                    let (tip, under) = (pile.tip(topic), pile.under(topic));
                    let line = format!("review td.git {topic} {tip} {under} approve m high");
                    opinion::posted(&pile.f, "critic", &line, "");
                }
            }
            pile.check("pass");
            landed.extend(pile.line.land());
        }
        // From the bottom, and all but what waits for its author. With other
        // work, or a new PR under its name, the lower one is no longer below.
        let new = state == "other work" || state.ends_with(AGAIN);
        let apart = |t: &String| new && t == LOWER;
        landed.retain(|t| !apart(t));
        let place = |t: &&str| stack.iter().position(|s| s == t);
        let order: Vec<_> = landed.iter().map(|t| place(&t.as_str())).collect();
        assert!(order.is_sorted(), "{state}: {landed:?}");
        assert_eq!(has(pile, "a/upper.rs"), comes != Waits, "{state}");
        if comes != Waits {
            assert!(has(pile, "a/lower.rs"), "{state}");
        }
    });
}

#[test]
#[ignore = "requires host Git"]
fn a_group_lands_an_upper_pr_only_as_it_was_checked() {
    grouped(false);
}

#[test]
#[ignore = "requires host Git"]
fn a_group_of_three_lands_the_top_one_only_as_it_was_checked() {
    grouped(true);
}
