//! The search for what made a group's check fail.
use super::group::{push_on, Line, BRANCH};
use super::second::{Job, NEW, TESTS_Z};
use super::*;
use std::collections::BTreeSet;

fn topic(n: usize) -> String {
    format!("refs/heads/work/t{n}")
}

/// A line some of whose branches are bad: every check with one of those fails.
struct Search {
    line: Line,
    bad: BTreeSet<String>,
    /// The branches of each check so far.
    checks: Vec<Vec<String>>,
    landed: Vec<String>,
}

impl Search {
    fn new(count: usize, bad: &[usize]) -> Self {
        Self::of(world("branch", RULES), count, bad)
    }

    fn of(world: (Fixture, String), count: usize, bad: &[usize]) -> Self {
        let search = Self {
            line: Line::on(world),
            bad: bad.iter().map(|n| topic(*n)).collect(),
            checks: Vec::new(),
            landed: Vec::new(),
        };
        for n in 0..count {
            search.write(&topic(n), "new\n");
        }
        search.line.f.run(PREPARE);
        (0..count).for_each(|n| search.line.approve(&topic(n)));
        search.line.f.run(LAND);
        search
    }

    fn write(&self, topic: &str, text: &str) {
        let f = &self.line.f;
        let file = topic.replace("refs/heads/work/", "a/");
        ssh::git_ssh(f, &["fetch", "host:td.git", MAIN], true);
        push_on(f, &main_id(f), topic, &format!("{file}.rs"), text);
    }

    /// The branches that the check just claimed for `branch` covers.
    fn covered(&self, branch: &str) -> Vec<String> {
        let all = self.line.f.run(&["standing-approvals", "repo"]);
        let together = all.lines().filter(|l| l.contains(" await-group "));
        let names: Vec<_> = together
            .map(|l| l.split(' ').nth(1).unwrap().to_owned())
            .collect();
        match names.is_empty() {
            true => vec![branch.to_owned()],
            false => names,
        }
    }

    /// Start the next check, if one is due.
    fn begin(&mut self) -> Option<Vec<String>> {
        let job = self.line.begin();
        let covered = self.covered(job.get(BRANCH)?);
        self.checks.push(covered);
        Some(job)
    }

    /// It ends as its branches have it, and what may lands.
    fn end(&mut self, job: &[String]) {
        let covered = self.checks.last().unwrap();
        let red = covered.iter().any(|t| self.bad.contains(t));
        self.line.end(job, if red { "fail" } else { "pass" });
        self.land();
    }

    fn land(&mut self) {
        for _ in 0..12 {
            let said = self.line.f.run(LAND);
            self.line.f.run(PREPARE);
            let landed = said.lines().filter_map(|l| l.strip_prefix("landed "));
            let landed: Vec<_> = landed
                .map(|l| l.split(' ').next().unwrap().to_owned())
                .collect();
            assert!(landed.iter().all(|t| !self.bad.contains(t)), "{landed:?}");
            if landed.is_empty() {
                return;
            }
            self.landed.extend(landed);
        }
    }

    fn step(&mut self) -> bool {
        let Some(job) = self.begin() else {
            return false;
        };
        self.end(&job);
        true
    }

    /// Check until nothing is due: every good branch has landed, in the
    /// line's order, and every bad one failed a check of its own.
    fn finish(&mut self, count: usize) {
        for _ in 0..40 {
            if !self.step() {
                break;
            }
        }
        let good = (0..count).map(topic).filter(|t| !self.bad.contains(t));
        assert_eq!(self.landed, good.collect::<Vec<_>>(), "{:?}", self.checks);
        for bad in &self.bad {
            let own = self.checks.iter().filter(|c| **c == [bad.clone()]).count();
            assert_eq!(own, 1, "{bad}: {:?}", self.checks);
            let p = schedule::latest_on(&self.line.f, bad, &pin_on(&self.line.f, bad));
            let status = self.line.f.run(&["candidate-status", "repo", &p.ticket]);
            assert!(status.starts_with("fail "), "{status}");
        }
    }

