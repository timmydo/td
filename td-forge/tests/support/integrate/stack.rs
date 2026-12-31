//! PRs on top of other open PRs.
use super::*;

#[path = "agents.rs"]
mod agents;
#[path = "below.rs"]
mod below;
#[path = "by_name.rs"]
mod by_name;
#[path = "changes.rs"]
mod changes;
#[path = "landed.rs"]
mod landed;
#[path = "moves.rs"]
mod moves;
#[path = "random.rs"]
mod random;
#[path = "several.rs"]
mod several;
#[path = "stored.rs"]
mod stored;

const LOWER: &str = "refs/heads/work/lower";
const UPPER: &str = "refs/heads/work/upper";
const TOP: &str = "refs/heads/work/top";

/// A protected forge and a client whose local branches are named after the
/// forge's.
struct Pile {
    line: group::Line,
}

impl std::ops::Deref for Pile {
    type Target = group::Line;

    fn deref(&self) -> &Self::Target {
        &self.line
    }
}

fn local(topic: &str) -> String {
    topic.replace("refs/heads/", "my/")
}

impl Pile {
    fn new(scope: &str) -> Self {
        Self::on(world(scope, RULES))
    }

    fn on(world: (Fixture, String)) -> Self {
        let line = group::Line::on(world);
        line.f.run(&[
            "set-agent",
            "repo",
            "alpha",
            "1",
            "refs/heads/",
            "trusted-sha1",
        ]);
        Self { line }
    }

    /// A PR with one commit on main, and another on top of it.
    fn two(scope: &str) -> Self {
        let pile = Self::new(scope);
        pile.start(LOWER, &pile.base);
        pile.push(LOWER, "a/lower.rs", "lower\n");
        pile.start(UPPER, &local(LOWER));
        pile.push(UPPER, "a/upper.rs", "upper\n");
        pile
    }

    /// Begin a local branch at a commit.
    fn start(&self, topic: &str, at: &str) {
        self.f.git(&["branch", "-f", &local(topic), at]);
    }

    fn commit(&self, topic: &str, file: &str, text: &str) {
        self.f.git(&["checkout", "-q", &local(topic)]);
        fs::write(self.f.scratch.join(file), text).unwrap();
        self.f.git(&["add", file]);
        self.f
            .git(&["commit", "-q", "-m", &format!("{file}: {text}")]);
        self.f.git(&["checkout", "-q", "work"]);
    }

    /// Commit a file and push the branch.
    fn push(&self, topic: &str, file: &str, text: &str) -> String {
        self.commit(topic, file, text);
        self.send(topic)
    }

    /// Rewrite the branch's last commit with another text and push it.
    fn amend(&self, topic: &str, file: &str, text: &str) -> String {
        self.f.git(&[
            "branch",
            "-f",
            &local(topic),
            &format!("{}~1", local(topic)),
        ]);
        self.push(topic, file, text)
    }

    /// Push the local branch over whatever the forge's holds, as an agent.
    fn send(&self, topic: &str) -> String {
        let to = format!("{}:{topic}", local(topic));
        ssh::git_ssh(
            &self.f,
            &["push", "-q", "--force", "host:td.git", &to],
            true,
        );
        self.tip(topic)
    }

    fn tip(&self, topic: &str) -> String {
        self.f.git(&["rev-parse", &local(topic)])
    }

    fn main(&self) -> String {
        main_id(&self.f)
    }

    /// Prepare as the loop does. What it says of each branch it looked at.
    fn prepare(&self) -> Vec<(String, String)> {
        let said = self.f.run(PREPARE);
        let words = |l: &str| {
            let mut words = l.split(' ').map(str::to_owned);
            (words.next().unwrap(), words.next().unwrap())
        };
        said.lines().map(words).collect()
    }

    /// The branch's line in the queue: its state, ticket, through and result.
    fn row(&self, topic: &str) -> Vec<String> {
        let queue = self.f.run(&["queue", "repo"]);
        let line = queue
            .lines()
            .find(|l| l.starts_with(&format!("{topic} ")))
            .unwrap_or_default();
        line.split(' ').skip(5).map(str::to_owned).collect()
    }

    fn state(&self, topic: &str) -> String {
        self.row(topic).first().cloned().unwrap_or_default()
    }

    /// What the owner decided on the branch's push.
    fn said(&self, topic: &str) -> String {
        let queue = self.f.run(&["queue", "repo"]);
        let line = queue.lines().find(|l| l.starts_with(topic)).unwrap();
        line.split(' ').nth(3).unwrap().to_owned()
    }

    fn ticket(&self, topic: &str) -> String {
        self.row(topic).get(1).cloned().unwrap()
    }

    fn result(&self, topic: &str) -> String {
        self.row(topic).get(3).cloned().unwrap()
    }

    /// Prepare a branch by hand on what its candidate goes on.
    fn again(&self, topic: &str) {
        self.select(topic, &self.tip(topic));
    }

    /// The same, up to one of its commits.
    fn select(&self, topic: &str, through: &str) {
        let queue = self.f.run(&["queue", "repo"]);
        let line = queue.lines().find(|l| l.starts_with(topic)).unwrap();
        let last = line.split(' ').nth(4).unwrap();
        let (pin, on) = (pin_on(&self.f, topic), self.under(topic));
        let who = "Scheduler <s@example.test> 1 +0000";
        self.f
            .run(&["prepare", "repo", topic, &pin, &on, through, who, last]);
    }

    /// What the candidate goes on, and where its own commits begin.
    fn ground(&self, topic: &str) -> [String; 2] {
        let log = self
            .f
            .run(&["candidate-log", "repo", topic, &pin_on(&self.f, topic)]);
        let fields: Vec<_> = log.lines().last().unwrap().split(' ').collect();
        [4, 2].map(|i| fields.get(i).copied().unwrap().to_owned())
    }

    fn under(&self, topic: &str) -> String {
        let [under, _] = self.ground(topic);
        under
    }

    fn floor(&self, topic: &str) -> String {
        let [_, floor] = self.ground(topic);
        floor
    }

    /// The subjects of the candidate's own commits, oldest first.
    fn own(&self, topic: &str) -> Vec<String> {
        let series = self
            .f
            .run(&["candidate-series", "repo", &self.ticket(topic)]);
        let subject = |l: &str| Some(l.strip_suffix('\n').unwrap_or(l).to_owned());
        series
            .lines()
            .filter(|l| l.contains(".rs: "))
            .filter_map(subject)
            .collect()
    }

    /// Land a candidate by hand, without checks.
    fn land(&self, topic: &str) {
        let (ticket, result) = (self.ticket(topic), self.result(topic));
        self.f
            .run(&["override-checks", "repo", &ticket, &result, "why"]);
        self.f.run(&["approve", "repo", &ticket, &result, "0", "-"]);
        self.f.run(&["land", "repo", &ticket, &result]);
    }

    fn page(&self, topic: &str) -> String {
        view(&self.f, &format!("pr={}", self.ticket(topic)))
    }
}

