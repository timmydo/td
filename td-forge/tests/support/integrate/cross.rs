//! Reviews that count only from another model family than the authors'.
use super::wanted::{stands, stands_of, take, AUTO};
use super::*;

const ON: &[&str] = &["set-cross-review", "repo", "0", "on"];
const WORK: &str = "refs/heads/";

fn family(f: &Fixture, role: &str, name: &str, family: &str) {
    f.run(&["set-family", "repo", role, name, family]);
}

/// Run `git` as this agent does over SSH.
fn by(f: &Fixture, who: &str, args: &[&str]) {
    let out = channel(f.scratch.path(), f.db.run(), &f.scratch.join("repo"))
        .env("TD_TEST_AGENT", who)
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{who} {args:?}: {err}");
}

/// Commit a file to the checkout and push that to `topic` as `who`.
fn commit_by(f: &Fixture, who: &str, topic: &str, file: &str, text: &str) {
    fs::write(f.scratch.join(file), text).unwrap();
    f.git(&["add", file]);
    f.git(&["commit", "-q", "-m", &format!("{file}: {text}")]);
    push_by(f, who, topic);
}

fn push_by(f: &Fixture, who: &str, topic: &str) {
    by(
        f,
        who,
        &["push", "-q", "host:td.git", &format!("+HEAD:{topic}")],
    );
}

/// Agents alpha (google) and beta (openai), a reviewer of each of three
/// families that asked for work, and the rule in force. The forge asks for
/// each review by itself.
fn families() -> (Fixture, String) {
    let (f, base) = world("branch", RULES);
    f.run(&["set-agent", "repo", "alpha", "1", WORK, "trusted-sha1"]);
    f.run(&["set-agent", "repo", "beta", "0", WORK, "trusted-sha1"]);
    for (role, name, of) in [
        ("agent", "alpha", "google"),
        ("agent", "beta", "openai"),
        ("reviewer", "critic", "google"),
        ("reviewer", "second", "openai"),
        ("reviewer", "third", "anthropic"),
    ] {
        family(&f, role, name, of);
        if role == "reviewer" {
            assert_eq!(take(&f, name), None);
        }
    }
    f.run(ON);
    f.run(AUTO);
    (f, base)
}

/// The same with a PR of alpha's that is approved and passed its checks.
fn by_alpha() -> (Fixture, String, Plan) {
    let (f, base) = families();
    commit_by(&f, "alpha", TOPIC, "a/x.rs", &lines("a/x.rs", 10));
    let p = passed(&f);
    (f, base, p)
}

fn passed(f: &Fixture) -> Plan {
    let p = ready(f);
    if standing(f).is_empty() {
        stand(f, &p);
    }
    f.run(LAND);
    p.pass(f, &pin(f), 0);
    p
}

fn approves(f: &Fixture, name: &str) {
    assert!(posted(f, name, &line(f, "approve"), ""), "{name}");
}

/// What `reviews` says that the newest push lacks.
fn lacks(f: &Fixture) -> String {
    let said = reviews(f);
    let line = said
        .lines()
        .find_map(|l| l.strip_prefix("Not reviewed enough; "));
    line.unwrap_or_default().to_owned()
}

const NOT_GOOGLE: &str = "it needs a review by another model family than google";
const NOT_OPENAI: &str = "it needs a review by another model family than openai";
const TWO: &str = "it needs reviews by two different model families";