    fn sizes(&self) -> Vec<usize> {
        self.checks.iter().map(Vec::len).collect()
    }
}

#[test]
#[ignore = "requires host Git"]
fn one_bad_branch_is_found_wherever_it_stands() {
    // Its place, and how many branches each check has.
    for (bad, sizes) in [
        (0, &[8, 4, 2, 1, 7][..]),
        (1, &[8, 4, 2, 1, 1, 6]),
        (2, &[8, 4, 2, 1, 5]),
        (3, &[8, 4, 2, 1, 1, 4]),
        (4, &[8, 4, 2, 1, 3]),
        (5, &[8, 4, 2, 1, 1, 2]),
        (6, &[8, 4, 2, 1, 1]),
        (7, &[8, 4, 2, 1, 1]),
    ] {
        let mut search = Search::new(8, &[bad]);
        search.finish(8);
        assert_eq!(search.sizes(), sizes, "{bad}: {:?}", search.checks);
    }
}

/// Those that fill main's pack series, and those behind them, go together and
/// land over its checkpoint, whatever happens to the packs or the forge.
#[test]
#[ignore = "requires host Git"]
fn a_group_goes_past_the_end_of_mains_pack_series() {
    for (increments, all) in [
        (62, &["nothing"][..]),
        (63, &["nothing", "repack"]),
        (64, &["nothing", "restart", "repack", "second run"]),
    ] {
        for &between in all {
            let what = format!("{increments}, {between}");
            let world = world_after("candidate", RULES, increments);
            world.0.run(&["set-builder", "repo", "z", "0", "1", "1"]);
            let mut search = Search::of(world, 3, &[]);
            let mut job = Job::take(&search.line.f, NEW);
            search.checks.push(search.covered(job.field(BRANCH)));
            assert_eq!(search.sizes(), [3], "{what}");
            if between == "second run" {
                job.say(&[(TESTS_Z, "fail")], "");
                search.land();
                job = Job::take(&search.line.f, NEW);
                assert_eq!(job.first()[0], "1", "{what}");
            }
            job.say(&[(TESTS_Z, "pass")], "");
            match between {
                "restart" => search.line.f.db.restart(),
                "repack" => drop(search.line.f.run(&["repack-main", "repo"])),
                _ => {}
            }
            search.land();
            assert_eq!(search.landed, [0, 1, 2].map(topic), "{what}");
            assert!(Job::within(&search.line.f, NEW, 2).is_none(), "{what}");
            let f = &search.line.f;
            f.run(&["fsck", "repo", MAIN, &main_id(f)]);
        }
    }
}

/// `TD_FORGE_PAIRS=8` takes every pair of eight, else those of four.
#[test]
#[ignore = "requires host Git"]
fn two_bad_branches_are_found_wherever_they_stand() {
    let of = std::env::var("TD_FORGE_PAIRS").ok();
    let of: usize = of.map_or(4, |n| n.parse().unwrap());
    let mut most = 0;
    for first in 0..of {
        for second in first + 1..of {
            let mut search = Search::new(of, &[first, second]);
            search.finish(of);
            most = most.max(search.checks.len());
            eprintln!("{first} and {second} of {of}: {:?}", search.sizes());
        }
    }
    // The group's, and never more for each bad one than halving takes.
    let halves = usize::try_from(of.ilog2()).unwrap();
    assert!(most <= 1 + 2 * (2 * halves + 1), "{most}");
}