/// Every way to decide a candidate or to check it is refused.
fn undecidable(pile: &Pile, topic: &str) {
    let f = &pile.f;
    let (ticket, result) = (pile.ticket(topic), pile.result(topic));
    let main = pile.main();
    f.reject(&["override-checks", "repo", &ticket, &result, "why"]);
    f.reject(&["approve", "repo", &ticket, &result, "0", "-"]);
    f.reject(&["land", "repo", &ticket, &result]);
    f.run(LAND);
    assert_eq!(pile.main(), main);
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_on_another_goes_on_its_result_and_shows_its_own_commits() {
    for scope in ["branch", "split", "candidate"] {
        let pile = Pile::two(scope);
        let f = &pile.f;
        assert_eq!(pile.prepare().len(), 2);
        assert_eq!(pile.state(LOWER), "unchecked");
        assert_eq!(pile.state(UPPER), "stacked");
        let floor = pile.tip(LOWER);
        assert_eq!(pile.ground(UPPER), [pile.result(LOWER), floor]);
        assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
        // Nothing more to do, and the page says where it stands.
        assert!(pile.prepare().is_empty());
        let page = pile.page(UPPER);
        assert!(visible(&page).contains("Lands after work/lower"), "{page}");
        assert!(page.contains(&format!("?pr={}", pile.ticket(LOWER))));
        assert!(page.contains("a/upper.rs") && !page.contains("a/lower.rs"));
        let queue = view(f, "");
        assert!(
            visible(&queue).contains("Lands after work/lower"),
            "{queue}"
        );
        undecidable(&pile, UPPER);
        // The one below lands as it is: the same candidate can be decided.
        let ticket = pile.ticket(UPPER);
        pile.land(LOWER);
        assert_eq!(pile.state(UPPER), "unchecked");
        assert_eq!(pile.ticket(UPPER), ticket);
        assert!(pile.prepare().is_empty());
        assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
        assert!(!pile.page(UPPER).contains("Lands after"));
        pile.land(UPPER);
        for file in ["a/lower.rs", "a/upper.rs"] {
            f.run(&["cat-path", "repo", MAIN, &pile.main(), file]);
        }
    }
}

#[test]
#[ignore = "requires host Git"]
fn the_forge_replays_a_pr_when_the_one_below_changes() {
    let pile = Pile::two("branch");
    pile.prepare();
    let (old, result) = (pile.tip(LOWER), pile.result(LOWER));
    // Amended: the upper one still holds the first version, and only that.
    pile.amend(LOWER, "a/lower.rs", "again\n");
    assert_eq!(pile.state(UPPER), "stale");
    undecidable(&pile, UPPER);
    pile.prepare();
    assert_eq!(pile.state(UPPER), "stacked");
    assert_ne!(pile.result(LOWER), result);
    assert_eq!(pile.ground(UPPER), [pile.result(LOWER), old.clone()]);
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    // Main moves: both are replayed in one pass.
    let main = advance(&pile);
    pile.prepare();
    assert_eq!(pile.under(LOWER), main);
    assert_eq!(pile.ground(UPPER), [pile.result(LOWER), old.clone()]);
    // It lands in the version the upper one never held.
    pile.land(LOWER);
    assert_eq!(pile.state(UPPER), "unchecked");
    let main = advance(&pile);
    pile.prepare();
    assert_eq!(pile.ground(UPPER), [main, old]);
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    assert!(visible(&pile.page(UPPER)).contains("landed with work/lower"));
    pile.land(UPPER);
    let text = pile
        .f
        .run(&["cat-path", "repo", MAIN, &pile.main(), "a/lower.rs"]);
    assert_eq!(text, "again\n");
}

/// Land an unrelated PR.
fn advance(pile: &Pile) -> String {
    let main = pile.main();
    let n = pile.f.run(&["landing-log", "repo"]).lines().count();
    let topic = format!("refs/heads/work/other{n}");
    pile.start(&topic, &pile.base);
    pile.push(&topic, &format!("b/other{n}.rs"), "other\n");
    pile.prepare();
    pile.land(&topic);
    assert_ne!(pile.main(), main);
    pile.main()
}

#[test]
#[ignore = "requires host Git"]
fn a_conflict_with_the_pr_below_names_it() {
    let pile = Pile::two("branch");
    pile.push(UPPER, "a/lower.rs", "upper's own\n");
    pile.prepare();
    assert_eq!(pile.state(UPPER), "stacked");
    pile.amend(LOWER, "a/lower.rs", "something else\n");
    let said = pile.prepare();
    assert!(
        said.contains(&("conflict".into(), UPPER.into())),
        "{said:?}"
    );
    let queue = visible(&view(&pile.f, ""));
    assert!(queue.contains("Conflicts with work/lower"), "{queue}");
    undecidable(&pile, UPPER);
    // Rebased onto the new version, it goes on again.
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    assert_eq!(pile.state(UPPER), "stacked");
    assert_eq!(pile.floor(UPPER), pile.tip(LOWER));
}

/// Store a candidate for all of a branch's push, as if the replay had
/// once given this result.
fn pretend(pile: &Pile, topic: &str, result: &str) {
    pretend_on(pile, topic, result, 7, None);
}

/// The same with a ticket of these bytes, on main or on another such one, of
/// that branch, with that result and the pack that holds it.
fn pretend_on(
    pile: &Pile,
    topic: &str,
    result: &str,
    id: u8,
    below: Option<(u8, &str, &str, [u8; 32])>,
) {
    use td_db_types::Value::{Bytes, Null, Text, Uint};
    let f = &pile.f;
    let queue = f.run(&["queue", "repo"]);
    let line = queue.lines().find(|l| l.starts_with(topic)).unwrap();
    let words: Vec<_> = line.split(' ').collect();
    let revision = words.get(1).unwrap().split(':').next().unwrap();
    let word = |i: usize| words.get(i).unwrap().parse().unwrap();
    let (decision, previous) = (word(2), word(4));
    let revision = revision.parse().unwrap();
    let (main, tip) = (pile.main(), pile.tip(topic));
    let against = below.map_or(main.as_str(), |(_, _, result, _)| result);
    let source = below.map_or(pile.base.clone(), |(_, lower, ..)| pile.tip(lower));
    let under = below.map(|(id, ..)| [id; 32]);
    let carried = below.map(|(.., pack)| pack);
    let policy = f.run(&["main-policy", "repo"]);
    let policy = policy.split(' ').next().unwrap().parse().unwrap();
    let guard = [("guard_generation", &[Uint(0)][..])];
    let (ready, _) = f.db.txn_as(support::SCHEMA, &guard);
    let args = [
        Text(topic),
        Uint(revision),
        Text(&tip),
        Uint(previous),
        Bytes(&[id; 32]),
        Bytes(&ready.store_epoch),
        Text(&tip),
        Text(against),
        Text(result),
        Text(&tip),
        Bytes(WHO.as_bytes()),
        Uint(decision),
        Uint(policy),
        Bytes(&[id; 32]),
        Text(&source),
        Uint(1),
        under.as_ref().map_or(Null, |id| Bytes(id)),
        carried.as_ref().map_or(Null, |pack| Bytes(pack)),
    ];
    let why = f.db.abort_as(support::SCHEMA, &[("prepare", &args)]).1;
    assert_eq!(why, None);
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_below_that_is_replayed_otherwise_now_is_prepared_again() {
    // Another result than the one stored.
    let pile = Pile::two("branch");
    pretend(&pile, LOWER, &pile.base);
    let said = pile.prepare();
    let said: Vec<_> = said.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let all = [("prepared", LOWER), ("moved", UPPER), ("prepared", UPPER)];
    assert_eq!(said, all);
    assert_eq!(pile.under(UPPER), pile.result(LOWER));
    for topic in [LOWER, UPPER] {
        pile.land(topic);
    }
    // None at all: that is the lower one's conflict.
    let pile = Pile::two("branch");
    pile.start(OTHER, &pile.base);
    pile.push(OTHER, "a/lower.rs", "other\n");
    pile.f.run(&[
        "mark-review",
        "repo",
        LOWER,
        &pin_on(&pile.f, LOWER),
        "0",
        "deferred",
    ]);
    pile.prepare();
    pile.land(OTHER);
    pile.f.run(&[
        "mark-review",
        "repo",
        LOWER,
        &pin_on(&pile.f, LOWER),
        "1",
        "pending",
    ]);
    pretend(&pile, LOWER, &pile.tip(LOWER));
    let said = pile.prepare();
    assert!(
        said.contains(&("conflict".into(), LOWER.into())),
        "{said:?}"
    );
    assert!(said.contains(&("moved".into(), UPPER.into())), "{said:?}");
    assert!(!visible(&view(&pile.f, "")).contains("Conflicts with work/lower"));
}

/// Both lower ones are replayed otherwise now: the lowest comes first.
#[test]
#[ignore = "requires host Git"]
fn a_whole_stack_that_is_replayed_otherwise_now_is_prepared_again() {
    let pile = Pile::two("branch");
    pile.start(TOP, &local(UPPER));
    pile.push(TOP, "a/top.rs", "top\n");
    pile.start(OTHER, &pile.base);
    pile.push(OTHER, "a/other.rs", "other\n");
    pile.prepare();
    // The pack that a PR on the other one carries.
    let side = "refs/heads/work/side";
    pile.start(side, &local(OTHER));
    pile.push(side, "a/side.rs", "side\n");
    let root = pile.f.scratch.path();
    let before = packs(root);
    pile.prepare();
    let mut new = packs(root);
    new.retain(|p| !before.contains(p));
    assert_eq!(new.len(), 1, "{new:?}");
    let pack = new.first().unwrap();
    let pack = id32(pack.file_stem().unwrap().to_str().unwrap());
    // As if the lowest had once given that one's result.
    let (lower, upper) = (pile.result(OTHER), pile.tip(LOWER));
    pretend_on(&pile, LOWER, &lower, 7, None);
    pretend_on(&pile, UPPER, &upper, 8, Some((7, LOWER, &lower, pack)));
    assert_eq!(pile.state(UPPER), "stacked");
    let said = pile.prepare();
    let first = said.iter().position(|s| s.0 == "prepared");
    assert_eq!(
        first.and_then(|n| said.get(n)).unwrap().1,
        LOWER,
        "{said:?}"
    );
    assert_eq!(pile.under(UPPER), pile.result(LOWER));
    assert_eq!(pile.under(TOP), pile.result(UPPER));
    for topic in [LOWER, UPPER, TOP] {
        pile.land(topic);
        pile.prepare();
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_open_pr_is_found_among_many_dead_pushes_of_its_commit() {
    let pile = Pile::new("branch");
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/lower.rs", "lower\n");
    for n in 0..20 {
        let topic = format!("refs/heads/work/dead{n}");
        pile.start(&topic, &local(LOWER));
        let tip = pile.send(&topic);
        let to = format!(":{topic}");
        ssh::git_ssh(&pile.f, &["push", "-q", "host:td.git", &to], true);
        assert_eq!(tip, pile.tip(LOWER));
    }
    pile.send(LOWER);
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
}

/// Prepare a branch's whole push by hand, whether or not the forge has
/// looked at it.
fn by_hand(pile: &Pile, topic: &str, on: &str, previous: &str) {
    let pin = pin_on(&pile.f, topic);
    let tip = pile.tip(topic);
    let args = ["prepare", "repo", topic, &pin, on, &tip, WHO, previous];
    pile.f.run(&args);
}

#[test]
#[ignore = "requires host Git"]
fn a_preparation_by_hand_looks_at_what_is_new() {
    // A push onto another PR, before any pass.
    let pile = Pile::new("candidate");
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/lower.rs", "lower\n");
    pile.prepare();
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    by_hand(&pile, UPPER, &pile.result(LOWER), "0");
    assert_eq!(pile.state(UPPER), "stacked");
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    // The PR below lands, then the first commit of the one above.
    let first = pile.tip(UPPER);
    pile.push(UPPER, "a/more.rs", "more\n");
    pile.land(LOWER);
    pile.prepare();
    pile.select(UPPER, &first);
    pile.land(UPPER);
    by_hand(&pile, UPPER, &pile.main(), "2");
    assert_eq!(pile.own(UPPER), ["a/more.rs: more"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_name_used_again_is_another_pr() {
    let pile = Pile::two("branch");
    pile.prepare();
    pile.f
        .run(&["update-refs", "repo", LOWER, &pile.tip(LOWER), "-"]);
    // The name comes back with work the upper PR never held.
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "b/new.rs", "new\n");
    pile.prepare();
    assert_eq!(pile.under(UPPER), pile.main());
    assert_eq!(pile.own(UPPER), ["a/lower.rs: lower", "a/upper.rs: upper"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_stack_three_high_lands_from_its_bottom() {
    let pile = Pile::two("branch");
    pile.start(TOP, &local(UPPER));
    pile.push(TOP, "a/top.rs", "top\n");
    // One pass prepares all three.
    pile.prepare();
    assert_eq!(pile.state(TOP), "stacked");
    assert_eq!(pile.ground(TOP), [pile.result(UPPER), pile.tip(UPPER)]);
    assert_eq!(pile.own(TOP), ["a/top.rs: top"]);
    undecidable(&pile, TOP);
    pile.amend(LOWER, "a/lower.rs", "again\n");
    pile.prepare();
    assert_eq!(pile.under(TOP), pile.result(UPPER));
    assert_eq!(pile.under(UPPER), pile.result(LOWER));
    for topic in [LOWER, UPPER, TOP] {
        for above in [UPPER, TOP] {
            if above != topic && pile.state(above) == "stacked" {
                undecidable(&pile, above);
            }
        }
        pile.land(topic);
        pile.prepare();
    }
    let files = pile
        .f
        .run(&["cat-path", "repo", MAIN, &pile.main(), "a/top.rs"]);
    assert_eq!(files, "top\n");
}

#[test]
#[ignore = "requires host Git"]
fn prs_that_hold_each_others_tips_do_not_wait_for_each_other() {
    let pile = Pile::two("branch");
    // The lower one takes the upper one's commit, then the upper one that.
    pile.start(LOWER, &local(UPPER));
    pile.push(LOWER, "b/lower.rs", "more\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "b/upper.rs", "more\n");
    pile.prepare();
    assert_eq!(pile.under(LOWER), pile.main());
    assert_eq!(pile.state(LOWER), "unchecked");
    assert_eq!(pile.state(UPPER), "stacked");
    assert_eq!(pile.own(UPPER), ["b/upper.rs: more"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_draft_is_no_pr_to_sit_on() {
    let pile = Pile::new("branch");
    let draft = "refs/heads/draft/lower";
    pile.start(draft, &pile.base);
    pile.push(draft, "a/lower.rs", "lower\n");
    pile.start(UPPER, &local(draft));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    assert_eq!(pile.under(UPPER), pile.main());
    assert_eq!(pile.own(UPPER), ["a/lower.rs: lower", "a/upper.rs: upper"]);
}

#[test]
#[ignore = "requires host Git"]
fn of_two_branches_at_one_commit_neither_is_below() {
    let pile = Pile::two("branch");
    let twin = "refs/heads/work/twin";
    pile.start(twin, &local(LOWER));
    pile.send(twin);
    pile.prepare();
    assert_eq!(pile.under(LOWER), pile.main());
    assert_eq!(pile.under(twin), pile.main());
    // Of the two, the older push is the one below.
    assert_eq!(pile.under(UPPER), pile.result(LOWER));
    assert!(visible(&pile.page(UPPER)).contains("Lands after work/lower"));
    // Closed, it leaves nothing: the other one offers its commits.
    pile.f
        .run(&["update-refs", "repo", LOWER, &pile.tip(LOWER), "-"]);
    pile.prepare();
    assert_eq!(pile.under(UPPER), pile.result(twin));
    let page = visible(&pile.page(UPPER));
    assert!(page.contains("Lands after work/twin"), "{page}");
    assert!(!page.contains("did not land"), "{page}");
}

/// A PR's state in an agent's `checks`, and the branch it lands after.
fn told(pile: &Pile, topic: &str) -> [String; 2] {
    let mut ask = pile.f.command(&["ssh", "repo", "td.git", "alpha"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
    let said = String::from_utf8(out.unwrap().stdout).unwrap();
    let start = format!("{topic} ");
    let line = said.lines().find(|l| l.starts_with(&start)).unwrap();
    let words: Vec<_> = line.split(' ').collect();
    [2, 8].map(|i| words.get(i).copied().unwrap().to_owned())
}

#[test]
#[ignore = "requires host Git"]
fn checks_name_the_pr_below() {
    let pile = Pile::two("branch");
    pile.prepare();
    assert_eq!(told(&pile, LOWER), ["unchecked", "-"]);
    assert_eq!(told(&pile, UPPER), ["stacked", LOWER]);
}

#[test]
#[ignore = "requires host Git"]
fn commits_the_pr_below_gave_up_are_the_upper_ones() {
    let pile = Pile::new("branch");
    pile.start(LOWER, &pile.base);
    let first = pile.push(LOWER, "a/one.rs", "one\n");
    pile.push(LOWER, "a/two.rs", "two\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    pile.start(LOWER, &first);
    pile.send(LOWER);
    let both = ["a/two.rs: two", "a/upper.rs: upper"];
    pile.prepare();
    assert_eq!(pile.ground(UPPER), [pile.result(LOWER), first.clone()]);
    assert_eq!(pile.own(UPPER), both);
    // What it holds next does not stand for them, open or landed.
    pile.push(LOWER, "a/three.rs", "three\n");
    pile.push(UPPER, "a/upper.rs", "more\n");
    pile.prepare();
    let all = [&both[..], &["a/upper.rs: more"]].concat();
    assert_eq!(pile.ground(UPPER), [pile.result(LOWER), first]);
    assert_eq!(pile.own(UPPER), all);
    pile.land(LOWER);
    advance(&pile);
    pile.prepare();
    assert_eq!(pile.own(UPPER), all);
}

#[test]
#[ignore = "requires host Git"]
fn a_copy_of_another_pr_does_not_stand_for_its_commits_later() {
    let pile = Pile::two("branch");
    let twin = "refs/heads/work/twin";
    pile.start(twin, &local(LOWER));
    pile.send(twin);
    pile.prepare();
    assert_eq!(pile.under(UPPER), pile.result(LOWER));
    // The copy turns to other work, and the original is closed.
    pile.start(twin, &pile.base);
    pile.push(twin, "b/twin.rs", "twin\n");
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    pile.f
        .run(&["update-refs", "repo", LOWER, &pile.tip(LOWER), "-"]);
    pile.prepare();
    let both = ["a/lower.rs: lower", "a/upper.rs: upper"];
    assert_eq!(pile.under(UPPER), pile.main());
    assert_eq!(pile.own(UPPER), both);
    // Nor once it lands with that work.
    pile.land(twin);
    pile.push(UPPER, "a/upper.rs", "more\n");
    pile.prepare();
    assert_eq!(pile.under(UPPER), pile.main());
    assert_eq!(pile.own(UPPER), [&both[..], &["a/upper.rs: more"]].concat());
}

#[test]
#[ignore = "requires host Git"]
fn a_push_that_main_had_does_not_stand_for_what_main_lost() {
    let pile = Pile::two("branch");
    let f = &pile.f;
    pile.prepare();
    // Main has this one's commit when the forge first looks at it, and is
    // then rewritten without.
    let begun = "refs/heads/work/begun";
    pile.start(begun, &local(LOWER));
    pile.send(begun);
    pile.land(LOWER);
    assert_eq!(pile.tip(begun), pile.main());
    pile.prepare();
    let old = "refs/heads/work/old";
    f.run(&["fork-ref", "repo", MAIN, &pile.main(), old]);
    pile.start(old, &pile.base);
    pile.push(old, "b/other.rs", "other\n");
    f.run(&["set-main", "repo", old, &pile.main(), "why"]);
    pile.start(begun, &pile.base);
    pile.push(begun, "b/begun.rs", "begun\n");
    // This one is new to the forge after all that, so it lists the commit.
    pile.push(UPPER, "a/upper.rs", "more\n");
    pile.prepare();
    let all = ["a/lower.rs: lower", "a/upper.rs: upper", "a/upper.rs: more"];
    assert_eq!(pile.under(UPPER), pile.main());
    assert_eq!(pile.own(UPPER), all);
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_reset_to_the_new_version_of_another_gives_up_its_commits() {
    let pile = Pile::two("branch");
    pile.start(TOP, &local(UPPER));
    pile.push(TOP, "a/top.rs", "top\n");
    pile.prepare();
    pile.amend(LOWER, "a/lower.rs", "again\n");
    pile.start(UPPER, &local(LOWER));
    pile.send(UPPER);
    pile.prepare();
    let both = ["a/upper.rs: upper", "a/top.rs: top"];
    assert_eq!(pile.under(TOP), pile.result(LOWER));
    assert_eq!(pile.own(TOP), both);
    pile.push(UPPER, "b/new.rs", "new\n");
    pile.prepare();
    assert_eq!(pile.own(TOP), both);
    pile.land(LOWER);
    pile.land(UPPER);
    pile.prepare();
    assert_eq!(pile.own(TOP), both);
}

#[test]
#[ignore = "requires host Git"]
fn commits_main_was_rewritten_without_are_the_upper_ones() {
    let pile = Pile::two("branch");
    let f = &pile.f;
    pile.prepare();
    pile.land(LOWER);
    let old = "refs/heads/work/old";
    f.run(&["fork-ref", "repo", MAIN, &pile.main(), old]);
    pile.start(old, &pile.base);
    pile.push(old, "b/other.rs", "other\n");
    f.run(&["set-main", "repo", old, &pile.main(), "why"]);
    pile.prepare();
    assert_eq!(pile.under(UPPER), pile.main());
    assert_eq!(pile.own(UPPER), ["a/lower.rs: lower", "a/upper.rs: upper"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_above_eight_others_waits() {
    let pile = Pile::new("branch");
    let topic = |n: usize| format!("refs/heads/work/n{n}");
    let mut at = pile.base.clone();
    for n in 1..=9 {
        pile.start(&topic(n), &at);
        at = pile.push(&topic(n), &format!("a/n{n}.rs"), "text\n");
    }
    assert_eq!(pile.prepare().len(), 8);
    assert_eq!(pile.state(&topic(8)), "stacked");
    assert_eq!(pile.state(&topic(9)), "unprepared");
    let queue = visible(&view(&pile.f, ""));
    assert!(queue.contains("Waiting for the PR below"), "{queue}");
    pile.land(&topic(1));
    assert_eq!(pile.prepare().len(), 1);
    assert_eq!(pile.state(&topic(9)), "stacked");
}

/// Main got the first four with another branch, and the queue lists the top
/// one first.
#[test]
#[ignore = "requires host Git"]
fn an_empty_pr_does_not_count_among_the_eight() {
    let pile = Pile::new("branch");
    let topic = |n: usize| format!("refs/heads/work/n{}", 40 - n);
    let mut at = pile.base.clone();
    for n in 1..=12 {
        pile.start(&topic(n), &at);
        at = pile.push(&topic(n), &format!("a/n{n}.rs"), "text\n");
    }
    pile.prepare();
    pile.start(OTHER, &local(&topic(4)));
    pile.push(OTHER, "a/other.rs", "other\n");
    pile.f
        .run(&["set-main", "repo", OTHER, &pile.main(), "why"]);
    // The first one is another by now, so the other three sit on work.
    pile.start(&topic(1), &pile.base);
    pile.push(&topic(1), "b/new.rs", "new\n");
    pile.prepare();
    pile.prepare();
    let states = |some: &[usize]| -> Vec<_> {
        let state = |n: &usize| pile.state(&topic(*n));
        some.iter().map(state).collect()
    };
    assert_eq!(states(&[1, 2, 4]), ["unchecked", "stale", "stale"]);
    assert_eq!(pile.under(&topic(5)), pile.result(&topic(1)));
    assert_eq!(states(&[5, 11, 12]), ["stacked", "stacked", "unprepared"]);
}

/// The active approvals: each branch's state and place in the line.
fn approvals(pile: &Pile) -> Vec<[String; 3]> {
    let list = pile.f.run(&["standing-approvals", "repo"]);
    list.lines()
        .skip(1)
        .filter(|l| !["took ", "waits "].iter().any(|w| l.starts_with(w)))
        .map(|l| {
            let words: Vec<_> = l.split(' ').collect();
            [1, 5, 9].map(|i| words.get(i).copied().unwrap().to_owned())
        })
        .collect()
}

/// Approve the branch's current candidate to land when ready.
fn stands(pile: &Pile, topic: &str) {
    let (ticket, result) = (pile.ticket(topic), pile.result(topic));
    pile.f.run(&["land-when-ready", "repo", &ticket, &result]);
}

/// Pass the branch's check and its review.
fn passes(pile: &Pile, topic: &str) {
    let f = &pile.f;
    let pin = pin_on(f, topic);
    schedule::latest_on(f, topic, &pin).pass_on(f, topic, &pin, 0);
    opinion::review_on(f, topic, "approve", "");
}

#[test]
#[ignore = "requires host Git"]
fn one_approval_of_an_upper_pr_lasts_until_it_lands() {
    let pile = Pile::two("candidate");
    let f = &pile.f;
    pile.prepare();
    let page = pile.page(UPPER);
    assert!(visible(&page).contains("Land when ready"), "{page}");
    stands(&pile, UPPER);
    let page = visible(&pile.page(UPPER));
    assert!(page.contains("after the PR below"), "{page}");
    let waits = [UPPER, "stacked", "-"].map(str::to_owned);
    assert_eq!(approvals(&pile), std::slice::from_ref(&waits));
    // It says nothing of the lower one, which nobody approved.
    passes(&pile, LOWER);
    let main = pile.main();
    f.run(LAND);
    assert_eq!(pile.main(), main);
    // A new version below, and a push of its own.
    pile.amend(LOWER, "a/lower.rs", "again\n");
    pile.push(UPPER, "a/upper.rs", "more\n");
    pile.prepare();
    assert_eq!(approvals(&pile), std::slice::from_ref(&waits));
    let since = visible(&view(f, &format!("since={}", pile.ticket(UPPER))));
    assert!(since.contains("a/upper.rs"), "{since}");
    f.run(LAND);
    assert_eq!(pile.main(), main);
    // Once the lower one has landed, it needs its own check and review.
    pile.land(LOWER);
    pile.prepare();
    let main = pile.main();
    f.run(LAND);
    assert_eq!(pile.main(), main);
    passes(&pile, UPPER);
    f.run(LAND);
    assert_ne!(pile.main(), main);
    let text = f.run(&["cat-path", "repo", MAIN, &pile.main(), "a/upper.rs"]);
    assert_eq!(text, "more\n");
}

#[test]
#[ignore = "requires host Git"]
fn the_policy_of_an_unlanded_pr_is_never_read() {
    for (rules, theirs, on) in [("", RULES, false), (RULES, "nonsense\n", true)] {
        let pile = Pile::on(world("branch", rules));
        pile.start(LOWER, &pile.base);
        pile.push(LOWER, POLICY, theirs);
        pile.start(UPPER, &local(LOWER));
        pile.push(UPPER, "a/upper.rs", "upper\n");
        pile.prepare();
        let page = visible(&pile.page(UPPER));
        assert_eq!(page.contains("Land when ready"), on, "{page}");
        assert_eq!(page.contains("Automatic landing is off"), !on, "{page}");
    }
}

/// As after the update that brought stacks, too.
#[test]
#[ignore = "requires host Git"]
fn a_pr_prepared_on_main_moves_when_one_below_it_opens() {
    let pile = Pile::new("branch");
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/lower.rs", "lower\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    let both = ["a/lower.rs: lower", "a/upper.rs: upper"];
    assert_eq!(pile.own(UPPER), both);
    assert!(!pile.page(UPPER).contains("id=\"below\""));
    let old = pile.ticket(UPPER);
    stands(&pile, UPPER);
    pile.send(LOWER);
    pile.prepare();
    assert_ne!(pile.ticket(UPPER), old);
    assert_eq!(pile.state(UPPER), "stacked");
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    assert_eq!(approvals(&pile).len(), 1);
}

/// The queue's section a PR is in.
fn section(html: &str, topic: &str) -> String {
    let rows = html.split("<article");
    let before: String = rows.take_while(|r| !below::begins(r, topic)).collect();
    let (_, id) = before.rsplit_once("<h2 id=\"").unwrap();
    id.split('"').next().unwrap().to_owned()
}

/// What can be true of a PR while it waits to land, the section that puts it
/// in, and what its row and its page say.
const HELD_UP: &[(&str, &str, &str)] = &[
    ("approved", "standing", ""),
    (
        "held",
        "hold",
        "On hold: it does not land and is checked last",
    ),
    ("wait", "fix", "Waiting for a fix: a review asks for one"),
    (
        "part",
        "standing",
        "Only its first commits are selected: yours to land",
    ),
    ("empty", "blocked", "Its commits cannot be put on main"),
];

#[test]
#[ignore = "requires host Git"]
fn a_pr_on_another_stands_in_the_section_of_one_on_main() {
    for &(what, wanted, says) in HELD_UP {
        for topic in [LOWER, UPPER] {
            let pile = Pile::two("branch");
            let f = &pile.f;
            let first = pile.tip(topic);
            pile.push(topic, "b/more.rs", "more\n");
            pile.prepare();
            stands(&pile, topic);
            match what {
                "held" => line::act(f, "hold-landing", topic),
                "wait" => {
                    let (tip, under) = (pile.tip(topic), pile.under(topic));
                    let line = format!("review td.git {topic} {tip} {under} wait m high");
                    assert!(opinion::posted(f, "critic", &line, "Fix this."), "{line}");
                }
                "part" => pile.select(topic, &first),
                "empty" => {
                    pile.start(OTHER, &local(topic));
                    pile.push(OTHER, "b/other.rs", "other\n");
                    f.run(&["set-main", "repo", OTHER, &pile.main(), "why"]);
                    pile.prepare();
                }
                _ => (),
            }
            let html = view(f, "");
            assert_eq!(section(&html, topic), wanted, "{what} {topic}");
            let says = match (says, topic) {
                ("", UPPER) => "Approved to land when ready, after the PR below",
                ("", _) => "Lands when checks pass and an agent's review allows it",
                _ => says,
            };
            let row = below::says(&pile, topic);
            assert!(row.contains(says), "{what} {topic}: {row}");
            if what != "empty" {
                let page = visible(&pile.page(topic));
                assert!(page.contains(says), "{what} {topic}: {page}");
            }
        }
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_issue_names_the_pr_on_another_that_closes_it() {
    let pile = Pile::two("branch");
    issues::file(&pile.f, "other", "One");
    pile.f.git(&["checkout", "-q", &local(UPPER)]);
    let text = "Upper\n\nFixes #1001\n\nChecks: all";
    pile.f.git(&["commit", "-q", "--amend", "-m", text]);
    pile.f.git(&["checkout", "-q", "work"]);
    pile.send(UPPER);
    pile.prepare();
    let (_service, site) = review::sessions::issues::site(&pile.f);
    let named = |pile: &Pile| {
        let page = site.get("issue=1001", 200);
        let link = format!(
            r#"<p>Closed when this lands: <a href="/?pr={}">"#,
            pile.ticket(UPPER)
        );
        assert_eq!(page.contains(&link), page.contains("Closed when"), "{page}");
        page.contains(&link)
    };
    stands(&pile, UPPER);
    assert!(named(&pile));
    // The one below is another candidate: it stands on nothing.
    pile.amend(LOWER, "a/lower.rs", "again\n");
    assert!(!named(&pile));
    pile.prepare();
    assert!(named(&pile));
    pile.land(LOWER);
    pile.prepare();
    assert!(named(&pile));
}

/// The one on top names no issue: it waits with the one below, as always.
#[test]
#[ignore = "requires host Git"]
fn a_pr_on_one_that_waits_for_an_issue_waits_with_it() {
    let pile = Pile::two("branch");
    let f = &pile.f;
    issues::file(f, "other", "One");
    f.git(&["checkout", "-q", &local(LOWER)]);
    let text = "Lower\n\nAfter: #1001\n\nChecks: all";
    f.git(&["commit", "-q", "--amend", "-m", text]);
    f.git(&["checkout", "-q", "work"]);
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.send(LOWER);
    pile.prepare();
    for topic in [LOWER, UPPER] {
        allowed(&pile, topic);
    }
    assert!(pile.check("pass").is_empty());
    assert!(pile.line.land().is_empty());
    let list = f.run(&["standing-approvals", "repo"]);
    assert_eq!(list.matches("Waits for #1001 \"One\"").count(), 1, "{list}");
    assert!(!pile.page(UPPER).contains("#1001"));
    issues::write(f, &["issue-close", "repo", "1001", "1"], "done");
    while !pile.check("pass").is_empty() {}
    assert_eq!(pile.line.land(), [LOWER, UPPER]);
}

/// Approved once the one below had landed, and approved before that
/// changed: only the second was on a version main never got.
#[test]
#[ignore = "requires host Git"]
fn what_changed_since_an_approval_tells_a_rewritten_main_from_a_new_pr_below() {
    for landed in [true, false] {
        let pile = Pile::two("branch");
        let f = &pile.f;
        pile.prepare();
        if landed {
            pile.land(LOWER);
        }
        stands(&pile, UPPER);
        if landed {
            let old = "refs/heads/work/old";
            f.run(&["fork-ref", "repo", MAIN, &pile.main(), old]);
            pile.start(old, &pile.base);
            pile.push(old, "b/other.rs", "other\n");
            f.run(&["set-main", "repo", old, &pile.main(), "why"]);
        } else {
            pile.amend(LOWER, "a/lower.rs", "again\n");
        }
        pile.amend(UPPER, "a/upper.rs", "again\n");
        pile.prepare();
        let page = visible(&view(f, &format!("since={}", pile.ticket(UPPER))));
        let says = [
            page.contains("Main was rewritten since you approved"),
            page.contains("The PR below it has changed since you approved"),
        ];
        assert_eq!(says, [landed, !landed], "{page}");
    }
}

/// Take the review a reviewer is offered: branch, tip, main and result, and
/// the prompt.
fn offered(pile: &Pile, reviewer: &str) -> Option<([String; 4], String)> {
    let mut ask = pile
        .f
        .command(&["ssh-reviewer", "repo", "td.git", reviewer]);
    ask.env("SSH_ORIGINAL_COMMAND", "review-next td.git 0");
    let out = ask.stdin(std::process::Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8(out.stdout).unwrap();
    let (line, prompt) = said.split_once('\n').unwrap();
    let words: Vec<_> = line.split(' ').collect();
    (words.first() == Some(&"wanted")).then(|| {
        let word = |i: usize| words.get(i).copied().unwrap().to_owned();
        ([1, 2, 3, 4].map(word), prompt.to_owned())
    })
}

fn answers(pile: &Pile, reviewer: &str, offer: &[String; 4], verdict: &str) {
    let [topic, tip, main, _] = offer;
    let line = format!("review td.git {topic} {tip} {main} {verdict} m high");
    assert!(opinion::posted(&pile.f, reviewer, &line, "Fine."), "{line}");
}

/// A closed PR leaves its commits to the one above it. What a review said of
/// the upper one's own does not lead the page of both.
#[test]
#[ignore = "requires host Git"]
fn a_review_of_fewer_commits_does_not_lead_the_page() {
    const LEADS: &str = "id=\"about\"";
    for verdict in ["comment", "wait"] {
        let pile = Pile::two("candidate");
        let f = &pile.f;
        pile.prepare();
        let say = |reviewer: &str, text: &str| {
            let (tip, main) = (pile.tip(UPPER), pile.under(UPPER));
            let line = format!("review td.git {UPPER} {tip} {main} {verdict} m high");
            let text = format!("## For the owner\n\n{text}\n\n## Findings\n\nLow: a name.\n");
            assert!(opinion::posted(f, reviewer, &line, &text), "{line}");
        };
        say("one", "The upper one alone.");
        let page = pile.page(UPPER);
        assert!(page.contains(LEADS), "{page}");
        assert!(page.contains("<p>The upper one alone.</p>"), "{page}");
        f.run(&["update-refs", "repo", LOWER, &pile.tip(LOWER), "-"]);
        pile.prepare();
        assert_eq!(pile.under(UPPER), pile.main());
        let page = pile.page(UPPER);
        assert!(!page.contains(LEADS) && !page.contains("#about"), "{page}");
        let whole = "## For the owner\n\nThe upper one alone.\n\n## Findings\n\nLow: a name.";
        assert!(page.contains(whole), "{page}");
        let warned = page.contains("does not count for this result");
        assert_eq!(warned, verdict == "comment", "{page}");
        // One of all that is shown leads again, and the other stays whole.
        say("two", "Both of them.");
        let page = pile.page(UPPER);
        assert!(page.contains(LEADS), "{page}");
        assert!(page.contains("<p>Both of them.</p>"), "{page}");
        assert!(page.contains(whole), "{page}");
    }
}

/// Whether a review of the branch's push covers its candidate, so that none
/// is asked for.
fn reviewed(pile: &Pile, topic: &str) -> bool {
    let said = pile.f.run(&["reviews", "repo", topic]);
    let first: Vec<_> = said.lines().next().unwrap().split(' ').collect();
    first.get(2..) == Some(&["1", "none"])
}

#[test]
#[ignore = "requires host Git"]
fn a_review_of_an_upper_pr_reads_and_covers_its_own_commits() {
    let pile = Pile::two("candidate");
    let f = &pile.f;
    pile.prepare();
    for topic in [LOWER, UPPER] {
        f.run(&["review-request", "repo", topic]);
    }
    let (lower, prompt) = offered(&pile, "one").unwrap();
    assert_eq!(lower.first().unwrap(), LOWER);
    assert!(!prompt.contains("other pull requests"), "{prompt}");
    let (upper, prompt) = offered(&pile, "two").unwrap();
    let (main, under, result) = (pile.main(), pile.under(UPPER), pile.result(UPPER));
    let own = [UPPER, &pile.tip(UPPER), &main, &result].map(str::to_owned);
    assert_eq!(upper, own);
    assert!(prompt.contains(&format!("`git log {under}..{result}`")));
    assert!(prompt.contains("read them as context only"), "{prompt}");
    // What a reviewer that holds main alone fetches is all it needs.
    let line = format!("review-bundle td.git {UPPER} {} {main}", pile.tip(UPPER));
    let mut ask = f.command(&["ssh-reviewer", "repo", "td.git", "two"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", line).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    fs::write(f.scratch.join("offer.bundle"), &out.stdout).unwrap();
    let bare = f.scratch.join("reader");
    fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "."]);
    f.git(&["branch", "reader", &main]);
    git(&bare, &["fetch", "-q", "..", &format!("reader:{MAIN}")]);
    git(
        &bare,
        &[
            "fetch",
            "-q",
            "../offer.bundle",
            "refs/heads/candidate:refs/heads/review",
        ],
    );
    git(&bare, &["fsck", "--strict"]);
    assert_eq!(git(&bare, &["rev-parse", "review"]).trim(), result);
    let names = git(&bare, &["diff", "--name-only", &under, &result]);
    assert_eq!(names.trim(), "a/upper.rs");
    assert!(!reviewed(&pile, UPPER));
    answers(&pile, "two", &upper, "approve");
    assert!(reviewed(&pile, UPPER) && !reviewed(&pile, LOWER));
    // It lasts while the same commits are replayed cleanly.
    pile.amend(LOWER, "a/lower.rs", "again\n");
    pile.prepare();
    assert!(reviewed(&pile, UPPER) && !reviewed(&pile, LOWER));
    pile.land(LOWER);
    pile.prepare();
    assert!(reviewed(&pile, UPPER));
    assert!(offered(&pile, "two").is_none());
}

/// A PR on another changes a file and puts main's version back. The reviewer
/// holds that version, so the bundle must not carry it again as a delta of
/// the version between: Git would go round between the two without end.
#[test]
#[ignore = "requires host Git"]
fn a_stacked_pr_that_restores_a_file_gives_a_pack_git_can_read() {
    const FILE: &str = "a/long.rs";
    // Of numbers that do not compress, so that a delta is the shorter form.
    let text = |n: u32| {
        let mut word = 1u64;
        let mut text = format!("version {n}\n");
        for _ in 0..200 {
            word = word.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            text.push_str(&format!("{word:016x}\n"));
        }
        text
    };
    let pile = Pile::new("candidate");
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FILE, &text(1));
    pile.prepare();
    pile.land(LOWER);
    let main = pile.main();
    f.git(&["branch", "reader", &main]);
    pile.start(UPPER, &main);
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.start(TOP, &local(UPPER));
    pile.commit(TOP, FILE, &text(2));
    pile.commit(TOP, "a/top.rs", "top\n");
    pile.push(TOP, FILE, &text(1));
    pile.prepare();
    let result = pile.result(TOP);
    let line = format!("review-bundle td.git {TOP} {} {main}", pile.tip(TOP));
    let mut ask = f.command(&["ssh-reviewer", "repo", "td.git", "two"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", line).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    fs::write(f.scratch.join("offer.bundle"), &out.stdout).unwrap();
    let bare = f.scratch.join("reader");
    fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "."]);
    git(&bare, &["fetch", "-q", "..", &format!("reader:{MAIN}")]);
    git(&bare, &["repack", "-q", "-a", "-d"]);
    let head = "refs/heads/candidate:refs/heads/review";
    let fetch = ["-c", "fetch.unpackLimit=1", "fetch", "-q"];
    git(&bare, &[&fetch[..], &["../offer.bundle", head]].concat());
    // A circle needs an object twice in the pack. Looking at the index
    // alone, a failure here does not run into one.
    let held = git(&bare, &["rev-parse", &format!("{main}:{FILE}")]);
    let mut packs = 0;
    for file in fs::read_dir(bare.join("objects/pack")).unwrap() {
        let file = file.unwrap().path();
        if file.extension().is_none_or(|e| e != "idx") {
            continue;
        }
        packs += 1;
        let list = Command::new("git")
            .current_dir(&bare)
            .arg("show-index")
            .stdin(File::open(&file).unwrap())
            .output()
            .unwrap();
        assert!(list.status.success(), "{list:?}");
        let list = String::from_utf8(list.stdout).unwrap();
        let copies = list.lines().filter(|l| l.contains(held.trim())).count();
        assert!(copies < 2, "{list}");
    }
    assert_eq!(packs, 2);
    git(&bare, &["fsck", "--strict"]);
    assert_eq!(git(&bare, &["rev-parse", "review"]).trim(), result);
    let shown = git(&bare, &["show", &format!("review:{FILE}")]);
    assert_eq!(shown.trim(), text(1).trim());
}

#[test]
#[ignore = "requires host Git"]
fn commits_a_closed_pr_leaves_are_reviewed() {
    let pile = Pile::new("candidate");
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/lower.rs", "lower\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    // Its first candidate holds both commits, on the same main.
    pile.prepare();
    pile.send(LOWER);
    pile.prepare();
    f.run(&["review-request", "repo", UPPER]);
    let (upper, _) = offered(&pile, "one").unwrap();
    answers(&pile, "one", &upper, "approve");
    assert!(reviewed(&pile, UPPER));
    stands(&pile, UPPER);
    f.run(&["update-refs", "repo", LOWER, &pile.tip(LOWER), "-"]);
    pile.prepare();
    assert_eq!(pile.under(UPPER), pile.main());
    // It was the first to be pushed with both, so only the review is anew.
    assert!(!pile.page(UPPER).contains("which did not land."));
    assert!(!reviewed(&pile, UPPER));
    let pin = pin_on(f, UPPER);
    schedule::latest_on(f, UPPER, &pin).pass_on(f, UPPER, &pin, 0);
    let main = pile.main();
    f.run(LAND);
    assert_eq!(pile.main(), main);
    // Another is asked for by itself, of all of it.
    let (again, prompt) = offered(&pile, "one").unwrap();
    assert!(!prompt.contains("other pull requests"), "{prompt}");
    answers(&pile, "one", &again, "approve");
    f.run(LAND);
    assert_ne!(pile.main(), main);
}

#[test]
#[ignore = "requires host Git"]
fn the_owner_sends_an_upper_pr_back_by_itself() {
    let pile = Pile::two("branch");
    pile.prepare();
    let changes = form(&pile.page(UPPER), "changes");
    done(&pile.f, &changes);
    pile.prepare();
    let said = [LOWER, UPPER].map(|t| pile.said(t));
    assert_eq!(said, ["pending", "changes"]);
}

/// Whether the store takes something said of a candidate on these, whatever
/// the program read before.
fn guarded(pile: &Pile, tickets: &[[u8; 32]]) -> bool {
    use td_db_client::wire::Arg;
    use td_db_types::Value::Bytes;
    let ids: Vec<_> = tickets.iter().map(|t| Bytes(t)).collect();
    let ask = |epoch: &[u8; 16]| {
        let args = [
            Arg::Array(&ids),
            Arg::Value(*ids.last().unwrap()),
            Arg::Value(Bytes(epoch)),
        ];
        let calls: &[(&str, &[_])] = &[("guard_stack", &args)];
        pile.f.db.abort_args(support::SCHEMA, calls)
    };
    let (ready, why) = ask(&[0; 16]);
    assert!(why.is_some(), "another store");
    ask(&ready.store_epoch).1.is_none()
}

#[test]
#[ignore = "requires host Git"]
fn the_store_answers_for_every_pr_below() {
    type Change<'a> = (&'a str, &'a dyn Fn(&Pile));
    let changes: &[Change<'_>] = &[
        ("nothing", &|_| ()),
        ("the lowest is amended", &|p| {
            p.amend(LOWER, "a/lower.rs", "again\n");
        }),
        ("the middle one is amended", &|p| {
            p.amend(UPPER, "a/upper.rs", "again\n");
        }),
        ("the lowest is sent back", &|p| {
            let pin = pin_on(&p.f, LOWER);
            p.f.run(&["mark-review", "repo", LOWER, &pin, "0", "changes"]);
        }),
        ("the middle one is closed", &|p| {
            p.f.run(&["update-refs", "repo", UPPER, &p.tip(UPPER), "-"]);
        }),
        ("main moves", &|p| {
            p.start(OTHER, &p.base);
            p.push(OTHER, "b/other.rs", "other\n");
            p.prepare();
            let stack = [TOP, UPPER, LOWER].map(|t| p.ticket(t));
            p.land(OTHER);
            assert_eq!(stack, [TOP, UPPER, LOWER].map(|t| p.ticket(t)));
        }),
        ("main's policy changes", &|p| {
            let policy = p.f.run(&["main-policy", "repo"]);
            let version = policy.split(' ').next().unwrap();
            let main = p.main();
            p.f.run(&["protect-main", "repo", &main, version, "split", SUITE]);
        }),
    ];
    for (what, change) in changes {
        let pile = Pile::two("branch");
        pile.start(TOP, &local(UPPER));
        pile.push(TOP, "a/top.rs", "top\n");
        pile.prepare();
        let all = [TOP, UPPER, LOWER].map(|t| id32(&pile.ticket(t)));
        // By itself, an upper one is not on main.
        assert!(!guarded(&pile, &all[..1]), "{what}");
        change(&pile);
        assert_eq!(guarded(&pile, &all), *what == "nothing", "{what}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_landing_below_while_a_review_is_offered_refuses_it() {
    use td_db_types::Value::{Bytes, Text, Uint};
    let pile = Pile::two("branch");
    let f = &pile.f;
    pile.prepare();
    f.run(&["review-request", "repo", UPPER]);
    let (ticket, before) = (pile.ticket(UPPER), pile.main());
    let asks = [Text("critic"), Uint(1)];
    let (ready, asked) = f.db.txn_as(support::SCHEMA, &[("reviewer_asks", &asks)]);
    assert!(asked);
    // It landed after the offer was read: the same candidate stands, and on
    // another main.
    pile.land(LOWER);
    assert_eq!(
        (pile.ticket(UPPER), pile.under(UPPER)),
        (ticket, pile.main())
    );
    let now = pile.main();
    let ticket = id32(&pile.ticket(UPPER));
    let take = |main: &str| {
        let args = [
            Bytes(&ticket),
            Bytes(&ready.store_epoch),
            Text("critic"),
            Uint(0),
            Uint(0),
            Uint(1),
            Uint(2),
            Text(main),
            Uint(1),
        ];
        f.db.abort_as(support::SCHEMA, &[("take_review", &args)]).1
    };
    assert!(take(&before).is_some());
    assert_eq!(take(&now), None);
}

/// The store holds a candidate that nobody can read.
#[test]
#[ignore = "requires host Git"]
fn a_request_that_cannot_be_served_keeps_back_no_other() {
    use td_db_types::Value::{Bytes, Null, Text, Uint};
    let pile = Pile::new("branch");
    let f = &pile.f;
    for (topic, file) in [(LOWER, "a/lower.rs"), (UPPER, "a/upper.rs")] {
        pile.start(topic, &pile.base);
        pile.push(topic, file, "text\n");
    }
    pile.prepare();
    for topic in [LOWER, UPPER] {
        f.run(&["review-request", "repo", topic]);
    }
    let (main, tip, result) = (pile.main(), pile.tip(LOWER), pile.result(UPPER));
    let pin = pin_on(f, LOWER);
    let revision = pin.split(':').next().unwrap().parse().unwrap();
    let policy = f.run(&["main-policy", "repo"]);
    let policy = policy.split(' ').next().unwrap().parse().unwrap();
    let (ready, _) =
        f.db.txn_as(support::SCHEMA, &[("guard_generation", &[Uint(0)])]);
    let broken = [
        Text(LOWER),
        Uint(revision),
        Text(&tip),
        Uint(1),
        Bytes(&[7; 32]),
        Bytes(&ready.store_epoch),
        Text(&tip),
        Text(&main),
        Text("no commit"),
        Text(&tip),
        Bytes(b"Nobody"),
        Uint(0),
        Uint(policy),
        Bytes(&[7; 32]),
        Text(&main),
        Uint(1),
        Null,
        Null,
    ];
    let why = f.db.abort_as(support::SCHEMA, &[("prepare", &broken)]).1;
    assert_eq!(why, None);
    let (offer, _) = offered(&pile, "one").unwrap();
    let [topic, _, on, made] = offer;
    assert_eq!([topic.as_str(), &on, &made], [UPPER, &main, &result]);
    let mut ask = f.command(&["ssh-reviewer", "repo", "td.git", "two"]);
    ask.env("SSH_ORIGINAL_COMMAND", "review-next td.git 0");
    let out = ask.stdin(std::process::Stdio::null()).output().unwrap();
    assert_eq!((out.status.success(), &*out.stdout), (true, &b"none\n"[..]));
    let log = String::from_utf8(out.stderr).unwrap();
    let says = format!("td-forge: review of push {revision} passed over: ");
    assert_eq!(log.matches(&says).count(), 1, "{log}");
}

/// The owner approves a PR, and an agent's review allows its candidate.
fn allowed(pile: &Pile, topic: &str) {
    stands(pile, topic);
    let (tip, under) = (pile.tip(topic), pile.under(topic));
    let line = format!("review td.git {topic} {tip} {under} approve m high");
    assert!(opinion::posted(&pile.f, "critic", &line, ""), "{line}");
}

/// Prepare the PRs, and have them approved and reviewed in this order.
fn approved(pile: &Pile, topics: &[&str]) {
    pile.prepare();
    topics.iter().for_each(|t| allowed(pile, t));
    pile.f.run(LAND);
}

/// The branch a job names, the last of its group.
fn named(job: &[String]) -> Option<&str> {
    job.get(group::BRANCH).map(String::as_str)
}

#[test]
#[ignore = "requires host Git"]
fn one_check_covers_a_stack_that_lands_from_its_bottom() {
    for scope in ["branch", "split", "candidate"] {
        let pile = Pile::new(scope);
        pile.start(OTHER, &pile.base);
        pile.push(OTHER, "a/other.rs", "other\n");
        let mut below = pile.base.clone();
        for (topic, file) in [
            (LOWER, "a/lower.rs"),
            (UPPER, "a/upper.rs"),
            (TOP, "a/top.rs"),
        ] {
            pile.start(topic, &below);
            pile.push(topic, file, "text\n");
            below = local(topic);
        }
        let all = [OTHER, LOWER, UPPER, TOP];
        approved(&pile, &[TOP, UPPER, OTHER, LOWER]);
        let page = visible(&view(&pile.f, ""));
        assert!(page.contains("Lands after work/lower"), "{page}");
        let job = pile.check("pass");
        assert_eq!(named(&job), Some(TOP));
        assert!(pile.check("pass").is_empty());
        assert_eq!(pile.line.land(), all);
        // Main went through the very trees that were checked.
        let trees = pile.trees();
        assert_eq!(trees.len(), 4);
        assert!(job.contains(trees.last().unwrap()), "{job:?} {trees:?}");
        assert!(pile.check("pass").is_empty());
    }
}

#[test]
#[ignore = "requires host Git"]
fn only_a_page_that_can_land_its_pr_warns_of_the_open_group() {
    let pile = Pile::two("branch");
    for topic in [OTHER, TOP] {
        pile.start(topic, &pile.base);
        pile.push(topic, &format!("b/{}.rs", topic.len()), "text\n");
    }
    approved(&pile, &[OTHER, TOP]);
    let job = pile.line.start();
    assert_eq!(named(&job), Some(TOP));
    let warns = |topic: &str| {
        let page = visible(&pile.page(topic));
        page.contains("Landing this one starts that check over.")
    };
    assert_eq!((warns(LOWER), warns(UPPER)), (true, false));
}

#[test]
#[ignore = "requires host Git"]
fn a_stack_stands_in_the_line_from_its_bottom() {
    use line::{act, at, places};
    let pile = Pile::new("branch");
    let f = &pile.f;
    pile.start(OTHER, &pile.base);
    pile.push(OTHER, "a/other.rs", "other\n");
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/lower.rs", "lower\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    approved(&pile, &[OTHER, UPPER]);
    // The one below is not approved, so nothing brings it to main.
    assert_eq!(places(f), at(&[(OTHER, "1"), (UPPER, "-")]));
    allowed(&pile, LOWER);
    assert_eq!(places(f), at(&[(OTHER, "1"), (LOWER, "2"), (UPPER, "3")]));
    // Moved to the front, it brings the one below along.
    act(f, "front-landing", UPPER);
    let first = at(&[(LOWER, "1"), (UPPER, "2"), (OTHER, "3")]);
    assert_eq!(places(f), first);
    let page = visible(&view(f, ""));
    let row = |page: &str, topic: &str| page.find(&format!("work/{topic}")).unwrap();
    assert!(row(&page, "lower") < row(&page, "upper"), "{page}");
    assert!(row(&page, "upper") < row(&page, "other"), "{page}");
    // It leaves the line with the one below, and comes back with it.
    pile.amend(LOWER, "a/lower.rs", "again\n");
    pile.prepare();
    let out = at(&[(LOWER, "-"), (UPPER, "-"), (OTHER, "1")]);
    assert_eq!(places(f), out);
    opinion::review_on(f, LOWER, "approve", "");
    assert_eq!(places(f), first);
    act(f, "hold-landing", LOWER);
    assert_eq!(
        places(f),
        at(&[(LOWER, "held"), (UPPER, "-"), (OTHER, "1")])
    );
    act(f, "release-landing", LOWER);
    act(f, "hold-landing", UPPER);
    // On hold it lends its place to nobody.
    assert_eq!(
        places(f),
        at(&[(UPPER, "held"), (OTHER, "1"), (LOWER, "2")])
    );
    let page = visible(&view(f, ""));
    assert!(row(&page, "other") < row(&page, "lower"), "{page}");
    act(f, "release-landing", UPPER);
    assert_eq!(places(f), first);
}

#[test]
#[ignore = "requires host Git"]
fn one_left_out_of_a_group_takes_those_on_top_of_it_along() {
    let pile = Pile::new("branch");
    pile.start(OTHER, &pile.base);
    pile.push(OTHER, "a/lower.rs", "other\n");
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/lower.rs", "lower\n");
    // This one would go onto main by itself.
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.start(TOP, &pile.base);
    pile.push(TOP, "a/top.rs", "top\n");
    approved(&pile, &[OTHER, LOWER, UPPER, TOP]);
    assert_eq!(named(&pile.check("pass")), Some(TOP));
    assert_eq!(pile.line.land(), [OTHER, TOP]);
    assert!(pile.check("pass").is_empty());
    let main = pile.main();
    pile.f
        .reject(&["cat-path", "repo", MAIN, &main, "a/upper.rs"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_failed_pr_keeps_back_those_on_top_of_it() {
    let pile = Pile::two("branch");
    approved(&pile, &[LOWER, UPPER]);
    let nothing = Vec::<String>::new();
    assert_eq!(named(&pile.check("fail")), Some(UPPER));
    assert_eq!(pile.line.land(), nothing);
    // The lower one is the bad one, so nothing is held against the other.
    assert_eq!(named(&pile.check("fail")), Some(LOWER));
    assert_eq!(pile.line.land(), nothing);
    assert!(pile.check("pass").is_empty());
    let out = line::at(&[(LOWER, "-"), (UPPER, "-")]);
    assert_eq!(line::places(&pile.f), out);
    pile.amend(LOWER, "a/lower.rs", "again\n");
    pile.prepare();
    opinion::review_on(&pile.f, LOWER, "approve", "");
    assert_eq!(named(&pile.check("pass")), Some(UPPER));
    assert_eq!(pile.line.land(), [LOWER, UPPER]);
}

/// One of a stack accepted despite its review stands in the line as if that
/// had allowed it, whatever becomes of the one below.
#[test]
#[ignore = "requires host Git"]
fn a_stack_lands_with_one_push_accepted_despite_its_review() {
    for sent in [UPPER, LOWER] {
        let pile = Pile::two("branch");
        approved(&pile, &[LOWER, UPPER]);
        let (tip, under) = (pile.tip(sent), pile.under(sent));
        let line = format!("review td.git {sent} {tip} {under} wait m high");
        assert!(opinion::posted(&pile.f, "critic", &line, "Fix it."));
        // Only what is below it is checked, and nothing on top of it.
        let alone = (sent == UPPER).then_some(LOWER);
        assert_eq!(named(&pile.check("pass")), alone, "{sent}");
        opinion::remarks::accept::accepted(&pile.f, sent);
        if sent == UPPER {
            // The one below is another push now, and this one the same.
            pile.amend(LOWER, "a/lower.rs", "again\n");
            pile.prepare();
            opinion::review_on(&pile.f, LOWER, "approve", "");
        }
        assert_eq!(pile.line.land(), Vec::<String>::new());
        assert_eq!(named(&pile.check("pass")), Some(UPPER), "{sent}");
        assert_eq!(pile.line.land(), [LOWER, UPPER]);
        let log = pile.f.run(&["landing-log", "repo"]);
        for (topic, line) in [LOWER, UPPER].iter().zip(log.lines()) {
            let accepted = line.contains(" accepted");
            assert_eq!(accepted, *topic == sent, "{log}");
        }
    }
}

/// Without the PR below, the upper one has that one's commits too, which the
/// owner never accepted: no place says that they did.
#[test]
#[ignore = "requires host Git"]
fn an_acceptance_counts_nowhere_for_the_commits_of_a_pr_below() {
    let pile = Pile::two("branch");
    let f = &pile.f;
    approved(&pile, &[LOWER, UPPER]);
    let (tip, under) = (pile.tip(UPPER), pile.under(UPPER));
    let line = format!("review td.git {UPPER} {tip} {under} wait m high");
    assert!(opinion::posted(f, "critic", &line, "Fix it."));
    opinion::remarks::accept::accepted(f, UPPER);
    let says = |ask: &str| {
        let mut ssh = f.command(&["ssh", "repo", "td.git", "alpha"]);
        let out = ssh.env("SSH_ORIGINAL_COMMAND", ask).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let reviews = format!("reviews td.git {UPPER}");
    let places = || {
        [
            says(&reviews).contains("The owner accepted this push"),
            says(&reviews).contains(" accepted\n"),
            says("checks td.git").contains("The owner accepted this push"),
            says("approvals td.git").contains("the owner accepted it"),
            says("news td.git work/upper").contains("the owner accepted the push"),
            pile.page(UPPER)
                .contains("<strong>Accepted despite the review</strong>"),
        ]
    };
    assert_eq!(places(), [true; 6]);
    let news = says("news td.git work/upper");
    let mark = news.lines().find_map(|l| l.strip_prefix("mark ")).unwrap();
    f.run(&["update-refs", "repo", LOWER, &pile.tip(LOWER), "-"]);
    pile.prepare();
    assert_eq!(pile.own(UPPER).len(), 2);
    assert_eq!(places(), [false; 6]);
    assert!(says(&reviews).contains(" accepted-before\n"));
    let page = pile.page(UPPER);
    assert!(
        page.contains("despite the review, as it was then"),
        "{page}"
    );
    // Who was told to push nothing hears that this is over, once.
    let again = says(&format!("news td.git since={mark} work/upper"));
    let back = "work/upper: the push is no longer accepted despite its review: push the fix\n";
    assert!(again.contains(back), "{again}");
    let mark = again.lines().find_map(|l| l.strip_prefix("mark ")).unwrap();
    let again = says(&format!("news td.git since={mark} work/upper"));
    assert!(!again.contains("no longer accepted"), "{again}");
    assert_eq!(pile.line.land(), Vec::<String>::new());
    // The owner accepts it as it is now.
    opinion::remarks::accept::accepted(f, UPPER);
    assert_eq!(places(), [true; 6]);
}

/// The PRs of a stack stay in order: one goes into a half only with those
/// below it, and those on top of the bad one wait for it.
#[test]
#[ignore = "requires host Git"]
fn a_stack_is_halved_from_below() {
    const PEAK: &str = "refs/heads/work/a-peak";
    let pile = Pile::two("branch");
    for (topic, on) in [(TOP, UPPER), (PEAK, TOP)] {
        pile.start(topic, &local(on));
        pile.push(topic, &topic.replace("refs/heads/work", "a"), "new\n");
    }
    approved(&pile, &[LOWER, UPPER, TOP, PEAK]);
    let nothing = Vec::<String>::new();
    assert_eq!(named(&pile.check("fail")), Some(PEAK));
    assert_eq!(pile.line.land(), nothing);
    assert_eq!(named(&pile.check("pass")), Some(UPPER));
    assert_eq!(pile.line.land(), [LOWER, UPPER]);
    assert_eq!(named(&pile.check("fail")), Some(TOP));
    assert_eq!(pile.line.land(), nothing);
    assert!(pile.check("pass").is_empty());
}

#[test]
#[ignore = "requires host Git"]
fn a_group_ends_when_its_next_pr_comes_to_sit_on_another() {
    for passed in [true, false] {
        let pile = Pile::new("branch");
        pile.start(UPPER, &pile.base);
        pile.commit(UPPER, "a/lower.rs", "lower\n");
        pile.push(UPPER, "a/upper.rs", "upper\n");
        pile.start(OTHER, &pile.base);
        pile.push(OTHER, "b/other.rs", "other\n");
        approved(&pile, &[UPPER, OTHER]);
        if passed {
            assert_eq!(named(&pile.check("pass")), Some(OTHER));
        }
        // Another agent splits its first commit off.
        pile.start(LOWER, &format!("{}~1", local(UPPER)));
        pile.send(LOWER);
        pile.prepare();
        assert_eq!(told(&pile, UPPER), ["stacked", LOWER]);
        // Its review counts for what is left of it: only its place is new.
        let (tip, under) = (pile.tip(UPPER), pile.under(UPPER));
        let line = format!("review td.git {UPPER} {tip} {under} approve m high");
        opinion::posted(&pile.f, "critic", &line, "");
        assert_eq!(pile.line.land(), Vec::<String>::new());
        // The rest does not wait for that.
        assert_eq!(named(&pile.check("pass")), Some(OTHER));
        assert_eq!(pile.line.land(), [OTHER]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_passed_group_lands_nothing_on_a_pr_that_is_gone() {
    for why in ["withdrawn", "amended", "changes", "closed", "held"] {
        let pile = Pile::two("branch");
        let f = &pile.f;
        approved(&pile, &[LOWER, UPPER]);
        assert_eq!(named(&pile.check("pass")), Some(UPPER));
        match why {
            "withdrawn" => line::act(f, "cancel-landing", LOWER),
            "held" => line::act(f, "hold-landing", LOWER),
            "amended" => {
                pile.amend(LOWER, "a/lower.rs", "again\n");
            }
            "closed" => {
                f.run(&["update-refs", "repo", LOWER, &pile.tip(LOWER), "-"]);
            }
            _ => {
                f.run(&["mark-review", "repo", LOWER, &pin_on(f, LOWER), "0", why]);
            }
        }
        assert_eq!(pile.line.land(), Vec::<String>::new(), "{why}");
        assert_eq!(pile.main(), pile.base, "{why}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_group_takes_a_pr_only_after_the_one_below_it() {
    use td_db_types::Value::{Bytes, Text, Uint};
    let pile = Pile::two("branch");
    let f = &pile.f;
    pile.start(OTHER, &pile.base);
    pile.push(OTHER, "a/other.rs", "other\n");
    approved(&pile, &[LOWER, UPPER, OTHER]);
    let list = f.run(&["standing-approvals", "repo"]);
    let [lower, upper, other] = [LOWER, UPPER, OTHER].map(|topic| {
        let line = list.lines().find(|l| l.contains(topic)).unwrap();
        let consent = line.split(' ').next().unwrap();
        (id32(&pile.ticket(topic)), id32(consent))
    });
    let policy = f.run(&["main-policy", "repo"]);
    let policy = policy.split(' ').next().unwrap().parse().unwrap();
    let (key, main) = ([7; 32], pile.main());
    // Without it, in a place before it, or after another one only; then right.
    let orders: [&[(u64, _)]; 5] = [
        &[(1, &upper)],
        &[(1, &upper), (2, &lower)],
        &[(2, &lower), (1, &upper)],
        &[(1, &other), (2, &upper)],
        &[(1, &lower), (2, &upper)],
    ];
    for (at, members) in orders.into_iter().enumerate() {
        let open = [
            Bytes(&key),
            Uint(1),
            Uint(policy),
            Text(&main),
            Uint(2),
            Uint(1),
        ];
        let joins: Vec<_> = members
            .iter()
            .map(|(at, (ticket, consent))| {
                let (ticket, consent) = (Bytes(ticket), Bytes(consent));
                [Bytes(&key), Uint(*at), ticket, consent, Text(&main)]
            })
            .collect();
        let mut calls: Vec<(&str, &[_])> = vec![("open_group", &open)];
        calls.extend(joins.iter().map(|join| ("join_group", join.as_slice())));
        let why = f.db.abort_as(support::SCHEMA, &calls).1;
        assert_eq!(why.is_none(), at == 4, "{at}: {why:?}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn the_store_checks_a_pr_on_another_only_after_it() {
    use td_db_types::Value::{Bytes, Text, Uint};
    for ended in [false, true] {
        let pile = Pile::two("branch");
        let f = &pile.f;
        approved(&pile, &[LOWER, UPPER]);
        let list = f.run(&["standing-approvals", "repo"]);
        let [lower, upper] = [LOWER, UPPER].map(|topic| {
            let line = list.lines().find(|l| l.contains(topic)).unwrap();
            let consent = line.split(' ').next().unwrap();
            (id32(&pile.ticket(topic)), id32(consent))
        });
        let main = pile.main();
        let (epoch, _) =
            f.db.txn_as(support::SCHEMA, &[("guard_generation", &[Uint(0)])]);
        let (suite, zero) = (id32(SUITE), [0; 32]);
        let claimed = |ticket: &[u8; 32], ids: [&[u8; 32]; 3], state: &str| {
            let [context, prior, standing] = ids;
            let args = [
                Bytes(&[9; 32]),
                Bytes(ticket),
                Bytes(&epoch.store_epoch),
                Bytes(&suite),
                Text("full"),
                Bytes(context),
                Uint(0),
                Bytes(&zero),
                Uint(u64::from(state == "fail")),
                Bytes(prior),
                Text(state),
                Bytes(standing),
            ];
            let calls: &[(&str, &[_])] = &[("claim_check", &args)];
            f.db.abort_as(support::SCHEMA, calls).1.is_none()
        };
        let alone = |topic: &str, ticket: &[u8; 32]| {
            let context = schedule::latest_on(f, topic, &pin_on(f, topic)).context;
            claimed(ticket, [&id32(&context), &zero, &zero], "unchecked")
        };
        // Nor does it get a check of its own.
        assert!(!alone(UPPER, &upper.0));
        // Nor another one of a group that ended.
        let job = pile.check("fail");
        assert_eq!(named(&job), Some(UPPER));
        let list = f.run(&["standing-approvals", "repo"]);
        let key = id32(list.lines().nth(1).unwrap().split(' ').nth(7).unwrap());
        let prior = id32(job.first().unwrap());
        if ended {
            f.run(LAND);
        }
        // Nor does one that ended take another.
        let late = [
            Bytes(&key),
            Uint(3),
            Bytes(&upper.0),
            Bytes(&upper.1),
            Text(&main),
        ];
        let calls: &[(&str, &[_])] = &[("join_group", &late)];
        let why = f.db.abort_as(support::SCHEMA, calls).1;
        assert_eq!(why.is_some(), ended, "{why:?}");
        let again = claimed(&upper.0, [&key, &prior, &upper.1], "fail");
        assert_eq!(again, !ended);
        assert!(!alone(UPPER, &upper.0));
        assert!(!ended || alone(LOWER, &lower.0));
    }
}

#[test]
#[ignore = "requires host Git"]
fn prs_with_checks_of_their_own_land_in_the_line_s_order() {
    let pile = Pile::new("candidate");
    let f = &pile.f;
    pile.start(OTHER, &pile.base);
    pile.push(OTHER, "a/other.rs", "other\n");
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/lower.rs", "lower\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    approved(&pile, &[OTHER, LOWER, UPPER]);
    line::act(f, "front-landing", UPPER);
    for topic in [OTHER, LOWER] {
        let pin = pin_on(f, topic);
        schedule::latest_on(f, topic, &pin).pass_on(f, topic, &pin, 0);
    }
    // The one below goes with the one that was moved to the front.
    assert_eq!(pile.line.land(), [LOWER]);
}

/// A `wait` is about the commits of its own push: the PR on top is checked
/// as soon as those are not under it any more, or are on main.
#[test]
#[ignore = "requires host Git"]
fn a_pr_sent_back_holds_up_the_one_on_top_only_while_it_is_there() {
    for end in ["landed", "amended", "closed"] {
        let pile = Pile::two("branch");
        approved(&pile, &[LOWER, UPPER]);
        opinion::review_on(&pile.f, LOWER, "wait", "Fix it.");
        assert!(pile.check("pass").is_empty(), "{end}");
        match end {
            // The owner thinks otherwise.
            "landed" => pile.land(LOWER),
            "amended" => {
                pile.amend(LOWER, "a/lower.rs", "again\n");
                pile.prepare();
                opinion::review_on(&pile.f, LOWER, "approve", "");
            }
            _ => {
                let tip = pile.tip(LOWER);
                pile.f.run(&["update-refs", "repo", LOWER, &tip, "-"]);
            }
        }
        pile.prepare();
        if end == "closed" {
            // The commits are its own now, so it lands once the owner has
            // looked at them.
            opinion::review_on(&pile.f, UPPER, "approve", "");
            assert_eq!(named(&pile.check("pass")), Some(UPPER));
            assert!(pile.line.land().is_empty());
            moves::release(&pile, UPPER);
            assert_eq!(pile.line.land(), [UPPER]);
            continue;
        }
        // An amended one may have a check of its own first.
        let mut last = None;
        while let Some(topic) = named(&pile.check("pass")) {
            last = Some(topic.to_owned());
            pile.line.land();
        }
        assert_eq!(last.as_deref(), Some(UPPER), "{end}");
    }
}

/// Those above a PR share its check, so it is not checked by itself.
#[test]
#[ignore = "requires host Git"]
fn a_stack_counts_as_checked_together() {
    let pile = Pile::two("branch");
    approved(&pile, &[LOWER, UPPER]);
    let ticket = pile.row(LOWER).get(1).cloned().unwrap();
    let html = view(&pile.f, &format!("pr={ticket}"));
    let with = "it is next. Checked together with up to 1 other approved PR.";
    assert!(html.contains(with), "{html}");
}

/// `review` is the PLACE of one that a review alone keeps out of the line.
#[test]
#[ignore = "requires host Git"]
fn the_place_of_one_on_a_pr_outside_the_line_is_out() {
    let pile = Pile::two("branch");
    pile.prepare();
    stands(&pile, UPPER);
    pile.f.run(&[
        "set-agent",
        "repo",
        "beta",
        "0",
        "refs/heads/",
        "trusted-sha1",
    ]);
    let place = || {
        let mut ask = pile.f.command(&["ssh", "repo", "td.git", "beta"]);
        let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
        let said = String::from_utf8(out.unwrap().stdout).unwrap();
        let line = said.lines().find(|l| l.starts_with(UPPER)).unwrap();
        line.split(' ').nth(7).unwrap().to_owned()
    };
    assert_eq!(place(), "out");
    allowed(&pile, LOWER);
    assert_eq!(place(), "review");
}

/// Selected commits that main has overtaken are prepared again by the forge.
#[test]
#[ignore = "requires host Git"]
fn a_stale_part_is_said_to_be_prepared() {
    let pile = Pile::new("branch");
    for (topic, file) in [(LOWER, "a/lower.rs"), (OTHER, "a/other.rs")] {
        pile.start(topic, &pile.base);
        pile.push(topic, file, "one\n");
    }
    let first = pile.tip(LOWER);
    pile.push(LOWER, "a/more.rs", "two\n");
    pile.prepare();
    pile.select(LOWER, &first);
    pile.f.run(&[
        "set-agent",
        "repo",
        "beta",
        "0",
        "refs/heads/",
        "trusted-sha1",
    ]);
    let ticket = pile.row(LOWER).get(1).cloned().unwrap();
    let result = pile.row(LOWER).get(3).cloned().unwrap();
    pile.f.run(&["land-when-ready", "repo", &ticket, &result]);
    let said = || {
        let mut ask = pile.f.command(&["ssh", "repo", "td.git", "beta"]);
        let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
        let said = String::from_utf8(out.unwrap().stdout).unwrap();
        let mut lines = said.lines().skip_while(|l| !l.starts_with(LOWER));
        let own = lines.find_map(|l| l.strip_prefix("    approved: "));
        own.unwrap().to_owned()
    };
    assert_eq!(said(), "The owner lands its first commits by hand");
    let other = pile.row(OTHER);
    let (ticket, result) = (other.get(1).unwrap(), other.get(3).unwrap());
    pile.f
        .run(&["override-checks", "repo", ticket, result, "why"]);
    pile.f.run(&["approve", "repo", ticket, result, "0", "-"]);
    pile.f.run(&["land", "repo", ticket, result]);
    assert_eq!(said(), "Approved to land when ready: being prepared");
}

/// The upper one is on the very main that the lower one left, but not with
/// it any more.
#[test]
#[ignore = "requires host Git"]
fn a_group_whose_lower_pr_landed_is_not_retried() {
    use td_db_types::Value::{Bytes, Text, Uint};
    let pile = Pile::two("branch");
    approved(&pile, &[LOWER, UPPER]);
    let failed = pile.check("fail");
    assert_eq!(named(&failed), Some(UPPER));
    pile.line.land();
    assert_eq!(named(&pile.check("pass")), Some(LOWER));
    assert_eq!(pile.line.land(), [LOWER]);
    let (job, ticket) = (failed.first().unwrap(), failed.get(2).unwrap());
    let upper = schedule::latest_on(&pile.f, UPPER, &pin_on(&pile.f, UPPER));
    assert_eq!(&upper.ticket, ticket);
    pile.f
        .reject(&["retry-check", "repo", SUITE, ticket, job, "fail"]);
    // Nor by a look from before that landing.
    let db = &pile.f.db;
    let (epoch, _) = db.txn_as(support::SCHEMA, &[("guard_generation", &[Uint(0)])]);
    let (job, ticket, suite) = (id32(job), id32(ticket), id32(SUITE));
    let args = [
        Bytes(&job),
        Bytes(&ticket),
        Bytes(&epoch.store_epoch),
        Bytes(&suite),
        Text("fail"),
    ];
    assert!(!db.txn_as(support::SCHEMA, &[("retry_check", &args)]).1);
}

/// A failure of a candidate that has to be prepared again is no news.
#[test]
#[ignore = "requires host Git"]
fn news_of_a_pr_that_waits_for_the_one_below_has_no_old_failure() {
    let pile = Pile::new("branch");
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/lower.rs", "lower\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.start(TOP, &pile.base);
    pile.push(TOP, "a/lower.rs", "other\n");
    pile.prepare();
    assert_eq!(pile.check("fail").get(group::BRANCH).unwrap(), UPPER);
    let news = || {
        let mut ask = f.command(&["ssh", "repo", "td.git", "alpha"]);
        let line = "news td.git work/upper";
        let out = ask.env("SSH_ORIGINAL_COMMAND", line).output().unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    let (_, said) = news();
    assert!(said.contains("work/upper: a check failed"), "{said}");
    // Its first commit becomes a PR of its own, so it waits for that. That
    // conflicts with a moved main, so what failed was on the old one.
    let other = pile.plan(TOP);
    f.run(&["override-checks", "repo", &other.ticket, &other.tip, "why"]);
    f.run(&["approve", "repo", &other.ticket, &other.tip, "0", "-"]);
    pile.send(LOWER);
    f.run(&other.land());
    pile.prepare();
    assert_eq!(news(), (Some(3), String::new()));
}