#[test]
#[ignore = "requires host Git"]
fn a_review_of_the_author_s_family_is_not_offered_and_allows_nothing() {
    let (f, _, _) = by_alpha();
    assert_eq!((&*lacks(&f), &*stands(&f)), (NOT_GOOGLE, "wanted"));
    assert_eq!(take(&f, "critic"), None);
    // Nor does one count that it gives unasked.
    approves(&f, "critic");
    assert_eq!((&*lacks(&f), &*stands(&f)), (NOT_GOOGLE, "wanted"));
    assert!(!lands(&f));
    // What a reviewer says of its model changes nothing.
    let other = line(&f, "approve").replace("neon-1", "openai/gpt");
    assert!(posted(&f, "critic", &other, ""));
    assert!(!lands(&f));
    // Without a family it is offered nothing, and allows nothing either.
    assert_eq!(take(&f, "stranger"), None);
    approves(&f, "stranger");
    assert!(!lands(&f));
    assert!(take(&f, "second").is_some());
    assert_eq!(stands(&f), "reviewing");
    approves(&f, "second");
    assert_eq!((&*lacks(&f), &*stands(&f)), ("", "none"));
    // Nor is it offered what the owner wants another review of.
    f.run(&["review-request", "repo", TOPIC]);
    assert_eq!(take(&f, "critic"), None);
    assert!(take(&f, "third").is_some());
    approves(&f, "third");
    assert!(lands(&f));
}

#[test]
#[ignore = "requires host Git"]
fn a_wait_of_any_family_still_blocks() {
    for name in ["critic", "stranger"] {
        let (f, _, _) = by_alpha();
        approves(&f, "second");
        assert!(posted(&f, name, &line(&f, "wait"), "Fix it."));
        assert!(!lands(&f), "{name}");
        let said = agent_says(&f, "checks td.git");
        assert!(said.contains("Waiting for a fix"), "{said}");
        approves(&f, name);
        assert!(lands(&f), "{name}");
    }
}

