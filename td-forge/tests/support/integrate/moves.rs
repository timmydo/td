//! Commits that go from one PR to another, and what that does to approvals.
use super::*;

const BOTH: &[&str] = &["a/lower.rs: lower", "a/upper.rs: upper"];

/// Close a branch as its agent does.
pub(super) fn close(pile: &Pile, topic: &str) {
    let to = format!(":{topic}");
    ssh::git_ssh(&pile.f, &["push", "-q", "host:td.git", &to], true);
}

pub(super) fn mark(pile: &Pile, topic: &str, says: &str) {
    let queue = pile.f.run(&["queue", "repo"]);
    let line = queue.lines().find(|l| l.starts_with(topic)).unwrap();
    let last = line.split(' ').nth(2).unwrap();
    let pin = pin_on(&pile.f, topic);
    pile.f
        .run(&["mark-review", "repo", topic, &pin, last, says]);
}

/// The place in the line of the branch's approval.
pub(super) fn place(pile: &Pile, topic: &str) -> String {
    let all = approvals(pile);
    let mut mine = all.into_iter().filter(|[name, ..]| name == topic);
    let [_, _, place] = mine.next().unwrap();
    place
}

/// The commits that put approvals on hold, and whose they were.
pub(super) fn took(pile: &Pile) -> Vec<String> {
    let list = pile.f.run(&["standing-approvals", "repo"]);
    let took = list.lines().filter_map(|l| l.strip_prefix("took "));
    took.map(str::to_owned).collect()
}

/// Two PRs, the upper one approved and passed, the lower one as `lower` says.
fn approved_upper(lower: impl FnOnce(&Pile)) -> Pile {
    let pile = Pile::two("candidate");
    pile.prepare();
    stands(&pile, UPPER);
    lower(&pile);
    pile
}

/// The upper PR took commits over, by default the lower one's: it waits for
/// the owner, who is told which, and a release lets it land.
fn held_back(pile: &Pile, why: &str, taken: Option<&[(&str, &str)]>) {
    pile.prepare();
    assert_eq!(place(pile, UPPER), "held", "{why}");
    let lower = pile.f.git(&["rev-parse", &format!("{}~1", local(UPPER))]);
    let one = [(lower.as_str(), LOWER)];
    let runs = taken.unwrap_or(&one);
    let named: Vec<_> = runs.iter().map(|(id, of)| format!("{id} {of}")).collect();
    assert_eq!(took(pile), named, "{why}");
    let page = visible(&pile.page(UPPER));
    let row = below::says(pile, UPPER);
    for (id, of) in runs {
        let commit = format!("commit {} of {}", &id[..12], of.replace("refs/heads/", ""));
        assert!(
            page.contains(&format!("It has {commit}, which did not land.")),
            "{why}: {page}"
        );
        let says = format!("You have not approved {commit}");
        assert!(page.contains(&says) && row.contains(&says), "{why}: {row}");
    }
    assert!(row.contains("A release approves that too"), "{row}");
    let main = pile.main();
    passes(pile, UPPER);
    pile.f.run(LAND);
    assert_eq!(pile.main(), main, "{why}");
    // Another push does not release it. On one that went on from this one it
    // would sit again.
    if !why.starts_with("continued") {
        pile.push(UPPER, "a/more.rs", "more\n");
        pile.prepare();
        passes(pile, UPPER);
        pile.f.run(LAND);
        assert_eq!(place(pile, UPPER), "held", "{why}");
    }
    done(&pile.f, &form(&pile.page(UPPER), "release"));
    lands(pile, why);
}

/// The upper PR lands by itself.
fn lands(pile: &Pile, why: &str) {
    let main = pile.main();
    assert!(took(pile).is_empty(), "{why}");
    assert_ne!(place(pile, UPPER), "held", "{why}");
    pile.f.run(LAND);
    assert_ne!(pile.main(), main, "{why}");
}