/// The branches of the search between two checks, by what happened there.
#[test]
#[ignore = "requires host Git"]
fn the_search_goes_on_whatever_happens_between_two_checks() {
    // A restart before every look.
    let mut search = Search::new(4, &[1]);
    while let Some(job) = {
        search.line.f.db.restart();
        search.begin()
    } {
        search.line.f.db.restart();
        search.end(&job);
    }
    assert_eq!(search.sizes(), [4, 2, 1, 1, 2]);

    // Two that are approved meanwhile wait behind it.
    let mut search = Search::new(6, &[4]);
    search.step();
    for n in [6, 7] {
        search.write(&topic(n), "new\n");
        search.line.f.run(PREPARE);
        search.line.approve(&topic(n));
    }
    search.line.f.run(LAND);
    search.finish(8);
    assert_eq!(search.sizes(), [6, 3, 1, 1, 3], "{:?}", search.checks);

    // One that is pushed again, or on hold, leaves it, and the others go
    // together again before they are halved.
    for hold in [false, true] {
        let mut search = Search::new(6, &[4]);
        search.step();
        let job = search.begin().unwrap();
        assert_eq!(search.checks.last().unwrap().len(), 3);
        if hold {
            line::act(&search.line.f, "hold-landing", &topic(1));
        } else {
            search.write(&topic(1), "again\n");
            search.line.f.run(PREPARE);
        }
        search.line.f.run(LAND);
        search.line.f.reject(&[
            "complete-check",
            "repo",
            job.first().unwrap(),
            "pass",
            EVIDENCE,
        ]);
        let rest = [0, 2, 3, 4, 5].map(topic);
        let job = search.begin().unwrap();
        assert_eq!(search.checks.last().unwrap(), &rest);
        search.end(&job);
        let job = search.begin().unwrap();
        assert_eq!(search.checks.last().unwrap(), &[topic(0), topic(2)]);
        search.end(&job);
        if hold {
            line::act(&search.line.f, "release-landing", &topic(1));
        } else {
            opinion::review_on(&search.line.f, &topic(1), "approve", "");
        }
        while search.step() {}
        let landed: BTreeSet<_> = search.landed.iter().cloned().collect();
        let good: BTreeSet<_> = (0..6).filter(|n| *n != 4).map(topic).collect();
        assert_eq!(landed, good, "{:?}", search.checks);
    }

    // The bad one is mended while others are checked.
    let mut search = Search::new(4, &[3]);
    search.step();
    let job = search.begin().unwrap();
    search.write(&topic(3), "mended\n");
    search.bad.clear();
    search.end(&job);
    search.line.f.run(PREPARE);
    opinion::review_on(&search.line.f, &topic(3), "approve", "");
    search.finish(4);
    assert_eq!(search.sizes(), [4, 2, 1, 1], "{:?}", search.checks);
}

/// Once the bad one has left, all others land by the next check.
#[test]
#[ignore = "requires host Git"]
fn those_that_a_bad_one_leaves_land_together() {
    for how in ["push", "hold", "wait", "cancel"] {
        let mut search = Search::new(6, &[4]);
        search.step();
        let f = &search.line.f;
        match how {
            "push" => {
                search.write(&topic(4), "mended\n");
                f.run(PREPARE);
            }
            "hold" => line::act(f, "hold-landing", &topic(4)),
            "wait" => opinion::review_on(f, &topic(4), "wait", "No."),
            _ => line::act(f, "cancel-landing", &topic(4)),
        }
        f.run(LAND);
        assert!(search.step(), "{how}");
        assert_eq!(search.sizes(), [6, 5], "{how}: {:?}", search.checks);
        assert_eq!(search.landed, [0, 1, 2, 3, 5].map(topic), "{how}");
    }
}

/// It has left also where it was mended and landed before the next check.
#[test]
#[ignore = "requires host Git"]
fn those_that_a_bad_one_left_go_together_after_it_landed() {
    let mut search = Search::new(6, &[4]);
    search.step();
    search.write(&topic(4), "mended\n");
    search.bad.clear();
    let f = &search.line.f;
    f.run(PREPARE);
    opinion::review_on(f, &topic(4), "approve", "");
    line::act(f, "front-landing", &topic(4));
    f.run(LAND);
    search.step();
    assert_eq!(search.landed, [topic(4)]);
    search.step();
    assert_eq!(search.sizes(), [6, 1, 5], "{:?}", search.checks);
    assert_eq!(search.landed, [4, 0, 1, 2, 3, 5].map(topic));
}

