//! A few PRs pushed, closed, decided on and landed in any order.
use super::moves::{close, mark};
use super::*;

/// A branch's PR: its name used again is the next.
type Pr = (String, usize);

/// Everything that happens to a few PRs, in any order, and by the test's own
/// books what the owner saw of it.
struct Play {
    pile: Pile,
    seed: u64,
    commits: usize,
    /// The PRs each branch has been.
    prs: std::collections::BTreeMap<String, usize>,
    /// The PR that was the first to be pushed with a commit, by subject.
    first: std::collections::BTreeMap<String, Pr>,
    /// The candidates that a PR's page showed, and their own commits.
    pages: std::collections::BTreeMap<Pr, Vec<(String, String, Vec<String>)>>,
    /// The commits on the page that the owner approved or released last.
    seen: std::collections::BTreeMap<Pr, Vec<String>>,
    /// Open branches, and the subjects each holds, the oldest first.
    open: std::collections::BTreeMap<String, Vec<String>>,
    /// Files of commits that a branch was pushed again without.
    withdrawn: std::collections::BTreeSet<String>,
    /// The candidate each branch was last reviewed on.
    reviewed: std::collections::BTreeMap<String, String>,
    log: Vec<String>,
}

/// Whether every check that has the commit fails.
fn bad(subject: &str) -> bool {
    subject.ends_with(": bad")
}

/// The file a commit writes, which every version of it writes.
fn stem(subject: &str) -> &str {
    subject.split_once(':').unwrap().0
}

fn file(subject: &str) -> usize {
    let digits = stem(subject).chars().filter(char::is_ascii_digit);
    digits.collect::<String>().parse().unwrap()
}

impl Play {
    const TOPICS: &[&str] = &["one", "two", "three", "four"];

    fn new(seed: u64) -> Self {
        let pile = Pile::new("branch");
        pile.f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
        Self {
            pile,
            seed: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            commits: 0,
            prs: Default::default(),
            first: Default::default(),
            pages: Default::default(),
            seen: Default::default(),
            open: Default::default(),
            withdrawn: Default::default(),
            reviewed: Default::default(),
            log: Vec::new(),
        }
    }

    fn any(&mut self, n: usize) -> usize {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        usize::try_from((self.seed >> 11) % n as u64).unwrap()
    }

    fn pr(&self, topic: &str) -> Pr {
        let n = self.prs.get(topic).copied().unwrap_or(0);
        (topic.to_owned(), n)
    }

    /// The branch's PR is over.
    fn over(&mut self, topic: &str) {
        self.open.remove(topic);
        *self.prs.entry(topic.to_owned()).or_default() += 1;
    }

    /// The place of the branch's approval, if it has one.
    fn place(&self, topic: &str) -> Option<String> {
        let mut all = approvals(&self.pile).into_iter();
        all.find(|[t, ..]| t == topic).map(|[_, _, place]| place)
    }

    /// Whether the owner's approval of the branch is in force.
    fn stands(&self, topic: &str) -> bool {
        self.place(topic).is_some_and(|p| p != "held")
    }

    /// The commits of another PR that the owner has not seen in this one.
    fn unseen(&self, pr: &Pr, own: &[String]) -> Vec<String> {
        let seen = self.seen.get(pr);
        let fine =
            |s: &String| self.first.get(s) == Some(pr) || seen.is_some_and(|l| l.contains(s));
        own.iter().filter(|s| !fine(s)).cloned().collect()
    }

    /// Whether only a review keeps an approved branch.
    fn unreviewed(&self, topic: &str) -> bool {
        let all = self.pile.f.run(&["standing-approvals", "repo"]);
        let mut rows = all.lines().map(|l| l.split(' ').collect::<Vec<_>>());
        rows.any(|r| r.get(1) == Some(&topic) && r.contains(&"await-review"))
    }