#[test]
#[ignore = "requires host Git"]
fn commits_of_another_pr_wait_for_the_owner() {
    type Change = fn(&Pile);
    let changes: &[(&str, Change)] = &[
        ("rejected and closed", |p| {
            mark(p, LOWER, "rejected");
            p.prepare();
            close(p, LOWER);
        }),
        ("closed", |p| close(p, LOWER)),
        ("pushed forward to the upper one", |p| {
            mark(p, LOWER, "changes");
            p.start(LOWER, &local(UPPER));
            p.send(LOWER);
        }),
        ("continued from the upper one", |p| {
            p.start(LOWER, &local(UPPER));
            p.push(LOWER, "a/on.rs", "on\n");
        }),
        ("approved and closed", |p| {
            stands(p, LOWER);
            close(p, LOWER);
        }),
        ("approved and replaced by the operator", |p| {
            stands(p, LOWER);
            below::replace(p, LOWER, "b/theirs.rs");
        }),
        ("amended and closed", |p| {
            let old = p.tip(LOWER);
            p.amend(LOWER, "a/lower.rs", "again\n");
            p.prepare();
            assert_eq!(p.own(UPPER), ["a/upper.rs: upper"]);
            close(p, LOWER);
            assert_ne!(p.tip(LOWER), old);
        }),
    ];
    for (why, change) in changes {
        let pile = approved_upper(change);
        pile.prepare();
        assert_eq!(pile.own(UPPER), BOTH, "{why}");
        held_back(&pile, why, None);
    }
}