/// Two failed groups that stand next to each other, from both of which one
/// leaves or from one only, are never checked together, also with one PR
/// between them that is in neither. Each is told so.
#[test]
#[ignore = "requires host Git"]
fn two_failed_groups_side_by_side_stay_apart() {
    // The three from t3 on stand before the three from t0 on, and t1 and t4
    // are bad. Those that are pushed again, and the checks after that.
    for (leave, between, then) in [
        (&[1, 4][..], false, &[&[3, 5][..], &[0, 2]][..]),
        (&[1, 4], true, &[&[3, 5], &[6], &[0, 2]]),
        (&[4], false, &[&[3, 5], &[0], &[1], &[2]]),
        (&[1], false, &[&[3], &[4], &[5], &[0, 2]]),
        (&[1, 4, 5], false, &[&[3], &[0, 2]]),
        (&[0, 2, 4], true, &[&[3, 5], &[6], &[1]]),
        (&[3, 5, 0, 2], false, &[&[4], &[1]]),
    ] {
        let what = format!("{leave:?} {between}");
        let mut search = Search::new(3, &[1, 4]);
        let f = |s: &Search, action: &str, n: usize| line::act(&s.line.f, action, &topic(n));
        search.step();
        for n in 3..if between { 7 } else { 6 } {
            search.write(&topic(n), "new\n");
            search.line.f.run(PREPARE);
            search.line.approve(&topic(n));
        }
        if between {
            f(&search, "front-landing", 6);
            f(&search, "hold-landing", 6);
        }
        for n in [5, 4, 3] {
            f(&search, "front-landing", n);
        }
        search.line.f.run(LAND);
        search.step();
        assert_eq!(search.checks.last().unwrap(), &[3, 4, 5].map(topic));
        if between {
            f(&search, "release-landing", 6);
        }
        for n in leave {
            search.write(&topic(*n), "again\n");
        }
        search.line.f.run(PREPARE);
        search.line.f.run(LAND);
        let grant = [
            "set-agent",
            "repo",
            "beta",
            "0",
            "refs/heads/work/",
            "trusted-sha1",
        ];
        search.line.f.run(&grant);
        for (at, check) in then.iter().enumerate() {
            let turn = match at {
                0 => "it is next".to_owned(),
                1 => "1 check goes first".to_owned(),
                n => format!("{n} checks go first"),
            };
            let with = match check.len() {
                1 => ". It is checked by itself",
                _ => ". Checked together with up to 1 other approved PR",
            };
            let want = format!("Waiting for a builder: {turn}{with}");
            for n in *check {
                assert_eq!(order::said(&search.line.f, &topic(*n)), want, "{what} {n}");
            }
        }
        for check in then.iter() {
            let want: Vec<_> = check.iter().map(|n| topic(*n)).collect();
            assert!(search.step(), "{what}: {want:?}");
            assert_eq!(
                search.checks.last(),
                Some(&want),
                "{what}: {:?}",
                search.checks
            );
        }
        let good = then
            .iter()
            .copied()
            .flatten()
            .filter(|n| ![1, 4].contains(*n));
        assert_eq!(
            search.landed,
            good.map(|n| topic(*n)).collect::<Vec<_>>(),
            "{what}"
        );
    }
}

/// So has one that was sent back and then conflicts with a moved main: no
/// preparation makes it current again.
#[test]
#[ignore = "requires host Git"]
fn one_that_was_sent_back_has_left_also_where_main_moved() {
    let mut search = Search::new(6, &[4]);
    search.step();
    let f = &search.line.f;
    opinion::review_on(f, &topic(4), "wait", "No.");
    push_on(f, &main_id(f), OTHER, "a/t4.rs", "other\n");
    f.run(PREPARE);
    let p = search.line.plan(OTHER);
    f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
    f.run(&["approve", "repo", &p.ticket, &p.tip, "0", "-"]);
    f.run(&p.land());
    f.run(PREPARE);
    f.run(LAND);
    assert!(search.step());
    assert_eq!(search.sizes(), [6, 5], "{:?}", search.checks);
    assert_eq!(search.landed, [0, 1, 2, 3, 5].map(topic));
}

