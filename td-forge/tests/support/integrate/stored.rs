//! What a stack keeps in the store: its packs and their indexes.
use super::*;
use td_primitives::sha::{Digest, Sha256};

/// More pushes than one series of increments holds.
const PUSHES: usize = 66;
/// What a version 16 store holds of them.
const SERIES: usize = 64;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Every branch is whole, over SSH and in the store.
pub(super) fn whole(f: &Fixture) {
    let refs = f.run(&["show-ref", "repo"]);
    let _ = fs::remove_dir_all(f.scratch.join("copy"));
    ssh::git_ssh(f, &["clone", "-q", "--mirror", "host:td.git", "copy"], true);
    f.git(&["-C", "copy", "fsck", "--strict", "--full"]);
    for line in refs.lines() {
        let (tip, name) = line.split_once(' ').unwrap();
        assert_eq!(f.git(&["-C", "copy", "rev-parse", name]), tip, "{name}");
        f.run(&["fsck", "repo", name, tip]);
    }
}

/// Commit to the checked-out branch and push it, as an agent.
fn grow(f: &Fixture, topic: &str, n: usize) {
    fs::write(f.scratch.join("grown.txt"), format!("{n}\n")).unwrap();
    f.git(&["add", "grown.txt"]);
    f.git(&["commit", "-q", "-m", &format!("grow {n}")]);
    let to = format!("HEAD:{topic}");
    ssh::git_ssh(f, &["push", "-q", "host:td.git", &to], true);
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_of_any_name_takes_any_number_of_pushes() {
    let pile = Pile::two("candidate");
    pile.prepare();
    let f = &pile.f;
    let digest = hex(&Sha256::digest(LOWER.as_bytes()));
    for (i, name) in [
        format!("refs/heads/td-forge/on/{digest}"),
        "refs/heads/td-forge/group".to_owned(),
    ]
    .iter()
    .enumerate()
    {
        f.git(&["checkout", "-q", "-b", &format!("grown-{i}"), &pile.base]);
        for n in 0..PUSHES {
            grow(f, name, n);
        }
    }
    f.git(&["checkout", "-q", "work"]);
    whole(f);
    // The stack prepared beside them is as it was.
    assert_eq!(pile.state(UPPER), "stacked");
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    pile.start(TOP, &local(UPPER));
    pile.push(TOP, "a/top.rs", "top\n");
    pile.prepare();
    assert_eq!(pile.own(TOP), ["a/top.rs: top"]);
    whole(f);
}

/// A version 16 store with main in it, written as that build did.
struct Old {
    f: Fixture,
    base: String,
    objects: std::path::PathBuf,
    epoch: [u8; 16],
    /// Main's own pack.
    root: ([u8; 32], u64),
    generation: std::cell::Cell<u64>,
}

impl Old {
    const VERSION: u64 = 16;

    fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        use td_db_types::Value::{Bytes, Text, Uint};
        let f = Fixture {
            db: Database::start_at(Self::VERSION),
            scratch: TempDir::new("forge-stored").unwrap(),
        };
        f.git(&["init", "--object-format=sha1", "-b", "main"]);
        fs::write(f.scratch.join(POLICY), RULES).unwrap();
        f.git(&["add", POLICY]);
        f.git(&["commit", "-q", "-m", "base"]);
        let base = f.git(&["rev-parse", "HEAD"]);
        let schema = support::earlier(Self::VERSION);
        let ready = f.db.call_as(schema, "initialize", &[Text("sha1")]);
        let objects = f.scratch.join("repo");
        let objects = objects.join(format!("objects-{}", hex(&ready.store_id)));
        let mut dir = fs::DirBuilder::new();
        dir.mode(0o700).recursive(true).create(&objects).unwrap();
        let mut old = Self {
            f,
            base,
            objects,
            epoch: ready.store_epoch,
            root: ([0; 32], 0),
            generation: std::cell::Cell::new(0),
        };
        old.root = old.store(None);
        old.publish(MAIN);
        let suite = [0xaa; 32];
        let args = [Text(&old.base), Uint(0), Text("candidate"), Bytes(&suite)];
        old.call("protect", &args);
        old
    }

    /// Store what `from` lacks of HEAD.
    fn store(&self, from: Option<&str>) -> ([u8; 32], u64) {
        let mut args = vec!["bundle", "create", "-q", "part.bundle", "HEAD"];
        let without = from.map(|id| format!("^{id}"));
        args.extend(without.as_deref());
        self.f.git(&args);
        let bundle = fs::read(self.f.scratch.join("part.bundle")).unwrap();
        let start = bundle.windows(2).position(|w| w == b"\n\n").unwrap() + 2;
        let pack = bundle.get(start..).unwrap();
        let digest = Sha256::digest(pack);
        fs::write(self.objects.join(hex(&digest)), pack).unwrap();
        (digest, pack.len() as u64)
    }

    fn calls(&self, calls: &[(&str, &[td_db_types::Value<'_>])]) {
        let why = self.f.db.abort_as(support::earlier(Self::VERSION), calls).1;
        assert_eq!(why, None, "{:?}", calls.last().unwrap().0);
    }

    fn call(&self, name: &str, args: &[td_db_types::Value<'_>]) {
        self.calls(&[(name, args)]);
    }

    /// A new branch at main's commit.
    fn publish(&self, name: &str) {
        self.replace(name, "-", false);
    }

    /// Put a branch that is at `old` on main's commit, as a push or as the
    /// operator does.
    fn replace(&self, name: &str, old: &str, received: bool) {
        use td_db_types::Value::{Bool, Bytes, Text, Uint};
        let g = self.generation.get();
        let (digest, size) = &self.root;
        let args = [
            Uint(g + 1),
            Uint(0),
            Text(name),
            Text(old),
            Text(&self.base),
            Bytes(digest),
            Uint(*size),
            Bool(received),
            Bytes(&[0; 32]),
            Uint(0),
        ];
        self.calls(&[("advance", &[Uint(g)]), ("publish", &args)]);
        self.generation.set(g + 1);
    }

    /// Push HEAD to a branch that is at `old`, the tip of `series`. Its
    /// revision.
    fn extend(&self, name: &str, old: &str, series: u64) -> u64 {
        use td_db_types::Value::{Bytes, Text, Uint};
        let g = self.generation.get();
        let tip = self.f.git(&["rev-parse", "HEAD"]);
        let (pack, size) = self.store(Some(old));
        let args = [
            Uint(g + 1),
            Uint(0),
            Text(name),
            Text(old),
            Text(&tip),
            Bytes(&pack),
            Uint(size),
            Bytes(&self.root.0),
            Uint(series),
            // The first one starts a series, named after its generation.
            Uint(if series == 0 { g + 1 } else { series }),
        ];
        self.calls(&[("advance", &[Uint(g)]), ("extend", &args)]);
        self.generation.set(g + 1);
        g + 1
    }

    fn tree(&self, commit: &str) -> String {
        self.f.git(&["rev-parse", &format!("{commit}^{{tree}}")])
    }

    /// Commit a file on a new local branch `my/…` at `on`.
    fn commit(&self, topic: &str, on: &str) -> String {
        let file = format!("{}.rs", topic.replace("refs/heads/work/", ""));
        self.f.git(&["checkout", "-q", "-b", &local(topic), on]);
        fs::write(self.f.scratch.join(&file), "text\n").unwrap();
        self.f.git(&["add", &file]);
        self.f
            .git(&["commit", "-q", "-m", &format!("{file}: text")]);
        self.f.git(&["rev-parse", "HEAD"])
    }

    fn migrate(mut self) -> (Fixture, String) {
        let steps = support::migration_steps(Self::VERSION, &[]);
        assert_eq!(self.f.db.migrate(&[]), steps);
        (self.f, self.base)
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_from_before_stacks_keeps_any_name_it_has() {
    const NAME: &str = "refs/heads/td-forge/on/old";
    let old = Old::new();
    old.publish(NAME);
    old.f.git(&["checkout", "-q", "-b", "grown"]);
    let (mut at, mut series) = (old.base.clone(), 0);
    for n in 0..SERIES {
        fs::write(old.f.scratch.join("grown.txt"), format!("old {n}\n")).unwrap();
        old.f.git(&["add", "grown.txt"]);
        old.f.git(&["commit", "-q", "-m", &format!("old {n}")]);
        let g = old.extend(NAME, &at, series);
        at = old.f.git(&["rev-parse", "HEAD"]);
        series = if series == 0 { g } else { series };
    }
    let (f, _) = old.migrate();
    let grant = ["alpha", "0", "refs/heads/", "trusted-sha1"];
    f.run(&[&["set-agent", "repo"], &grant[..]].concat());
    whole(&f);
    for n in SERIES..SERIES + 3 {
        grow(&f, NAME, n);
    }
    whole(&f);
}

#[test]
#[ignore = "requires host Git"]
fn work_that_is_under_way_goes_on_after_the_upgrade() {
    use td_db_types::Value::{Bool, Bytes, Text, Uint};
    const ASKED: &str = "refs/heads/work/asked";
    const LATER: &str = "refs/heads/work/later";
    let old = Old::new();
    let (epoch, base) = (old.epoch, old.base.clone());
    // Two PRs in a group whose check runs, one on top of the first, one that
    // a reviewer has taken and one that the owner put off.
    let mut made = Vec::new();
    for (n, topic, on) in [
        (1, LOWER, base.clone()),
        (2, OTHER, base.clone()),
        (3, UPPER, local(LOWER)),
        (4, ASKED, base.clone()),
        (5, LATER, base.clone()),
    ] {
        old.publish(topic);
        let tip = old.commit(topic, &on);
        let revision = old.extend(topic, &base, 0);
        let (ticket, context) = ([n; 32], [0x10 + n; 32]);
        old.call(
            "prepare",
            &[
                Text(topic),
                Uint(revision),
                Text(&tip),
                Uint(0),
                Bytes(&ticket),
                Bytes(&epoch),
                Text(&tip),
                Text(&base),
                Text(&tip),
                Text(&old.tree(&tip)),
                Bytes(WHO.as_bytes()),
                Uint(0),
                Uint(1),
                Bytes(&context),
                Text(&base),
                Uint(1),
                Bool(true),
            ],
        );
        made.push((topic, tip, revision, ticket));
    }
    let [lower, other, _, asked, later] = made.first_chunk::<5>().unwrap();
    old.f.git(&["checkout", "-q", "-b", "both", &local(LOWER)]);
    old.f.git(&["cherry-pick", &local(OTHER)]);
    let (one, two) = (old.tree(&lower.1), old.tree("HEAD"));
    let mut hash = Sha256::new();
    hash.update(b"td-forge group v1\0");
    let bytes: Vec<u8> = (0..two.len() / 2)
        .map(|i| u8::from_str_radix(two.get(2 * i..2 * i + 2).unwrap(), 16).unwrap())
        .collect();
    hash.update(&bytes);
    hash.update(&lower.3);
    hash.update(&other.3);
    let key = hash.finalize();
    for (n, (topic, _, _, ticket)) in [(1, lower), (2, other)] {
        old.call(
            "stand",
            &[
                Bytes(&[0x20 + n; 32]),
                Bytes(ticket),
                Text(topic),
                Bytes(&epoch),
                Text("operator"),
                Uint(n.into()),
                Bytes(&old.root.0),
                Uint(old.root.1),
                Uint(1),
                Bytes(ticket),
            ],
        );
    }
    let job = [0x30; 32];
    let join = |n: u8, ticket, tree| {
        [
            Bytes(&key),
            Uint(n.into()),
            Bytes(ticket),
            Bytes(if n == 1 { &[0x21; 32] } else { &[0x22; 32] }),
            Text(tree),
        ]
    };
    old.calls(&[
        (
            "open_group",
            &[
                Bytes(&key),
                Uint(other.2),
                Uint(1),
                Text(&base),
                Uint(2),
                Uint(1),
            ],
        ),
        ("join_group", &join(1, &lower.3, &one)),
        ("join_group", &join(2, &other.3, &two)),
        (
            "claim_check",
            &[
                Bytes(&job),
                Bytes(&other.3),
                Bytes(&epoch),
                Bytes(&[0xaa; 32]),
                Text("full"),
                Bytes(&key),
                Uint(0),
                Bytes(&[0; 32]),
                Uint(0),
                Bytes(&[0; 32]),
                Text("unchecked"),
                Bytes(&[0x22; 32]),
            ],
        ),
    ]);
    let ask = [
        Text(ASKED),
        Uint(asked.2),
        Text(&asked.1),
        Text("operator"),
        Bool(true),
        Uint(0),
        Uint(1),
    ];
    old.call("ask_review", &ask);
    old.call("reviewer_asks", &[Text("critic"), Uint(1)]);
    let take = [
        Bytes(&asked.3),
        Bytes(&epoch),
        Text("critic"),
        Uint(0),
        Uint(0),
        Uint(1),
        Uint(u64::MAX / 2),
    ];
    old.call("take_review", &take);
    let put_off = [
        Text(LATER),
        Uint(later.2),
        Text(&later.1),
        Uint(0),
        Text("deferred"),
    ];
    old.call("mark_review", &put_off);
    let tickets = [&lower.3, &other.3].map(|t| hex(t));

    let world = old.migrate();
    let line = group::Line::on(world);
    let grant = ["alpha", "0", "refs/heads/", "trusted-sha1"];
    line.f.run(&[&["set-agent", "repo"], &grant[..]].concat());
    let pile = Pile { line };
    // Nothing that was prepared or runs is begun anew.
    let said = pile.prepare();
    assert_eq!(said, [("prepared".to_owned(), UPPER.to_owned())]);
    assert_eq!([LOWER, OTHER].map(|t| pile.ticket(t)), tickets);
    assert_eq!(pile.state(UPPER), "stacked");
    assert_eq!(pile.own(UPPER), ["upper.rs: text"]);
    assert_eq!(pile.said(LATER), "deferred");
    for topic in [LOWER, OTHER] {
        opinion::review_on(&pile.f, topic, "approve", "");
    }
    assert_eq!(named(&pile.check("pass")), Some(ASKED));
    // The check ends after the upgrade and covers both.
    pile.f
        .run(&["complete-check", "repo", &hex(&job), "pass", EVIDENCE]);
    assert_eq!(pile.line.land(), [LOWER, OTHER]);
    assert_eq!(pile.trees(), [one, two]);
    assert_eq!(pile.own(UPPER), ["upper.rs: text"]);
    // The reviewer's work is offered again, once it asks.
    let (offer, _) = offered(&pile, "critic").unwrap();
    assert_eq!(offer.first().map(String::as_str), Some(ASKED));
    answers(&pile, "critic", &offer, "approve");
    whole(&pile.f);
}

/// A stack of three as an export and its import leave it.
fn restored() -> Pile {
    let mut pile = Pile::two("candidate");
    pile.start(TOP, &local(UPPER));
    pile.push(TOP, "a/top.rs", "top\n");
    pile.prepare();
    let root = pile.f.scratch.path().to_owned();
    pile.line.f.db.restore(&root);
    // An agent's access ends with a restore.
    let grant = ["alpha", "2", "refs/heads/", "trusted-sha1"];
    pile.f.run(&[&["set-agent", "repo"], &grant[..]].concat());
    // The packs of what has not landed are not kept: nothing reads them
    // again, since each candidate is from before the restore.
    for topic in [LOWER, UPPER, TOP] {
        assert_eq!(pile.state(topic), "stale");
        undecidable(&pile, topic);
    }
    pile
}

#[test]
#[ignore = "requires host Git"]
fn a_restored_stack_is_prepared_again_and_lands() {
    let pile = restored();
    pile.prepare();
    for (topic, own) in [(UPPER, "a/upper.rs: upper"), (TOP, "a/top.rs: top")] {
        assert_eq!(pile.state(topic), "stacked");
        assert_eq!(pile.own(topic), [own]);
        assert!(pile.page(topic).contains(own));
    }
    for topic in [LOWER, UPPER, TOP] {
        pile.land(topic);
        pile.prepare();
    }
    whole(&pile.f);
}

/// Packs of a branch, as they were stored.
struct Stored(Vec<(std::path::PathBuf, Vec<u8>)>);

impl Stored {
    /// Those that `then` adds.
    fn by(pile: &Pile, then: impl FnOnce()) -> Self {
        let root = pile.f.scratch.path().to_owned();
        let before = packs(&root);
        then();
        let new = packs(&root).into_iter().filter(|p| !before.contains(p));
        let new: Vec<_> = new.map(|p| (p.clone(), fs::read(p).unwrap())).collect();
        assert!(!new.is_empty());
        Self(new)
    }

    fn write(&self, bytes: impl Fn(&[u8]) -> Vec<u8>) {
        for (path, stored) in &self.0 {
            fs::remove_file(path).unwrap();
            fs::write(path, bytes(stored)).unwrap();
        }
    }

    fn spoil(&self) {
        self.write(|b| vec![0; b.len()]);
    }

    fn mend(&self) {
        self.write(<[u8]>::to_vec);
    }
}

/// A pass of the loop, and what it reports.
fn reported(pile: &Pile) -> (String, String) {
    let out = pile.f.command(PREPARE).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let [said, log] = [out.stdout, out.stderr].map(|b| String::from_utf8(b).unwrap());
    (said, log)
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_that_cannot_be_read_holds_up_no_other_stack() {
    let pile = Pile::new("branch");
    pile.start(LOWER, &pile.base);
    let stored = Stored::by(&pile, || {
        pile.push(LOWER, "a/lower.rs", "lower\n");
    });
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.start(OTHER, &pile.base);
    pile.push(OTHER, "a/other.rs", "other\n");
    stored.spoil();
    let (said, log) = reported(&pile);
    assert!(said.starts_with(&format!("prepared {OTHER} ")), "{said}");
    assert_eq!(said.lines().count(), 1, "{said}");
    let says = format!("td-forge: cannot read {LOWER}: ");
    assert_eq!(log.matches(&says).count(), 1, "{log}");
    assert_eq!(pile.state(LOWER), "unprepared");
    pile.land(OTHER);
    stored.mend();
    pile.prepare();
    assert_eq!(pile.state(LOWER), "unchecked");
    assert_eq!(pile.own(UPPER), ["a/upper.rs: upper"]);
    // The same where the forge had looked at the push before.
    stored.spoil();
    advance(&pile);
    let (said, log) = reported(&pile);
    assert!(said.starts_with(&format!("unreadable {LOWER} ")), "{said}");
    assert_eq!(log.matches(&says).count(), 1, "{log}");
    advance(&pile);
    stored.mend();
    pile.prepare();
    assert_eq!(pile.state(UPPER), "stacked");
}

#[test]
#[ignore = "requires host Git"]
fn decided_pushes_are_looked_at_last_and_a_few_at_a_time() {
    let pile = Pile::new("branch");
    let stored = Stored::by(&pile, || {
        for n in 0..6 {
            let topic = format!("refs/heads/work/put-off{n}");
            pile.start(&topic, &pile.base);
            pile.push(&topic, &format!("a/{n}.rs"), "text\n");
            let pin = pin_on(&pile.f, &topic);
            pile.f
                .run(&["mark-review", "repo", &topic, &pin, "0", "deferred"]);
        }
    });
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/lower.rs", "lower\n");
    stored.spoil();
    let (said, log) = reported(&pile);
    assert!(said.starts_with(&format!("prepared {LOWER} ")), "{said}");
    assert_eq!(log.matches("cannot read").count(), 6, "{log}");
    // Each was tried once. From then on nothing waits for them.
    advance(&pile);
    let (_, log) = reported(&pile);
    assert_eq!(log.matches("cannot read").count(), 4, "{log}");
}

#[test]
#[ignore = "requires host Git"]
fn a_restored_stack_is_reviewed_and_checked_and_lands() {
    let pile = restored();
    pile.prepare();
    let main = pile.main();
    for topic in [UPPER, TOP] {
        let line = format!("review-bundle td.git {topic} {} {main}", pile.tip(topic));
        let mut ask = pile
            .f
            .command(&["ssh-reviewer", "repo", "td.git", "critic"]);
        let out = ask.env("SSH_ORIGINAL_COMMAND", line).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let head = format!("\n{} ", pile.result(topic));
        assert!(String::from_utf8_lossy(&out.stdout).contains(&head));
    }
    let all = [LOWER, UPPER, TOP];
    approved(&pile, &all);
    assert_eq!(named(&pile.check("pass")), Some(TOP));
    assert_eq!(pile.line.land(), all);
    whole(&pile.f);
}

#[test]
#[ignore = "requires host Git"]
fn what_a_branch_let_go_of_before_the_upgrade_is_not_its_own_again() {
    let old = Old::new();
    old.f.git(&["branch", "work"]);
    old.publish(LOWER);
    old.publish(UPPER);
    let tip = old.commit(LOWER, &old.base);
    old.extend(LOWER, &old.base, 0);
    old.commit(UPPER, &local(LOWER));
    old.extend(UPPER, &old.base, 0);
    old.replace(LOWER, &tip, true);
    let line = group::Line::on(old.migrate());
    let grant = ["alpha", "0", "refs/heads/", "trusted-sha1"];
    line.f.run(&[&["set-agent", "repo"], &grant[..]].concat());
    let pile = Pile { line };
    let both = ["lower.rs: text", "upper.rs: text"];
    pile.prepare();
    assert_eq!(pile.own(UPPER), both);
    // Nor by what it is pushed with next, open or landed.
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "other.rs", "other\n");
    pile.prepare();
    assert_eq!(pile.own(UPPER), both);
    pile.land(LOWER);
    pile.prepare();
    assert_eq!(pile.own(UPPER), both);
    pile.land(UPPER);
    whole(&pile.f);
}

#[test]
#[ignore = "requires host Git"]
fn a_stack_lands_while_main_begins_a_new_series() {
    const LONG: &str = "refs/heads/work/long";
    let pile = Pile::new("candidate");
    let f = &pile.f;
    // Main takes this branch's increments over.
    f.git(&["checkout", "-q", "-b", "long", &pile.base]);
    for n in 0..SERIES - 2 {
        grow(f, LONG, n);
    }
    f.git(&["checkout", "-q", "work"]);
    f.run(&["set-main", "repo", LONG, &pile.main(), "why"]);
    let mut at = pile.main();
    let topics = [LOWER, UPPER, TOP, OTHER];
    for (n, topic) in topics.iter().enumerate() {
        pile.start(topic, &at);
        at = pile.push(topic, &format!("a/n{n}.rs"), "text\n");
    }
    pile.prepare();
    for (n, topic) in topics.iter().enumerate() {
        for above in topics.iter().skip(n) {
            let place = topics.iter().position(|t| t == above).unwrap();
            assert_eq!(pile.own(above), [format!("a/n{place}.rs: text")]);
        }
        pile.land(topic);
        assert!(pile.prepare().is_empty(), "{topic}");
        whole(f);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_past_push_that_cannot_be_read_counts_by_its_tip() {
    let pile = Pile::new("candidate");
    pile.start(UPPER, &pile.base);
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.start(TOP, &pile.base);
    pile.push(TOP, "a/top.rs", "top\n");
    pile.prepare();
    stands(&pile, UPPER);
    stands(&pile, TOP);
    pile.start(LOWER, &local(UPPER));
    let stored = Stored::by(&pile, || {
        pile.push(LOWER, "a/lower.rs", "lower\n");
    });
    moves::close(&pile, LOWER);
    stored.spoil();
    let tip = pile.tip(LOWER);
    pile.start(UPPER, &tip);
    pile.push(UPPER, "a/more.rs", "more\n");
    pile.push(TOP, "a/on.rs", "on\n");
    pile.start(OTHER, &pile.base);
    pile.push(OTHER, "a/other.rs", "other\n");
    let (said, log) = reported(&pile);
    let says = format!("td-forge: cannot read {LOWER}: ");
    assert_eq!(log.matches(&says).count(), 1, "{log}");
    // It holds up nobody, but its own commit is known.
    for topic in [UPPER, TOP, OTHER] {
        assert!(said.contains(&format!("prepared {topic} ")), "{said}");
    }
    assert_eq!(moves::place(&pile, UPPER), "held");
    assert_eq!(moves::took(&pile), [format!("{tip} {LOWER}")]);
    assert_ne!(moves::place(&pile, TOP), "held");
    // It is not read again.
    advance(&pile);
    let (_, log) = reported(&pile);
    assert!(!log.contains(&says), "{log}");
}

impl Old {
    /// Prepare all of a push on main and approve it.
    fn approve(&self, name: &str, revision: u64, tip: &str) -> [u8; 32] {
        use td_db_types::Value::{Bool, Bytes, Text, Uint};
        let ticket = [revision as u8; 32];
        let args = [
            Text(name),
            Uint(revision),
            Text(tip),
            Uint(0),
            Bytes(&ticket),
            Bytes(&self.epoch),
            Text(tip),
            Text(&self.base),
            Text(tip),
            Text(tip),
            Bytes(b"S <s@example.test> 1 +0000"),
            Uint(0),
            Uint(1),
            Bytes(&[4; 32]),
            Text(&self.base),
            Uint(1),
            Bool(true),
        ];
        self.call("prepare", &args);
        let args = [
            Bytes(&ticket),
            Bytes(&ticket),
            Text(name),
            Bytes(&self.epoch),
            Text("operator"),
            Uint(1),
            Bytes(&[6; 32]),
            Uint(1),
            Uint(1),
            Bytes(&ticket),
        ];
        self.call("stand", &args);
        ticket
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_approval_from_before_the_upgrade_covers_what_its_page_showed() {
    // The upper PR's page showed both commits, unless it had not been pushed
    // with the lower one's then.
    for (pushed, place) in [(true, false), (false, true)] {
        let old = Old::new();
        old.f.git(&["branch", "work"]);
        old.publish(LOWER);
        old.publish(UPPER);
        let lower = old.commit(LOWER, &old.base);
        old.extend(LOWER, &old.base, 0);
        let mut tip = old.commit(UPPER, if pushed { &lower } else { &old.base });
        let first = old.extend(UPPER, &old.base, 0);
        old.approve(UPPER, first, &tip);
        if !pushed {
            old.replace(UPPER, &tip, true);
            old.f.git(&["checkout", "-q", "-B", &local(UPPER), &lower]);
            fs::write(old.f.scratch.join("upper.rs"), "text\n").unwrap();
            old.f.git(&["add", "upper.rs"]);
            old.f.git(&["commit", "-q", "-m", "upper.rs: text"]);
            old.extend(UPPER, &old.base, 0);
            tip = old.f.git(&["rev-parse", "HEAD"]);
        }
        let line = group::Line::on(old.migrate());
        let grant = ["alpha", "0", "refs/heads/", "trusted-sha1"];
        line.f.run(&[&["set-agent", "repo"], &grant[..]].concat());
        let pile = Pile { line };
        assert_eq!(pile.tip(UPPER), tip);
        pile.prepare();
        assert_eq!(pile.own(UPPER), ["upper.rs: text"]);
        moves::close(&pile, LOWER);
        pile.prepare();
        assert_eq!(pile.own(UPPER), ["lower.rs: text", "upper.rs: text"]);
        assert_eq!(moves::place(&pile, UPPER) == "held", place, "{pushed}");
    }
}