    fn push(&mut self, topic: &str) {
        // Main has it already: that is no push.
        let main = self.pile.f.git(&["rev-list", &self.pile.main()]);
        if main.lines().any(|id| id == self.pile.tip(topic)) {
            if self.open.contains_key(topic) {
                close(&self.pile, topic);
                self.over(topic);
            }
            return;
        }
        self.pile.send(topic);
        // What is main's already is none of its own.
        let range = format!("{}..{}", self.pile.base, local(topic));
        let args = ["log", "--reverse", "--format=%s", &range];
        let held = self.pile.f.git(&args);
        let held: Vec<_> = held.lines().map(str::to_owned).collect();
        let pr = self.pr(topic);
        for one in &held {
            self.first.entry(one.clone()).or_insert_with(|| pr.clone());
        }
        self.open.insert(topic.to_owned(), held);
    }

    fn write(&mut self, topic: &str, file: usize, text: &str) {
        let file = format!("a/n{file}.rs");
        self.pile.commit(topic, &file, &format!("{text}\n"));
    }

    /// A new commit, which is bad now and then.
    fn grow(&mut self, topic: &str) {
        self.commits += 1;
        let text = if self.any(6) == 0 { "bad" } else { "new" };
        if text == "bad" {
            self.log.push(format!("commit {} is bad", self.commits));
        }
        self.write(topic, self.commits, text);
    }

    fn step(&mut self) {
        let n = self.any(Self::TOPICS.len());
        let topic = format!("refs/heads/work/{}", Self::TOPICS.get(n).unwrap());
        let others: Vec<_> = self.open.keys().filter(|t| **t != topic).cloned().collect();
        let Some(held) = self.open.get(&topic).cloned() else {
            // A new one on main, on another's tip or on a commit of it.
            let on = self.any(others.len() + 1);
            let (at, split) = match others.get(on) {
                None => (self.pile.base.clone(), false),
                Some(other) => {
                    let deep = self.open.get(other).map_or(0, Vec::len);
                    let split = deep > 1 && self.any(2) == 0;
                    let back = if split { "~1" } else { "" };
                    (format!("{}{back}", local(other)), split)
                }
            };
            self.log.push(format!("{topic} begins at {at}"));
            self.pile.start(&topic, &at);
            if !split {
                self.grow(&topic);
            }
            return self.push(&topic);
        };
        match self.any(16) {
            0..=2 => {
                self.log.push(format!("{topic} grows"));
                self.grow(&topic);
                self.push(&topic);
            }
            3 => {
                // Its last commit, if another version of it has not landed.
                let last = held.last().unwrap().clone();
                self.log.push(format!("{topic} amends {last}"));
                self.pile.start(&topic, &format!("{}~1", local(&topic)));
                self.commits += 1;
                let text = format!("version {}", self.commits);
                self.write(&topic, file(&last), &text);
                self.push(&topic);
            }
            4 if held.len() > 1 => {
                self.log.push(format!("{topic} drops its last"));
                self.pile.start(&topic, &format!("{}~1", local(&topic)));
                self.push(&topic);
            }
            5 if !others.is_empty() => {
                let on = self.any(others.len());
                let other = others.get(on).unwrap().clone();
                self.log.push(format!("{topic} is rebased on {other}"));
                // With its last commit. Those on top of it follow, and leave out
                // the rest too.
                let last = file(held.last().unwrap());
                self.withdrawn
                    .extend(held.iter().map(|s| stem(s).to_owned()));
                self.pile.start(&topic, &local(&other));
                self.commits += 1;
                let text = format!("version {}", self.commits);
                self.write(&topic, last, &text);
                self.push(&topic);
            }
            6 => {
                self.log.push(format!("{topic} is closed"));
                close(&self.pile, &topic);
                self.over(&topic);
            }
            7 => {
                let all = ["changes", "rejected", "deferred"];
                let says = all.get(self.any(3)).unwrap();
                self.log.push(format!("{topic}: {says}"));
                if self.pile.said(&topic) == "pending" {
                    mark(&self.pile, &topic, says);
                }
            }
            8 => {
                self.log.push(format!("{topic}: pending"));
                if self.pile.said(&topic) != "pending" {
                    mark(&self.pile, &topic, "pending");
                }
            }
            9 => {
                // The operator's work is nobody's until a PR is pushed with it.
                self.log.push(format!("{topic} is replaced"));
                self.commits += 1;
                below::replace(&self.pile, &topic, &format!("a/n{}.rs", self.commits));
                self.over(&topic);
            }
            _ => self.approve(&topic),
        }
    }