/// Two that are pushed again in turn, once before each check, do not keep the
/// good ones back for a bad one that stays.
#[test]
#[ignore = "requires host Git"]
fn pushes_in_turn_do_not_keep_the_others_from_landing() {
    let mut search = Search::new(6, &[3]);
    let landed = |s: &Search| [2, 4, 5].iter().all(|n| s.landed.contains(&topic(*n)));
    for n in 0..12 {
        search.step();
        if landed(&search) {
            break;
        }
        let one = topic(n % 2);
        if !search.landed.contains(&one) {
            search.write(&one, &format!("push {n}\n"));
            search.line.f.run(PREPARE);
            opinion::review_on(&search.line.f, &one, "approve", "");
        }
    }
    assert!(
        landed(&search),
        "{:?} landed of {:?}",
        search.landed,
        search.checks
    );
    assert_eq!(search.sizes().get(..3).unwrap(), [6, 5, 4]);
}

/// An operator's retry of the first check ends the search, also where a half
/// of it has failed.
#[test]
#[ignore = "requires host Git"]
fn a_retry_puts_the_whole_group_together_again() {
    for halves in [0, 1] {
        let mut search = Search::new(5, &[0]);
        let job = search.begin().unwrap();
        search.end(&job);
        for _ in 0..halves {
            assert!(search.step());
        }
        let id = job.first().unwrap();
        let f = &search.line.f;
        let last = schedule::latest_on(f, &topic(4), &pin_on(f, &topic(4)));
        f.run(&["retry-check", "repo", SUITE, &last.ticket, id, "fail"]);
        search.bad.clear();
        search.finish(5);
        assert_eq!(search.checks.last().unwrap().len(), 5, "{halves}");
        assert_eq!(search.checks.len(), halves + 2);
    }
}

/// A half that a retry names is checked again as it was: while its check runs,
/// after that failed, and after one of its own halves failed as well. So is
/// a branch alone.
#[test]
#[ignore = "requires host Git"]
fn a_retried_half_is_checked_again_and_the_search_goes_on() {
    for (count, at, state, sizes) in [
        // How many checks there were, and which of them is retried.
        (2, 1, "running", &[8, 4, 4, 2, 1, 1][..]),
        (2, 1, "fail", &[8, 4, 4, 4]),
        (3, 2, "fail", &[8, 4, 2, 2, 6]),
        (4, 3, "fail", &[8, 4, 2, 1, 1, 7]),
        // The larger one's retry leaves nothing of the smaller one's failure.
        (3, 1, "fail", &[8, 4, 2, 4, 4]),
    ] {
        let mut search = Search::new(8, &[0]);
        let mut jobs = Vec::new();
        for n in 0..count {
            let job = search.begin().unwrap();
            if state == "fail" || n < at {
                search.end(&job);
            }
            jobs.push(job);
        }
        let job: &Vec<String> = jobs.get(at).unwrap();
        let (id, branch) = (job.first().unwrap(), job.get(BRANCH).unwrap());
        let f = &search.line.f;
        let last = schedule::latest_on(f, branch, &pin_on(f, branch));
        f.run(&["retry-check", "repo", SUITE, &last.ticket, id, state]);
        search.bad.clear();
        search.finish(8);
        assert_eq!(search.sizes(), sizes, "{at} of {count}, {state}");
    }
}