#[test]
#[ignore = "requires host Git"]
fn what_happens_between_two_passes_hides_no_commit() {
    // The PR above is pushed as well.
    let pile = approved_upper(|p| close(p, LOWER));
    let lower = pile.f.git(&["rev-parse", &format!("{}~1", local(UPPER))]);
    pile.push(UPPER, "a/next.rs", "next\n");
    held_back(&pile, "pushed", Some(&[(&lower, LOWER)]));
    // Two PRs below end.
    let pile = Pile::new("candidate");
    pile.start(OTHER, &pile.base);
    let bottom = pile.push(OTHER, "a/bottom.rs", "bottom\n");
    pile.start(LOWER, &local(OTHER));
    let lower = pile.push(LOWER, "a/lower.rs", "lower\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    stands(&pile, UPPER);
    close(&pile, OTHER);
    close(&pile, LOWER);
    held_back(&pile, "two", Some(&[(&lower, LOWER), (&bottom, OTHER)]));
    // The one below was pushed and replaced before the forge looked at it.
    let pile = Pile::new("candidate");
    pile.start(UPPER, &pile.base);
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    stands(&pile, UPPER);
    pile.start(LOWER, &local(UPPER));
    pile.commit(LOWER, "a/one.rs", "one\n");
    let two = pile.push(LOWER, "a/two.rs", "two\n");
    let one = pile.f.git(&["rev-parse", &format!("{two}~1")]);
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/new.rs", "new\n");
    pile.start(UPPER, &one);
    pile.send(UPPER);
    held_back(&pile, "replaced", Some(&[(&one, LOWER)]));
}

#[test]
#[ignore = "requires host Git"]
fn a_prs_own_commits_never_wait() {
    type Change = fn(&Pile);
    let changes: &[(&str, Change)] = &[
        ("a twin came and went", |p| {
            p.start(LOWER, &local(UPPER));
            p.send(LOWER);
            p.prepare();
            close(p, LOWER);
        }),
        ("its first commit was split off, and closed", |p| {
            p.start(LOWER, &format!("{}~1", local(UPPER)));
            p.send(LOWER);
            p.prepare();
            assert_eq!(p.own(UPPER), ["a/upper.rs: upper"]);
            close(p, LOWER);
        }),
        ("the operator closed the split", |p| {
            p.start(LOWER, &format!("{}~1", local(UPPER)));
            let tip = p.send(LOWER);
            p.f.run(&["update-refs", "repo", LOWER, &tip, "-"]);
        }),
    ];
    for (why, change) in changes {
        let pile = Pile::new("candidate");
        pile.start(UPPER, &pile.base);
        pile.commit(UPPER, "a/lower.rs", "lower\n");
        pile.push(UPPER, "a/upper.rs", "upper\n");
        pile.prepare();
        stands(&pile, UPPER);
        change(&pile);
        pile.prepare();
        assert_eq!(pile.own(UPPER), BOTH, "{why}");
        passes(&pile, UPPER);
        lands(&pile, why);
    }
    // Its author made another PR's work new commits of this one.
    let pile = approved_upper(|p| close(p, LOWER));
    pile.start(UPPER, &pile.base);
    pile.commit(UPPER, "a/lower.rs", "lower\n");
    let ids = ["commit", "-q", "--amend", "-m", "a/lower.rs: mine"];
    pile.f.git(&["checkout", "-q", &local(UPPER)]);
    pile.f.git(&ids);
    pile.f.git(&["checkout", "-q", "work"]);
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    passes(&pile, UPPER);
    lands(&pile, "rebased");
}

#[test]
#[ignore = "requires host Git"]
fn an_approval_covers_what_its_page_showed() {
    let pile = Pile::two("candidate");
    pile.prepare();
    let old = [pile.ticket(UPPER), pile.result(UPPER)];
    pile.push(UPPER, "a/next.rs", "next\n");
    pile.prepare();
    close(&pile, LOWER);
    pile.prepare();
    // The page of an older push, from before the PR below was closed.
    pile.f.run(&["land-when-ready", "repo", &old[0], &old[1]]);
    assert_eq!(place(&pile, UPPER), "held");
    let id = approval(&pile);
    let release = |words: &[&str]| {
        pile.f
            .run(&[&["release-landing", "repo", &id], words].concat())
    };
    // Without a candidate only a hold of the owner's would end.
    pile.f.reject(&["release-landing", "repo", &id]);
    // That one shows nothing new.
    pile.f.reject(&["release-landing", "repo", &id, &old[0]]);
    pile.f.run(&["hold-landing", "repo", &id]);
    release(&[]);
    assert_eq!(place(&pile, UPPER), "held");
    release(&[&pile.ticket(UPPER)]);
    assert_ne!(place(&pile, UPPER), "held");
    pile.f
        .reject(&["release-landing", "repo", &id, &pile.ticket(UPPER)]);
    // An approval on the page that shows them needs no release.
    line::act(&pile.f, "cancel-landing", UPPER);
    stands(&pile, UPPER);
    passes(&pile, UPPER);
    lands(&pile, "approved");
}

/// The only active approval.
fn approval(pile: &Pile) -> String {
    let list = pile.f.run(&["standing-approvals", "repo"]);
    let line = list.lines().nth(1).unwrap();
    line.split(' ').next().unwrap().to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_name_used_again_is_another_pr() {
    let pile = Pile::new("candidate");
    pile.start(UPPER, &pile.base);
    let first = pile.push(UPPER, "a/lower.rs", "lower\n");
    pile.prepare();
    close(&pile, UPPER);
    pile.start(UPPER, &pile.base);
    pile.push(UPPER, "a/new.rs", "new\n");
    pile.prepare();
    stands(&pile, UPPER);
    pile.start(UPPER, &first);
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    assert_eq!(took(&pile), [format!("{first} {UPPER}")]);
    let page = visible(&pile.page(UPPER));
    assert!(page.contains("of an earlier PR of this branch"), "{page}");
    done(&pile.f, &form(&pile.page(UPPER), "release"));
    passes(&pile, UPPER);
    lands(&pile, "again");
}

#[test]
#[ignore = "requires host Git"]
fn an_approval_of_too_many_commits_to_compare_covers_that_version() {
    let pile = Pile::new("candidate");
    pile.start(UPPER, &pile.base);
    pile.f.git(&["checkout", "-q", &local(UPPER)]);
    for n in 0..256 {
        pile.f
            .git(&["commit", "-q", "--allow-empty", "-m", &format!("n{n}")]);
    }
    pile.f.git(&["checkout", "-q", "work"]);
    pile.send(UPPER);
    pile.prepare();
    stands(&pile, UPPER);
    assert_ne!(place(&pile, UPPER), "held");
    advance(&pile);
    pile.prepare();
    assert_eq!(place(&pile, UPPER), "held");
    let row = below::says(&pile, UPPER);
    assert!(row.contains("too many commits to compare"), "{row}");
    done(&pile.f, &form(&pile.page(UPPER), "release"));
    passes(&pile, UPPER);
    lands(&pile, "released");
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_opened_again_has_its_commits_back() {
    let pile = Pile::two("candidate");
    pile.prepare();
    close(&pile, LOWER);
    pile.prepare();
    assert!(pile.page(UPPER).contains("class=\"moved\""));
    pile.send(LOWER);
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    assert!(!pile.page(UPPER).contains("class=\"moved\""));
}

#[test]
#[ignore = "requires host Git"]
fn a_circle_of_prs_goes_on_the_one_below_it() {
    let pile = Pile::two("candidate");
    pile.start(TOP, &local(UPPER));
    pile.push(TOP, "a/top.rs", "top\n");
    pile.prepare();
    stands(&pile, TOP);
    pile.start(UPPER, &local(TOP));
    pile.push(UPPER, "a/upper2.rs", "upper\n");
    mark(&pile, LOWER, "changes");
    pile.prepare();
    assert_eq!(told(&pile, TOP), ["stale", LOWER]);
    mark(&pile, LOWER, "pending");
    pile.prepare();
    assert_eq!(pile.under(TOP), pile.result(LOWER));
    assert_eq!(pile.own(TOP), ["a/upper.rs: upper", "a/top.rs: top"]);
    assert_eq!(pile.own(UPPER), ["a/upper2.rs: upper"]);
    assert_eq!(place(&pile, TOP), "held");
}

#[test]
#[ignore = "requires host Git"]
fn what_landed_of_a_pr_that_is_closed_stays_landed() {
    let pile = Pile::new("candidate");
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/one.rs", "one\n");
    let first = pile.tip(LOWER);
    pile.push(LOWER, "a/two.rs", "two\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    // So that what lands has another ID.
    advance(&pile);
    pile.prepare();
    pile.select(LOWER, &first);
    pile.land(LOWER);
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    close(&pile, LOWER);
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/two.rs: two", "a/upper.rs: upper"]);
    pile.land(UPPER);
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_begun_on_a_pr_does_not_get_below_it() {
    // At its present tip, before the one's own next commit.
    let pile = Pile::two("candidate");
    pile.start(OTHER, &local(LOWER));
    pile.send(OTHER);
    pile.push(LOWER, "a/next.rs", "next\n");
    pile.prepare();
    let own = ["a/lower.rs: lower", "a/next.rs: next"];
    assert_eq!(pile.own(LOWER), own);
    assert_eq!(told(&pile, LOWER), ["unchecked", "-"]);
    // At an old one.
    pile.start(TOP, &format!("{}~1", local(LOWER)));
    pile.send(TOP);
    pile.prepare();
    assert_eq!(pile.own(LOWER), own);
    // A commit that was pushed among others only can be split off.
    pile.start("refs/heads/work/split", &pile.base);
    pile.commit("refs/heads/work/split", "a/s1.rs", "one\n");
    let first = pile.tip("refs/heads/work/split");
    pile.push("refs/heads/work/split", "a/s2.rs", "two\n");
    pile.start("refs/heads/work/part", &first);
    pile.send("refs/heads/work/part");
    pile.prepare();
    assert_eq!(pile.own("refs/heads/work/split"), ["a/s2.rs: two"]);
}

#[test]
#[ignore = "requires host Git"]
fn selected_commits_that_another_pr_offers_give_way_to_the_rest() {
    let pile = Pile::new("candidate");
    pile.start(UPPER, &pile.base);
    pile.commit(UPPER, "a/one.rs", "one\n");
    let first = pile.tip(UPPER);
    pile.push(UPPER, "a/two.rs", "two\n");
    pile.start(TOP, &local(UPPER));
    pile.push(TOP, "a/top.rs", "top\n");
    pile.prepare();
    pile.select(UPPER, &first);
    pile.start(LOWER, &first);
    pile.send(LOWER);
    pile.prepare();
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/two.rs: two"]);
    assert_eq!(told(&pile, TOP), ["stacked", UPPER]);
    assert_eq!(pile.own(TOP), ["a/top.rs: top"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_stacked_pr_can_be_fetched_as_a_bundle() {
    let pile = Pile::two("candidate");
    pile.prepare();
    let ticket = pile.ticket(UPPER);
    let mut ask = pile.f.command(&["candidate-bundle", "repo", &ticket]);
    let out = ask.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    fs::write(pile.f.scratch.join("stacked.bundle"), out.stdout).unwrap();
    // All of it is there for a clone that has main alone.
    pile.f.git(&["init", "-q", "--bare", "fresh.git"]);
    let from = pile.f.scratch.join("fresh.git");
    let main = format!("{}:refs/heads/main", pile.main());
    let remote = pile.f.scratch.path().to_str().unwrap().to_owned();
    git_run(&from, &["fetch", "-q", &remote, &main], pile.f.db.run());
    let bundle = pile.f.scratch.join("stacked.bundle");
    let args = ["bundle", "verify", "-q", bundle.to_str().unwrap()];
    git_run(&from, &args, pile.f.db.run());
}

#[test]
#[ignore = "requires host Git"]
fn a_copy_of_a_pr_that_landed_has_nothing_left_to_land() {
    let pile = Pile::new("candidate");
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/lower.rs", "lower\n");
    pile.start(OTHER, &local(LOWER));
    pile.send(OTHER);
    // So that what lands has another ID.
    advance(&pile);
    pile.prepare();
    pile.land(LOWER);
    pile.prepare();
    assert_eq!(pile.state(OTHER), "stale");
    let row = below::says(&pile, OTHER);
    assert!(row.contains("No commits to replay"), "{row}");
    // One on top of the copy lands without the commit.
    pile.start(TOP, &local(OTHER));
    pile.push(TOP, "a/top.rs", "top\n");
    pile.prepare();
    assert_eq!(pile.own(TOP), ["a/top.rs: top"]);
    pile.land(TOP);
}

#[test]
#[ignore = "requires host Git"]
fn commits_that_landed_in_a_longer_pr_do_not_land_again() {
    let pile = Pile::new("candidate");
    pile.start(TOP, &pile.base);
    pile.commit(TOP, "a/one.rs", "one\n");
    let first = pile.tip(TOP);
    pile.push(TOP, "a/two.rs", "two\n");
    // Neither was ever below the long one.
    pile.start(LOWER, &local(TOP));
    pile.push(TOP, "a/three.rs", "three\n");
    pile.send(LOWER);
    pile.start(OTHER, &first);
    pile.push(OTHER, "a/other.rs", "other\n");
    advance(&pile);
    pile.prepare();
    pile.land(TOP);
    pile.prepare();
    let row = below::says(&pile, LOWER);
    assert!(row.contains("No commits to replay"), "{row}");
    assert_eq!(pile.own(OTHER), ["a/other.rs: other"]);
    pile.land(OTHER);
}

#[test]
#[ignore = "requires host Git"]
fn what_a_branch_dropped_is_not_lost_when_the_rest_of_it_lands() {
    let pile = Pile::new("candidate");
    pile.start(LOWER, &pile.base);
    let first = pile.push(LOWER, "a/one.rs", "one\n");
    pile.push(LOWER, "a/two.rs", "two\n");
    pile.prepare();
    pile.start(UPPER, &local(LOWER));
    pile.start(LOWER, &first);
    pile.send(LOWER);
    pile.prepare();
    pile.land(LOWER);
    // Main has the first by its own ID, so this push does not list it.
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/two.rs: two", "a/upper.rs: upper"]);
}

#[test]
#[ignore = "requires host Git"]
fn one_push_of_a_stack_counts_from_its_bottom() {
    // Git may name the branches in any order.
    for [bottom, top] in [[LOWER, UPPER], [UPPER, LOWER]] {
        for turned in [false, true] {
            let pile = Pile::new("candidate");
            pile.start(bottom, &pile.base);
            pile.push(bottom, "a/one.rs", "one\n");
            pile.start(top, &local(bottom));
            pile.push(top, "a/top.rs", "top\n");
            pile.prepare();
            stands(&pile, bottom);
            pile.commit(bottom, "a/two.rs", "two\n");
            pile.start(top, &local(bottom));
            pile.commit(top, "a/top.rs", "again\n");
            let mut refs = [bottom, top].map(|t| format!("{}:{t}", local(t)));
            if turned {
                refs.reverse();
            }
            let args = ["push", "-q", "--force", "host:td.git", &refs[0], &refs[1]];
            ssh::git_ssh(&pile.f, &args, true);
            pile.prepare();
            assert_eq!(took(&pile), Vec::<String>::new(), "{bottom} {turned}");
            assert_eq!(pile.own(bottom), ["a/one.rs: one", "a/two.rs: two"]);
            assert_eq!(pile.own(top), ["a/top.rs: again"]);
            for topic in [bottom, top] {
                assert!(!pile.page(topic).contains("class=\"moved\""), "{topic}");
            }
            assert_ne!(place(&pile, bottom), "held");
        }
    }
}

#[test]
#[ignore = "requires host Git"]
fn what_the_pr_below_holds_as_well_is_not_the_upper_one_s() {
    // It took the upper one's first commit up, among others.
    let pile = Pile::new("candidate");
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/one.rs", "one\n");
    pile.start(UPPER, &local(LOWER));
    pile.commit(UPPER, "a/two.rs", "two\n");
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.start(LOWER, &format!("{}~1", local(UPPER)));
    pile.push(LOWER, "a/lower.rs", "lower\n");
    // So that what it comes to has other IDs.
    advance(&pile);
    pile.prepare();
    assert_eq!(told(&pile, UPPER), ["stacked", LOWER]);
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    pile.land(LOWER);
    pile.prepare();
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    // A copy of a PR is not on top of what that was before.
    let pile = Pile::new("candidate");
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/lower.rs", "lower\n");
    pile.push(LOWER, "a/upper.rs", "upper\n");
    pile.start(OTHER, &local(LOWER));
    pile.send(OTHER);
    advance(&pile);
    pile.prepare();
    assert_eq!(told(&pile, OTHER), ["unchecked", "-"]);
    assert_eq!(pile.own(OTHER), BOTH);
    pile.land(LOWER);
    pile.prepare();
    let row = below::says(&pile, OTHER);
    assert!(row.contains("No commits to replay"), "{row}");
}

#[test]
#[ignore = "requires host Git"]
fn an_amended_pr_below_does_not_leave_its_old_commit_to_the_upper_one() {
    // Both of its commits came in one push, and only the first is left.
    let pile = Pile::new("candidate");
    pile.start(LOWER, &pile.base);
    pile.commit(LOWER, "a/one.rs", "one\n");
    pile.push(LOWER, "a/two.rs", "two\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.start(LOWER, &format!("{}~1", local(LOWER)));
    pile.push(LOWER, "a/two.rs", "second\n");
    advance(&pile);
    pile.prepare();
    assert_eq!(told(&pile, UPPER), ["stacked", LOWER]);
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
}

/// The owner releases a hold on the page of the PR as it is now.
pub(super) fn release(pile: &Pile, topic: &str) {
    let [_, id, _] = line::listed(&pile.f)
        .into_iter()
        .find(|r| r[0] == topic)
        .unwrap();
    pile.f
        .run(&["release-landing", "repo", &id, &pile.ticket(topic)]);
}