    /// The owner approves what a page shows them, also where that is on hold:
    /// the current one, or one that has been open for a while.
    fn approve(&mut self, topic: &str) {
        let place = self.place(topic);
        if place.as_ref().is_some_and(|p| p != "held") {
            return;
        }
        let pr = self.pr(topic);
        let count = self.pages.get(&pr).map_or(0, Vec::len);
        if count == 0 {
            return;
        }
        let old = self.any(3) == 0;
        let at = if old { self.any(count) } else { count - 1 };
        let (ticket, result, own) = self.pages.get(&pr).unwrap().get(at).cloned().unwrap();
        let f = &self.pile.f;
        let mut words = vec!["land-when-ready", "repo", &ticket, &result];
        let all = f.run(&["standing-approvals", "repo"]);
        let row = all.lines().find(|l| l.split(' ').nth(1) == Some(topic));
        if let Some(row) = row {
            let id = row.split(' ').next().unwrap();
            words = vec!["release-landing", "repo", id, &ticket];
        }
        // It is refused where the PR was sent back.
        let done = f.command(&words).output().unwrap().status.success();
        let page = format!("{topic} is approved on page {} of {count}: {done}", at + 1);
        self.log.push(page);
        if done {
            self.seen.insert(pr, own);
        }
    }

    /// Each page the owner can open now stays open.
    fn show(&mut self) {
        let topics: Vec<_> = self.open.keys().cloned().collect();
        for topic in topics {
            if matches!(&*self.pile.state(&topic), "unchecked" | "stacked" | "pass") {
                let (ticket, result) = (self.pile.ticket(&topic), self.pile.result(&topic));
                let own = self.pile.own(&topic);
                let pages = self.pages.entry(self.pr(&topic)).or_default();
                if pages.last().is_none_or(|(t, ..)| *t != ticket) {
                    pages.push((ticket, result, own));
                }
            }
        }
    }

    fn landed(&self) -> Vec<String> {
        ssh::git_ssh(&self.pile.f, &["fetch", "-q", "host:td.git", MAIN], true);
        self.subjects(&format!("{}..FETCH_HEAD", self.pile.base))
    }

    fn subjects(&self, range: &str) -> Vec<String> {
        let args = ["log", "--reverse", "--format=%s", range];
        self.pile.f.git(&args).lines().map(str::to_owned).collect()
    }

    /// Nothing landed by itself that the owner had not seen in that very PR,
    /// but for the commits it was the first to be pushed with.
    fn allowed(&self, known: usize) -> usize {
        self.landed();
        let log = self.pile.f.run(&["landing-log", "repo"]);
        for line in log.lines().skip(known) {
            let words: Vec<_> = line.split(' ').collect();
            let [topic, against, result] = [2, 6, 7].map(|i| *words.get(i).unwrap());
            let pr = self.pr(topic);
            assert!(self.seen.contains_key(&pr), "{pr:?} was not approved");
            let landed = self.subjects(&format!("{against}..{result}"));
            assert!(!landed.iter().any(|s| bad(s)), "{pr:?} landed {landed:?}");
            let unseen = self.unseen(&pr, &landed);
            assert!(unseen.is_empty(), "{pr:?} landed {unseen:?}");
        }
        log.lines().count()
    }