/// So is a group while a half of it, or a branch of it alone, is checked or
/// waits for its second run: that check ends, whatever its builder says later.
#[test]
#[ignore = "requires host Git"]
fn a_retry_ends_the_check_of_a_half() {
    // How many of the line there are, which check is retried, and the state
    // that the first half of that one is in.
    for (count, at, state, sizes) in [
        (4, 0, "running", &[4, 2, 4][..]),
        (4, 0, "again", &[4, 2, 4]),
        (2, 0, "running", &[2, 1, 2]),
        // Those behind it are searched on without a check of them all.
        (8, 1, "running", &[8, 4, 2, 4, 4]),
        (8, 1, "again", &[8, 4, 2, 4, 4]),
    ] {
        let what = format!("{at} of {count}, {state}");
        let world = world("candidate", RULES);
        world.0.run(&["set-builder", "repo", "z", "0", "1", "1"]);
        let mut search = Search::of(world, count, &[]);
        let mut red = None;
        for _ in 0..=at {
            // Both runs of it fail.
            for second in [false, true] {
                let job = Job::take(&search.line.f, NEW);
                assert_eq!(job.first()[0] != "0", second, "{what}");
                red = Some((job.field(0).to_owned(), job.field(BRANCH).to_owned()));
                if second {
                    search.checks.push(search.covered(job.field(BRANCH)));
                }
                job.say(&[(TESTS_Z, "fail")], "");
            }
            search.land();
        }
        let (id, branch) = red.unwrap();
        let half = Job::take(&search.line.f, NEW);
        search.checks.push(search.covered(half.field(BRANCH)));
        let retry = |f: &Fixture| {
            let last = schedule::latest_on(f, &branch, &pin_on(f, &branch));
            f.run(&["retry-check", "repo", SUITE, &last.ticket, &id, "fail"]);
        };
        if state == "again" {
            half.say(&[(TESTS_Z, "fail")], "");
            retry(&search.line.f);
        } else {
            retry(&search.line.f);
            let said = half.say(&[(TESTS_Z, "fail")], "");
            assert!(said.contains(" void "), "{what}: {said}");
        }
        search.land();
        while let Some(job) = Job::within(&search.line.f, NEW, 2) {
            assert_eq!(job.first(), ["0", "-"], "{what}");
            search.checks.push(search.covered(job.field(BRANCH)));
            job.say(&[(TESTS_Z, "pass")], "");
            search.land();
        }
        assert_eq!(search.sizes(), sizes, "{what}: {:?}", search.checks);
        assert_eq!(search.landed, (0..count).map(topic).collect::<Vec<_>>());
    }
}

/// So is an open group that has only some of the retried one's branches, and
/// whose check is kept under another branch.
#[test]
#[ignore = "requires host Git"]
fn a_retry_ends_a_group_that_shares_a_branch() {
    let mut search = Search::new(4, &[0]);
    let red = search.begin().unwrap();
    search.end(&red);
    assert!(search.step());
    // The first two are searched, and the third is ordinary again.
    search.write(&topic(4), "new\n");
    search.line.f.run(PREPARE);
    search.line.approve(&topic(4));
    for n in [4, 2] {
        line::act(&search.line.f, "front-landing", &topic(n));
    }
    search.line.f.run(LAND);
    let shared = search.begin().unwrap();
    assert_eq!(search.checks.last().unwrap(), &[topic(2), topic(4)]);
    let f = &search.line.f;
    let last = schedule::latest_on(f, &topic(3), &pin_on(f, &topic(3)));
    let id = red.first().unwrap();
    f.run(&["retry-check", "repo", SUITE, &last.ticket, id, "fail"]);
    let late = shared.first().unwrap();
    f.reject(&["complete-check", "repo", late, "pass", EVIDENCE]);
    search.bad.clear();
    while search.step() {}
    assert_eq!(search.landed, [2, 4, 0, 1, 3].map(topic));
    assert_eq!(search.sizes(), [4, 2, 2, 5], "{:?}", search.checks);
}

/// Pages say what goes on.
#[test]
#[ignore = "requires host Git"]
fn the_pages_say_that_the_branches_are_checked_in_halves() {
    let mut search = Search::new(4, &[1]);
    search.step();
    let f = &search.line.f;
    let p = schedule::latest_on(f, &topic(3), &pin_on(f, &topic(3)));
    let page = visible(&view(f, &format!("pr={}", p.ticket)));
    assert!(
        page.contains("which are checked in halves to find why"),
        "{page}"
    );
    // Two of them, then one, then one.
    assert!(page.contains("2 checks go first"), "{page}");
}

/// Whatever is pushed, held, approved and restarted between checks, some of
/// which fail by chance, the good land and the bad do not.
struct Game {
    search: Search,
    seed: u64,
    count: usize,
    held: BTreeSet<String>,
    log: Vec<String>,
}

