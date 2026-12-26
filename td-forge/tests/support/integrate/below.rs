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
    let pile = Pile::new("branch");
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
        if query.starts_with("pr=") || query.starts_with("history=") {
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
    for &(state, comes) in STATES {
        let pile = stack(tall);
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
        check(&pile, state, comes, on);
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