    /// An approval is on hold for such a commit, and for nothing else.
    fn holds(&self) {
        for topic in self.open.keys() {
            let state = self.pile.state(topic);
            let Some(place) = self.place(topic) else {
                continue;
            };
            if matches!(&*state, "unchecked" | "stacked" | "pass") {
                let unseen = self.unseen(&self.pr(topic), &self.pile.own(topic));
                assert_eq!(place == "held", !unseen.is_empty(), "{topic}: {unseen:?}");
            }
        }
    }

    /// End a check as the commits of its branches have it.
    fn end(&self, job: &[String]) {
        let rows = approvals(&self.pile);
        let group = rows.iter().filter(|[_, state, _]| state == "await-group");
        let mut group: Vec<_> = group.map(|[topic, ..]| topic.clone()).collect();
        if group.is_empty() {
            group.push(job.get(group::BRANCH).unwrap().clone());
        }
        let red = group
            .iter()
            .any(|t| self.pile.own(t).iter().any(|s| bad(s)));
        self.pile.end(job, if red { "fail" } else { "pass" });
    }

    /// The same as a builder: it is given a check at once.
    fn built(&self) -> Vec<String> {
        let mut builder = order::Peer::of(&self.pile.f, "serve-builder", "z", 2);
        let job = builder.job(2).unwrap_or_default();
        let job: Vec<_> = job.split_whitespace().map(str::to_owned).collect();
        assert!(!job.is_empty(), "a check is due");
        self.end(&job);
        job
    }

    /// Run the next check, if there is one. The line goes first, and a push for
    /// which one is due is never left out; a builder is not even told to wait,
    /// as all are prepared.
    fn check(&self, builder: bool) -> bool {
        let rows = approvals(&self.pile);
        let lined = |[_, _, place]: &[String; 3]| place.parse::<u64>().is_ok();
        let state = |r: &[String; 3], all: &[&str]| {
            let [_, state, _] = r;
            lined(r) && all.contains(&&**state)
        };
        let lands = rows.iter().any(|r| state(r, &["await-group", "pass"]));
        let due = ["unchecked", "canceled", "await-main"];
        let first = rows.iter().find(|r| !lands && state(r, &due));
        let left = self.open.keys().filter(|t| {
            let mut own = rows.iter().filter(|[name, ..]| name == *t);
            // A landed one is gone from the queue.
            self.pile.state(t) == "unchecked"
                && self.pile.said(t) == "pending"
                && told(&self.pile, t) == ["unchecked", "-"]
                && !own.any(|r| lands || r.ends_with(&["held".to_owned()]))
        });
        let left: Vec<_> = left.cloned().collect();
        let due = first.is_some() || !left.is_empty();
        let job = match builder && !lands && due {
            true => self.built(),
            false => {
                let job = self.pile.begin();
                if !job.is_empty() {
                    self.end(&job);
                }
                job
            }
        };
        match job.get(group::BRANCH) {
            None => assert!(!due, "nobody checks {first:?} {left:?}"),
            Some(topic) => assert!(
                first.is_none()
                    || rows
                        .iter()
                        .any(|r| r.starts_with(&[topic.clone()]) && lined(r)),
                "{topic} goes before {first:?}"
            ),
        }
        !job.is_empty()
    }