impl Game {
    fn any(&mut self, n: usize) -> usize {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        usize::try_from((self.seed >> 11) % n as u64).unwrap()
    }

    fn open(&self, topic: &str) -> bool {
        !self.search.landed.iter().any(|t| t == topic)
    }

    fn event(&mut self) {
        let one = topic(self.any(self.count));
        let event = self.any(8);
        match event {
            0 => self.search.line.f.db.restart(),
            1 if self.count < 10 => {
                let new = topic(self.count);
                self.count += 1;
                self.search.write(&new, "new\n");
                self.search.line.f.run(PREPARE);
                self.search.line.approve(&new);
                if self.any(4) == 0 {
                    self.search.bad.insert(new);
                }
            }
            2 if self.open(&one) => {
                self.search
                    .write(&one, &format!("push {}\n", self.log.len()));
                self.search.line.f.run(PREPARE);
                opinion::review_on(&self.search.line.f, &one, "approve", "");
                // Mended, or broken now.
                if !self.search.bad.remove(&one) && self.any(4) == 0 {
                    self.search.bad.insert(one.clone());
                }
            }
            3 if self.open(&one) && !self.held.contains(&one) => {
                line::act(&self.search.line.f, "hold-landing", &one);
                self.held.insert(one.clone());
            }
            4 if self.held.remove(&one) => line::act(&self.search.line.f, "release-landing", &one),
            _ => return,
        }
        self.log.push(format!("event {event} on {one}"));
        // Main may move only by what passed.
        self.search.land();
    }

    /// One check of a worker, which may fail by chance and then runs again.
    fn check(&mut self) -> bool {
        let Some(job) = Job::within(&self.search.line.f, NEW, 2) else {
            return false;
        };
        let covered = self.search.covered(job.field(BRANCH));
        self.log
            .push(format!("{covered:?} attempt {}", job.field(13)));
        // Something may happen while it runs, which can end it.
        if self.any(3) == 0 {
            self.event();
        }
        let red = covered.iter().any(|t| self.search.bad.contains(t));
        let again = job.first()[0] != "0";
        let chance = !again && self.any(3) == 0;
        if red || chance {
            job.say(&[(TESTS_Z, "fail")], "");
        } else {
            job.say(&[(TESTS_Z, "pass")], "");
        }
        self.search.checks.push(covered);
        self.search.land();
        true
    }

    fn play(&mut self) {
        for round in 0..200 {
            if round < 20 && self.any(2) == 0 {
                self.event();
            }
            if round == 20 {
                for one in std::mem::take(&mut self.held) {
                    line::act(&self.search.line.f, "release-landing", &one);
                }
                self.search.land();
            }
            if !self.check() && round > 20 {
                break;
            }
        }
        let landed: BTreeSet<_> = self.search.landed.iter().cloned().collect();
        let good = (0..self.count).map(topic);
        let good: BTreeSet<_> = good.filter(|t| !self.search.bad.contains(t)).collect();
        assert_eq!(landed, good);
    }
}

/// `TD_FORGE_PLAYS` says how many games, and `TD_FORGE_PLAY` the first one.
#[test]
#[ignore = "requires host Git"]
fn the_good_land_and_the_bad_do_not_whatever_happens() {
    let number = |name, or| std::env::var(name).map_or(or, |n| n.parse().unwrap());
    let first: u64 = number("TD_FORGE_PLAY", 1);
    for seed in first..first + number("TD_FORGE_PLAYS", 3) {
        let world = world("candidate", RULES);
        world.0.run(&["set-builder", "repo", "z", "0", "1", "1"]);
        let mut game = Game {
            search: Search::of(world, 6, &[]),
            seed: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            count: 6,
            held: BTreeSet::new(),
            log: Vec::new(),
        };
        for _ in 0..game.any(3) {
            let bad = topic(game.any(6));
            game.search.bad.insert(bad);
        }
        let bad = game.search.bad.clone();
        let ends = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| game.play()));
        eprintln!("game {seed}, bad {bad:?}:\n{}", game.log.join("\n"));
        if let Err(why) = ends {
            std::panic::resume_unwind(why);
        }
    }
}