fn agent_says(f: &Fixture, request: &str) -> String {
    let out = f
        .command(&["ssh", "repo", "td.git", "alpha"])
        .env("SSH_ORIGINAL_COMMAND", request)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
#[ignore = "requires host Git"]
fn unknown_and_mixed_authors_need_reviews_of_two_families() {
    type Write = fn(&Fixture);
    let cases: &[(&str, Write)] = &[
        ("an agent without a family", |f| {
            family(f, "agent", "alpha", "-");
            commit_by(f, "alpha", TOPIC, "a/x.rs", "one\n");
        }),
        ("the owner", |f| edit(f, "a/x.rs", "one\n")),
        ("the owner on top of an agent's", |f| {
            commit_by(f, "alpha", TOPIC, "a/x.rs", "one\n");
            edit(f, "a/x.rs", "two\n");
        }),
        ("two agents", |f| {
            commit_by(f, "alpha", TOPIC, "a/x.rs", "one\n");
            commit_by(f, "beta", TOPIC, "a/x.rs", "two\n");
        }),
        // Its commits are all of the last push, but what they say is not.
        ("one who amends what another wrote", |f| {
            commit_by(f, "alpha", TOPIC, "a/x.rs", "one\n");
            f.git(&["commit", "-q", "--amend", "-m", "amended"]);
            push_by(f, "beta", TOPIC);
        }),
    ];
    for (name, write) in cases {
        let (f, _) = families();
        write(&f);
        passed(&f);
        assert_eq!((&*lacks(&f), &*stands(&f)), (TWO, "wanted"), "{name}");
        assert!(take(&f, "critic").is_some(), "{name}");
        approves(&f, "critic");
        // The same request goes on for the second one, and not to the first.
        let now = (lacks(&f), stands(&f));
        assert_eq!((&*now.0, &*now.1), (NOT_GOOGLE, "wanted"), "{name}");
        assert!(!lands(&f), "{name}");
        assert_eq!(take(&f, "critic"), None, "{name}");
        assert!(take(&f, "second").is_some(), "{name}");
        approves(&f, "second");
        assert_eq!((&*lacks(&f), &*stands(&f)), ("", "none"), "{name}");
        assert!(lands(&f), "{name}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn several_agents_of_one_family_are_one_author() {
    let (f, _) = families();
    family(&f, "agent", "beta", "google");
    commit_by(&f, "alpha", TOPIC, "a/x.rs", "one\n");
    commit_by(&f, "beta", TOPIC, "a/x.rs", "two\n");
    passed(&f);
    assert_eq!(lacks(&f), NOT_GOOGLE);
    approves(&f, "second");
    assert!(lands(&f));
}

/// A branch's name is used again once its PR landed or was removed.
#[test]
#[ignore = "requires host Git"]
fn only_the_authors_of_the_present_pr_count() {
    for landed in [true, false] {
        let (f, base, _) = by_alpha();
        if landed {
            approves(&f, "second");
            assert!(lands(&f));
        } else {
            by(
                &f,
                "alpha",
                &["push", "-q", "host:td.git", &format!(":{TOPIC}")],
            );
            f.git(&["reset", "-q", "--hard", &base]);
        }
        commit_by(&f, "beta", TOPIC, "b/y.rs", "other\n");
        passed(&f);
        assert_eq!(lacks(&f), NOT_OPENAI, "{landed}");
        assert!(take(&f, "critic").is_some());
        approves(&f, "critic");
        assert!(lands(&f), "{landed}");
    }
}

/// Commits that another branch held first have its authors too, and those of
/// an open PR below have none here.
#[test]
#[ignore = "requires host Git"]
fn commits_keep_who_first_pushed_them() {
    const LOWER: &str = "refs/heads/work/lower";
    for from in ["refs/heads/draft/mine", LOWER] {
        let (f, _) = families();
        commit_by(&f, "alpha", from, "a/x.rs", "one\n");
        f.git(&["commit", "-q", "--amend", "-m", "amended"]);
        push_by(&f, "beta", from);
        f.run(PREPARE);
        commit_by(&f, "beta", TOPIC, "b/y.rs", "two\n");
        f.run(PREPARE);
        if from == LOWER {
            // It is alpha's PR too, and has only beta's commit on top.
            assert_eq!(lacks(&f), NOT_OPENAI);
            let said = f.run(&["reviews", "repo", LOWER]);
            assert!(said.contains(TWO), "{said}");
            // Closed, its commits are of this one.
            by(
                &f,
                "beta",
                &["push", "-q", "host:td.git", &format!(":{LOWER}")],
            );
            f.run(PREPARE);
        }
        assert_eq!(lacks(&f), TWO, "{from}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_without_a_suitable_reviewer_says_which_family_it_lacks() {
    let (f, _) = world("branch", RULES);
    family(&f, "agent", "alpha", "google");
    family(&f, "reviewer", "critic", "google");
    assert_eq!(take(&f, "critic"), None);
    f.run(ON);
    f.run(AUTO);
    commit_by(&f, "alpha", TOPIC, "a/x.rs", "one\n");
    let p = ready(&f);
    // Its one reviewer is online, and no help.
    assert_eq!((&*lacks(&f), &*stands(&f)), (NOT_GOOGLE, "offline"));
    let says = |want: &str| {
        for page in [pr(&f, &p), view(&f, "")] {
            assert!(visible(&page).contains(want), "{want}: {page}");
        }
        let said = agent_says(&f, "checks td.git");
        assert!(said.contains(want), "{want}: {said}");
    };
    says(NOT_GOOGLE);
    stand(&f, &p);
    f.run(LAND);
    says(NOT_GOOGLE);
    p.pass(&f, &pin(&f), 0);
    says(NOT_GOOGLE);
    for said in [
        agent_says(&f, "approvals td.git"),
        agent_says(&f, &format!("reviews td.git {TOPIC}")),
    ] {
        assert!(said.contains(NOT_GOOGLE), "{said}");
    }
    assert!(!lands(&f));
    // Without a reason the form comes again, and still says what it skips.
    {
        let (_service, site) = crate::inbox::integrate::review::sessions::issues::site(&f);
        let page = site.get(&format!("pr={}", p.ticket), 200);
        let again = site.post(&format!("{}&text=+", form(&page, "accept")), 422);
        assert!(again.contains("Accept without that review"), "{again}");
    }
    // The owner can accept it as it is, which a later review does not need.
    super::remarks::accept::accepted(&f, TOPIC);
    assert_eq!(lacks(&f), "");
    assert!(lands(&f));
    // Its findings are none: no issue is made of them.
    assert_eq!(f.run(&["issues", "repo"]), "");
    // Or land another by hand.
    commit_by(&f, "alpha", TOPIC, "a/x.rs", "two\n");
    let p = ready(&f);
    p.pass(&f, &pin(&f), 0);
    let page = pr(&f, &p);
    assert!(page.contains("name=\"approve-land\""), "{page}");
    assert!(visible(&page).contains(NOT_GOOGLE), "{page}");
}

#[test]
#[ignore = "requires host Git"]
fn with_the_switch_off_any_one_review_allows() {
    let (f, _) = world("branch", RULES);
    let show = ["cross-review", "repo"];
    assert_eq!(f.run(&show), "0 off - 0\n");
    for bad in [
        &["set-cross-review", "repo", "0", "off"][..],
        &["set-cross-review", "repo", "1", "on"],
        &["set-cross-review", "repo", "0", "yes"],
        &["set-family", "repo", "agent", "alpha", "Google"],
        &["set-family", "repo", "builder", "alpha", "google"],
        &["set-family", "repo", "agent", "../x", "google"],
        &["set-family", "repo", "agent", "alpha"],
        &["families", "repo", "extra"],
    ] {
        f.reject(bad);
    }
    f.run(AUTO);
    family(&f, "agent", "alpha", "google");
    family(&f, "reviewer", "critic", "google");
    commit_by(&f, "alpha", TOPIC, "a/x.rs", "one\n");
    passed(&f);
    assert!(take(&f, "critic").is_some());
    approves(&f, "critic");
    assert_eq!((&*lacks(&f), &*stands(&f)), ("", "none"));
    // On, the same review allows nothing, and off again it does.
    let said = f.run(ON);
    assert_eq!(
        said,
        "no reviewer has another family than google: open PRs by its agents wait\n\
         no two reviewers have different families: a PR whose authors are unknown or mixed waits\n"
    );
    assert!(f.run(&show).starts_with("1 on operator "));
    assert!(!lands(&f));
    assert_eq!(lacks(&f), NOT_GOOGLE);
    assert_eq!(f.run(&["set-cross-review", "repo", "1", "off"]), "");
    assert!(lands(&f));
}

#[test]
#[ignore = "requires host Git"]
fn a_family_counts_from_when_it_is_changed() {
    let (f, _, _) = by_alpha();
    approves(&f, "critic");
    assert_eq!(lacks(&f), NOT_GOOGLE);
    // The author's, to another that the review is not of, and away.
    family(&f, "agent", "alpha", "openai");
    assert_eq!(lacks(&f), "");
    family(&f, "agent", "alpha", "-");
    assert_eq!(lacks(&f), NOT_GOOGLE);
    approves(&f, "second");
    assert_eq!(lacks(&f), "");
    // The reviewer's: two of one family are one.
    family(&f, "reviewer", "second", "google");
    assert_eq!(lacks(&f), NOT_GOOGLE);
    assert!(!lands(&f));
    // Gone, it allows nothing, and the other is left.
    family(&f, "reviewer", "second", "-");
    family(&f, "agent", "alpha", "anthropic");
    assert_eq!(lacks(&f), "");
    assert!(lands(&f));
}

#[test]
#[ignore = "requires host Git"]
fn everyone_reads_the_families_and_the_operator_what_waits() {
    let (f, _) = world("branch", RULES);
    f.run(&["set-agent", "repo", "beta", "0", WORK, "trusted-sha1"]);
    family(&f, "agent", "beta", "openai");
    // One that is mistyped or still to come is taken, and said to be unknown.
    assert_eq!(
        f.run(&["set-family", "repo", "reviewer", "later", "google"]),
        "the forge has not heard of reviewer later yet\n"
    );
    assert_eq!(take(&f, "critic"), None);
    let list = "# role name family\n\
                agent alpha -\n\
                agent beta openai\n\
                reviewer critic -\n\
                reviewer later google\n";
    assert_eq!(
        f.run(&["families", "repo"]),
        format!("cross-review off\n{list}")
    );
    commit_by(&f, "alpha", TOPIC, "a/x.rs", "one\n");
    f.run(PREPARE);
    assert_eq!(
        f.run(ON),
        "agent alpha has no family: its open PRs need reviews by two model families\n\
         reviewer critic has no family: its reviews allow nothing\n\
         no two reviewers have different families: a PR whose authors are unknown or mixed waits\n"
    );
    let said = agent_says(&f, "families td.git");
    assert_eq!(said, format!("cross-review on\n{list}"));
    // An agent reads them and changes none.
    for request in ["set-family td.git agent alpha google", "families td.git x"] {
        let mut c = f.command(&["ssh", "repo", "td.git", "alpha"]);
        let out = c.env("SSH_ORIGINAL_COMMAND", request).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{request}");
    }
}

/// The steps of OPERATOR.md, "Give an agent's key another name".
#[test]
#[ignore = "requires host Git"]
fn a_key_moves_to_another_agent_s_name() {
    use crate::inbox::integrate::{issues, keys::key};
    let (f, base, p) = by_alpha();
    let print = || {
        let keys = f.run(&["list-keys", "repo"]);
        keys.split(' ').next().unwrap().to_owned()
    };
    f.run(&["add-key", "repo", "agent", "alpha", &key(1), "box"]);
    issues::file(&f, "other", "One");
    agent_says(&f, "issue-claim td.git 1001 work/topic");
    assert!(f.run(&["issue", "repo", "1001"]).contains("work/topic"));
    let stood = standing(&f);
    // The new name has the old one's grant, then the key.
    f.run(&["set-agent", "repo", "alpha-g", "0", WORK, "trusted-sha1"]);
    family(&f, "agent", "alpha-g", "google");
    f.run(&["remove-key", "repo", &print()]);
    f.run(&["add-key", "repo", "agent", "alpha-g", &key(1), "box"]);
    assert!(f
        .run(&["list-keys", "repo"])
        .contains(" agent alpha-g box "));
    // The PR, its approval and the claim are the branch's: nothing moved.
    assert_eq!(standing(&f), stood);
    assert_eq!(p.ticket, ready(&f).ticket);
    assert!(f.run(&["issue", "repo", "1001"]).contains("work/topic"));
    assert_eq!(lacks(&f), NOT_GOOGLE);
    // The new name goes on with it. Both are its authors, of one family.
    commit_by(&f, "alpha-g", TOPIC, "a/x.rs", "two\n");
    passed(&f);
    assert_eq!(lacks(&f), NOT_GOOGLE);
    // An old name without a family makes its authors unknown.
    family(&f, "agent", "alpha", "-");
    assert_eq!(lacks(&f), TWO);
    family(&f, "agent", "alpha", "google");
    // Turned off, it is their author still, and the PR lands all the same.
    f.run(&["set-agent", "repo", "alpha", "2", WORK, "off"]);
    assert_eq!(lacks(&f), NOT_GOOGLE);
    approves(&f, "second");
    assert!(lands(&f));
    assert_ne!(main_id(&f), base);
}

/// An open PR of a store from before the rule.
#[test]
#[ignore = "requires host Git"]
fn a_store_from_before_the_rule_learns_the_authors() {
    use td_db_client::wire::Arg;
    use td_db_types::Value::{Bool, Bytes, Null, Text, Uint};
    const BEFORE: &[u8] = include_bytes!("../../../schema/forge-v29.tdb");
    let mut f = Fixture {
        db: Database::start_at(29),
        scratch: TempDir::new("forge-cross").unwrap(),
        hands: Hands::default(),
    };
    let (main, tip, other) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let (none, suite) = ([0; 32], [9; 32]);
    let write = |schema, calls: &[(&str, &[td_db_types::Value<'_>])]| {
        let (ready, why) = f.db.abort_as(schema, calls);
        assert!(why.is_none(), "{:?}: {why:?}", calls.first().map(|c| c.0));
        ready
    };
    let ready = write(BEFORE, &[("initialize", &[Text("sha1")])]);
    let epoch = ready.store_epoch;
    for (g, name, tip, agent) in [
        (1, MAIN, &main, false),
        (2, TOPIC, &tip, true),
        (3, OTHER, &other, false),
    ] {
        let pack = [g as u8; 32];
        let publish = [
            Uint(g),
            Uint(0),
            Text(name),
            Text("-"),
            Text(tip),
            Bytes(&pack),
            Uint(1),
            Bool(g > 1),
            Bytes(&none),
            Uint(0),
        ];
        let before = [Uint(g - 1)];
        let pushed = [Uint(g), Text("alpha"), Uint(1), Text(WORK), Bytes(&epoch)];
        let calls: [(&str, &[td_db_types::Value<'_>]); 3] = [
            ("advance", &before),
            ("authorize_push", &pushed),
            ("publish", &publish),
        ];
        let [advance, authorize, publish] = calls;
        match agent {
            true => write(BEFORE, &[advance, authorize, publish]),
            false => write(BEFORE, &[advance, publish]),
        };
        if g == 1 {
            let protect = [Text(&main), Uint(0), Text("topic"), Bytes(&suite)];
            write(BEFORE, &[("protect", &protect)]);
            let grant = [Text("alpha"), Uint(0), Text(WORK), Text("write")];
            let grant = [&grant[..], &[Bytes(&epoch), Uint(1)]].concat();
            write(BEFORE, &[("configure_agent", &grant)]);
            continue;
        }
        let ids = [Text(tip), Text(&main)];
        let args = [
            Arg::Value(Uint(g)),
            Arg::Array(&ids),
            Arg::Value(Text(name)),
            Arg::Value(Bool(true)),
            Arg::Value(Bool(true)),
        ];
        let (_, why) = f.db.abort_args(BEFORE, &[("record_commits", &args)]);
        assert!(why.is_none(), "{why:?}");
    }
    for (n, topic, tip) in [(2_u64, TOPIC, &tip), (3, OTHER, &other)] {
        let prepare = [
            Text(topic),
            Uint(n),
            Text(tip),
            Uint(0),
            Bytes(&[n as u8; 32]),
            Bytes(&epoch),
            Text(tip),
            Text(&main),
            Text(tip),
            Text(tip),
            Bytes(b"who"),
            Uint(0),
            Uint(1),
            Bytes(&suite),
            Text(&main),
            Uint(1),
            Null,
            Null,
        ];
        write(BEFORE, &[("prepare", &prepare)]);
    }
    let asked = f.db.migrate(&[]);
    assert_eq!(asked, support::migration_steps(29, &[]));
    let hex: String = ready.store_id.iter().map(|b| format!("{b:02x}")).collect();
    let root = f.scratch.join("repo");
    for dir in [&root, &root.join(format!("objects-{hex}"))] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    // The update alone stops nothing.
    assert_eq!(f.run(&["cross-review", "repo"]), "0 off - 0\n");
    assert_eq!(lacks(&f), "");
    for (name, of) in [("critic", "google"), ("second", "openai")] {
        assert_eq!(take(&f, name), None);
        family(&f, "reviewer", name, of);
    }
    family(&f, "agent", "alpha", "google");
    f.run(ON);
    // Until its authors are looked up, nobody is offered it.
    assert_eq!(lacks(&f), "the forge still looks up who wrote it");
    f.run(&["review-request", "repo", TOPIC]);
    assert_eq!((take(&f, "critic"), take(&f, "second")), (None, None));
    f.run(PREPARE);
    assert_eq!(lacks(&f), NOT_GOOGLE);
    let said = f.run(&["reviews", "repo", OTHER]);
    assert!(said.contains(TWO), "{said}");
    assert_eq!(
        (take(&f, "critic"), stands_of(&f, TOPIC)),
        (None, "wanted".into())
    );
    assert!(take(&f, "second").is_some());
}

/// Main moved elsewhere: the candidate is another one, of the same authors
/// and under the same reviews.
#[test]
#[ignore = "requires host Git"]
fn a_replay_keeps_its_authors_and_reviews() {
    let (f, base, p) = by_alpha();
    approves(&f, "second");
    land_other(&f, &base, "b/y.rs", "other\n");
    let now = ready(&f);
    assert_ne!(p.ticket, now.ticket);
    assert_eq!((&*lacks(&f), &*stands(&f)), ("", "none"));
    // Its authors are as known as they were.
    family(&f, "reviewer", "second", "google");
    assert_eq!(lacks(&f), NOT_GOOGLE);
    family(&f, "reviewer", "second", "openai");
    // Its checks passed on an older main only.
    assert!(!lands(&f));
    let job = f.claim();
    f.end(job.split(' ').next().unwrap(), "pass", EVIDENCE);
    assert!(lands(&f));
}

/// Who pushed a commit first is found past any number of its later pushes,
/// or is somebody unknown.
#[test]
#[ignore = "requires host Git"]
fn many_pushes_of_a_commit_hide_nobody() {
    use td_db_client::wire::Arg;
    use td_db_types::Value::{self, Bool, Bytes, Null, Text, Uint};
    // How often beta pushed each of its commits, how many it has, and what
    // the PR needs on top of alpha's one: alpha is of its family or not.
    for (times, commits, of, needs) in [
        (63, 5, "google", TWO),
        (63, 5, "openai", NOT_OPENAI),
        (70, 1, "openai", TWO),
    ] {
        let f = Fixture {
            db: Database::start(),
            scratch: TempDir::new("forge-cross").unwrap(),
            hands: Hands::default(),
        };
        let write = |calls: &[(&str, &[Value<'_>])]| {
            let (ready, why) = f.db.abort_as(support::SCHEMA, calls);
            assert!(why.is_none(), "{:?}: {why:?}", calls.first().map(|c| c.0));
            ready
        };
        let ready = write(&[("initialize", &[Text("sha1")])]);
        let (epoch, none, suite) = (ready.store_epoch, [0; 32], [9; 32]);
        let push = |g: u64, who: &str, name: &str, tip: &str| {
            let (before, pack) = ([Uint(g - 1)], [7; 32]);
            let pushed = [Uint(g), Text(who), Uint(1), Text(WORK), Bytes(&epoch)];
            let new = [Uint(g), Uint(0), Text(name), Text("-"), Text(tip)];
            let of = [Bytes(&pack), Uint(1), Bool(g > 1), Bytes(&none), Uint(0)];
            let new = [&new[..], &of[..]].concat();
            let calls: [(&str, &[Value<'_>]); 3] = [
                ("advance", &before),
                ("authorize_push", &pushed),
                ("publish", &new),
            ];
            let [advance, authorize, publish] = calls;
            match g {
                1 => write(&[advance, publish]),
                _ => write(&[authorize, publish, ("skip_push", &[Uint(g)])]),
            };
        };
        let id = |n: u64| format!("{n:040x}");
        let main = id(1);
        push(1, "", MAIN, &main);
        write(&[(
            "protect",
            &[Text(&main), Uint(0), Text("topic"), Bytes(&suite)],
        )]);
        for (who, of) in [("alpha", of), ("beta", "openai")] {
            let grant = [Text(who), Uint(0), Text(WORK), Text("write")];
            let grant = [&grant[..], &[Bytes(&epoch), Uint(1)]].concat();
            write(&[("configure_agent", &grant)]);
            write(&[(
                "set_family",
                &[Text("agent"), Text(who), Text(of), Text("me"), Uint(1)],
            )]);
        }
        // The newest commit has the highest number, and alpha's the lowest.
        let tips: Vec<String> = (0..=commits).rev().map(|n| id(100 + n)).collect();
        // After all its pushes: how the forge stacks PRs is not asked here.
        let g = 1000;
        let tip = tips.first().unwrap();
        push(g, "beta", TOPIC, tip);
        let ids: Vec<_> = tips.iter().chain([&main]).map(|t| Text(t)).collect();
        let args = [
            Arg::Value(Uint(g)),
            Arg::Array(&ids),
            Arg::Value(Text(TOPIC)),
            Arg::Value(Bool(true)),
            Arg::Value(Bool(true)),
        ];
        let (_, why) =
            f.db.abort_args(support::SCHEMA, &[("record_commits", &args)]);
        assert!(why.is_none(), "{why:?}");
        let prepare = [
            Text(TOPIC),
            Uint(g),
            Text(tip),
            Uint(0),
            Bytes(&[2; 32]),
            Bytes(&epoch),
            Text(tip),
            Text(&main),
            Text(tip),
            Text(tip),
            Bytes(b"who"),
            Uint(0),
            Uint(1),
            Bytes(&suite),
            Text(&main),
            Uint(1),
            Null,
            Null,
        ];
        write(&[("prepare", &prepare)]);
        write(&[("take_commits", &[Bytes(&[2; 32])])]);
        let mut g = 2;
        push(g, "alpha", "refs/heads/draft/first", tips.last().unwrap());
        for tip in tips.iter().take(commits as usize) {
            for _ in 0..times {
                g += 1;
                push(g, "beta", &format!("refs/heads/draft/{g}"), tip);
            }
        }
        let hex: String = ready.store_id.iter().map(|b| format!("{b:02x}")).collect();
        let root = f.scratch.join("repo");
        for dir in [&root, &root.join(format!("objects-{hex}"))] {
            fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
        }
        f.run(ON);
        f.run(PREPARE);
        assert_eq!(lacks(&f), needs, "{times} {commits} {of}");
    }
}

/// A branch that an operator made holds what is no agent's, and one that its
/// agent rewrote still is that agent's.
#[test]
#[ignore = "requires host Git"]
fn a_branch_an_operator_made_has_an_unknown_author() {
    const MADE: &str = "refs/heads/work/made";
    let (f, _) = families();
    commit_by(&f, "alpha", TOPIC, "a/x.rs", "one\n");
    f.git(&["checkout", "-q", "--detach"]);
    f.git(&["update-ref", "-d", "refs/heads/work"]);
    commit_by(&f, "alpha", TOPIC, "b/y.rs", "two\n");
    for text in ["three", "four"] {
        f.git(&["commit", "-q", "--amend", "-m", text]);
        push_by(&f, "alpha", TOPIC);
        f.run(PREPARE);
        assert_eq!(lacks(&f), NOT_GOOGLE, "{text}");
    }
    f.git(&["reset", "-q", "--hard", "HEAD~2"]);
    fs::write(f.scratch.join("a/x.rs"), "operator\n").unwrap();
    f.git(&["commit", "-q", "-a", "-m", "the operator's"]);
    f.git(&["update-ref", MADE, "HEAD"]);
    f.git(&["bundle", "create", "-q", "made.bundle", MADE]);
    f.run(&["update-refs", "repo", MADE, "-", "made.bundle"]);
    commit_by(&f, "alpha", MADE, "a/x.rs", "more\n");
    f.run(PREPARE);
    let said = f.run(&["reviews", "repo", MADE]);
    assert!(said.contains(TWO), "{said}");
}