    /// Let everything land that may, and hold the forge to its rules.
    fn pass(&mut self) {
        let before = self.landed();
        let mut known = self.pile.f.run(&["landing-log", "repo"]).lines().count();
        // Now and then more happens before the search for a bad one is over.
        let rounds = if self.any(3) == 0 { 2 } else { 60 };
        let mut quiet = 0;
        for round in 0..rounds {
            if quiet == 2 {
                break;
            }
            self.pile.prepare();
            self.show();
            self.holds();
            for topic in self.open.keys() {
                if matches!(&*self.pile.state(topic), "unchecked" | "stacked" | "pass") {
                    let (tip, under) = (self.pile.tip(topic), self.pile.under(topic));
                    let line = format!("review td.git {topic} {tip} {under} approve m high");
                    // The forge takes 16 of a reviewer on one push, and no more.
                    if self.reviewed.get(topic) != Some(&line) || self.unreviewed(topic) {
                        assert!(opinion::posted(&self.pile.f, "critic", &line, ""), "{line}");
                        self.reviewed.insert(topic.clone(), line);
                    }
                }
            }
            let ran = self.check(round == 0);
            let landed = self.pile.f.run(LAND);
            quiet = if ran || !landed.is_empty() {
                0
            } else {
                quiet + 1
            };
            known = self.allowed(known);
        }
        self.pile.prepare();
        let landed = self.landed();
        assert!(landed.starts_with(&before));
        let once: std::collections::BTreeSet<_> = landed.iter().collect();
        assert_eq!(once.len(), landed.len(), "landed twice: {landed:?}");
        let refs = self.pile.f.run(&["show-ref", "repo"]);
        let gone = |t: &&String| !refs.contains(&format!(" {t}\n"));
        let gone: Vec<_> = self.open.keys().filter(gone).cloned().collect();
        for topic in gone {
            self.over(&topic);
        }
        self.show();
        self.holds();
        for (topic, held) in self.open.iter().filter(|_| quiet == 2) {
            self.whole(topic, held, &landed);
        }
    }

    /// Each commit of a push is in main or shown by it or by a PR it lands
    /// after, and one that nothing keeps back has landed.
    fn whole(&self, topic: &str, held: &[String], landed: &[String]) {
        let mut shown: Vec<String> = landed.to_vec();
        let mut free = true;
        let mut at = topic.to_owned();
        for _ in 0..=Self::TOPICS.len() {
            let state = self.pile.state(&at);
            let pending = self.pile.said(&at) == "pending";
            if !pending || !matches!(&*state, "unchecked" | "stacked" | "pass") {
                let row = below::says(&self.pile, &at);
                let why = [
                    "Conflict",
                    "Merge conflict",
                    "Waiting for",
                    "No commits",
                    "Nothing",
                    "Its commits",
                    "Check failed",
                    "empty",
                ];
                assert!(
                    !pending || why.iter().any(|w| row.contains(w)),
                    "{at} is {state}: {row}"
                );
                return;
            }
            free &= self.stands(&at);
            shown.extend(self.pile.own(&at));
            let [_, below] = told(&self.pile, &at);
            if below == "-" {
                break;
            }
            at = below;
        }
        for one in held {
            let there =
                shown.iter().any(|s| stem(s) == stem(one)) || self.withdrawn.contains(stem(one));
            assert!(there, "{topic} lost {one}: {shown:?}");
        }
        assert!(!free, "{topic} should have landed");
    }
}

#[test]
#[ignore = "requires host Git"]
fn prs_keep_their_commits_and_approvals_whatever_happens() {
    let runs = std::env::var("TD_FORGE_PLAYS").ok();
    let runs: u64 = runs.map_or(3, |n| n.parse().unwrap());
    let first = std::env::var("TD_FORGE_PLAY").ok();
    let first: u64 = first.map_or(1, |n| n.parse().unwrap());
    for seed in first..first + runs {
        let mut play = Play::new(seed);
        for _ in 0..12 {
            // Several things happen before the forge looks again.
            for _ in 0..=play.any(3) {
                play.step();
            }
            let log = play.log.clone();
            let ends = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| play.pass()));
            if let Err(why) = ends {
                eprintln!("play {seed}:\n{}", log.join("\n"));
                std::panic::resume_unwind(why);
            }
        }
        eprintln!(
            "play {seed}: {} landed; {}",
            play.landed().len(),
            play.log.join("; ")
        );
        stored::whole(&play.pile.f);
    }
}
