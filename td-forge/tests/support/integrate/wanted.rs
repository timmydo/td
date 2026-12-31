//! The reviews asked for, and the reviewers that take them.
use super::*;
use td_db_types::Value::{Bytes, Text, Uint};

pub(super) const AUTO: &[&str] = &["set-review-auto", "repo", "0", "on"];
const NEXT: &str = "review-next td.git 0";

/// The branch, tip and main of the review `name` is given, if any.
pub(in super::super) fn take(f: &Fixture, name: &str) -> Option<[String; 3]> {
    take_beside(f, name, &[])
}

/// The same, while `name` still runs the reviews of `live`.
fn take_beside(f: &Fixture, name: &str, live: &[&[String; 3]]) -> Option<[String; 3]> {
    let mut line = NEXT.to_owned();
    for [topic, tip, _] in live {
        line += &format!(" {topic} {tip}");
    }
    let out = ask(f, name, &line, b"");
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    if said == "none\n" {
        return None;
    }
    let (head, prompt) = said.split_once('\n').unwrap();
    let words: Vec<_> = head.split(' ').collect();
    let [wanted, topic, tip, main, result, size] = words.try_into().unwrap();
    assert_eq!((wanted, size.parse()), ("wanted", Ok(prompt.len())));
    assert!(
        prompt.contains(&format!("git diff {main} {result}")),
        "{prompt}"
    );
    Some([topic, tip, main].map(str::to_owned))
}

/// How the review of the branch's push stands, for its author.
pub(super) fn stands(f: &Fixture) -> String {
    let said = reviews(f);
    let head = said.lines().next().unwrap();
    head.rsplit(' ').next().unwrap().to_owned()
}

/// An agent's request: its reply, or why it is refused.
pub(in super::super) fn request(f: &Fixture, actor: &str, topic: &str) -> Result<String, String> {
    let out = f
        .command(&["ssh", "repo", "td.git", actor])
        .env(
            "SSH_ORIGINAL_COMMAND",
            format!("review-request td.git {topic}"),
        )
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = |b| String::from_utf8(b).unwrap();
    if out.status.success() {
        Ok(text(out.stdout))
    } else {
        assert!(out.stdout.is_empty());
        Err(text(out.stderr))
    }
}

fn again(f: &Fixture, n: usize) -> Plan {
    edit(f, "a/x.rs", lines("a/x.rs", n));
    ready(f)
}

#[test]
#[ignore = "requires host Git"]
fn the_operator_turns_asking_on() {
    let (f, _) = world("branch", RULES);
    let show = ["review-auto", "repo"];
    assert_eq!(f.run(&show), "0 off - 0\n");
    for bad in [
        &["set-review-auto", "repo", "0", "off"][..],
        &["set-review-auto", "repo", "1", "on"],
        &["set-review-auto", "repo", "0", "required"],
        &["review-auto", "repo", "extra"],
    ] {
        f.reject(bad);
    }
    f.run(AUTO);
    assert!(f.run(&show).starts_with("1 on operator "));
    f.reject(AUTO);
    f.run(&["set-review-auto", "repo", "1", "off"]);
    assert!(f.run(&show).starts_with("2 off operator "));
}

#[test]
#[ignore = "requires host Git"]
fn each_new_push_is_asked_for_while_asking_is_on() {
    let (f, base) = world("branch", RULES);
    change(&f);
    let p = ready(&f);
    assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "none"));
    // Turned on, it asks for no push from before, on a moved main either.
    f.run(AUTO);
    let main = land_other(&f, &base, "b/y.rs", "other\n");
    assert_ne!(ready(&f).ticket, p.ticket);
    assert_eq!(take(&f, "critic"), None);
    let q = again(&f, 11);
    assert_eq!(stands(&f), "wanted");
    // It is given once, for the commits a review then names.
    let wanted = take(&f, "critic").unwrap();
    assert_eq!(wanted[0], TOPIC);
    assert_eq!(wanted[1], pin(&f).split_once(':').unwrap().1);
    assert_eq!(wanted[2], main);
    assert_eq!((take(&f, "second"), &*stands(&f)), (None, "reviewing"));
    // A push withdraws it, and is asked for itself.
    let old = line(&f, "approve");
    let next = again(&f, 12);
    assert_ne!(next.ticket, q.ticket);
    assert!(!posted(&f, "critic", &old, ""));
    assert_ne!(take(&f, "second").unwrap()[1], wanted[1]);
    assert!(posted(&f, "second", &line(&f, "approve"), ""));
    assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "none"));
    // Off again, it asks for none.
    f.run(&["set-review-auto", "repo", "1", "off"]);
    again(&f, 13);
    assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "none"));
}

#[test]
#[ignore = "requires host Git"]
fn every_round_is_asked_for() {
    for auto in [true, false] {
        let (f, _) = world("branch", RULES);
        if auto {
            f.run(AUTO);
        }
        for n in 10..14 {
            again(&f, n);
            if !auto {
                assert_eq!(take(&f, "critic"), None);
                assert!(request(&f, "alpha", TOPIC).is_ok());
            }
            assert!(take(&f, "critic").is_some(), "{n}");
            review(&f, "wait", "Fix it.");
            assert_eq!(take(&f, "critic"), None);
        }
    }
}

/// An approved branch cannot land without a review, so its review is asked
/// for though the forge asks for none by itself.
#[test]
#[ignore = "requires host Git"]
fn an_approved_branch_always_gets_its_review() {
    let (f, _) = world("branch", RULES);
    change(&f);
    let p = ready(&f);
    f.run(LAND);
    assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "none"));
    stand(&f, &p);
    // Not while it is on hold.
    line::act(&f, "hold-landing", TOPIC);
    f.run(LAND);
    assert_eq!(stands(&f), "none");
    line::act(&f, "release-landing", TOPIC);
    f.run(LAND);
    assert_eq!(stands(&f), "wanted");
    for n in 11..14 {
        assert!(take(&f, "critic").is_some(), "{n}");
        review(&f, "wait", "Fix it.");
        // Asked for once: the reviewer said what it wants.
        f.run(LAND);
        assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "none"));
        again(&f, n);
        assert_eq!(take(&f, "critic"), None);
        f.run(LAND);
    }
    assert!(take(&f, "critic").is_some());
    review(&f, "approve", "");
    assert!(outcome(&f));
}

#[test]
#[ignore = "requires host Git"]
fn an_agent_asks_for_its_own_branch() {
    let (f, _) = world("branch", RULES);
    let bad = ["refs/heads/main", "work/topic", "refs/heads/draft/x", OTHER];
    for topic in bad {
        assert!(request(&f, "alpha", topic).is_err(), "{topic}");
    }
    assert!(request(&f, "alpha", &format!("{TOPIC} extra")).is_err());
    // Nothing is pushed yet.
    assert!(request(&f, "alpha", TOPIC).is_err());
    change(&f);
    f.run(&["set-agent", "repo", "beta", "0", OTHER, "trusted-sha1"]);
    assert!(request(&f, "beta", TOPIC).unwrap_err().contains("access"));
    // Right after a push, before the forge has prepared it.
    let said = |state: &str| Ok(format!("{TOPIC} {state}\n"));
    assert_eq!(request(&f, "alpha", TOPIC), said("offline"));
    assert_eq!(take(&f, "critic"), None);
    ready(&f);
    assert_eq!(request(&f, "alpha", TOPIC), said("wanted"));
    assert!(take(&f, "critic").is_some());
    assert_eq!(request(&f, "alpha", TOPIC), said("reviewing"));
    // It cannot ask until a reviewer says what it wants to hear.
    review(&f, "wait", "Fix it.");
    assert!(request(&f, "alpha", TOPIC)
        .unwrap_err()
        .contains("push one"));
    review(&f, "approve", "");
    assert!(request(&f, "alpha", TOPIC).unwrap_err().contains("already"));
    assert_eq!(take(&f, "critic"), None);
    // The owner can.
    f.run(&["review-request", "repo", TOPIC]);
    assert!(take(&f, "critic").is_some());
    // No reviewer takes what the owner has decided on.
    review(&f, "approve", "");
    f.run(&["review-request", "repo", TOPIC]);
    let of = pin(&f);
    f.run(&["mark-review", "repo", TOPIC, &of, "0", "deferred"]);
    assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "none"));
    assert!(request(&f, "alpha", TOPIC).is_err());
    // Neither key does the other's part.
    for (op, name, line) in [
        (
            "ssh-reviewer",
            "critic",
            format!("review-request td.git {TOPIC}"),
        ),
        ("ssh", "alpha", NEXT.to_owned()),
    ] {
        let mut c = f.command(&[op, "repo", "td.git", name]);
        let out = c.env("SSH_ORIGINAL_COMMAND", line).stdin(Stdio::null());
        assert!(!out.output().unwrap().status.success(), "{op}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_review_that_ends_twice_without_one_failed() {
    let (f, _) = world("branch", RULES);
    f.run(AUTO);
    change(&f);
    let p = ready(&f);
    assert_eq!(stands(&f), "offline");
    let page = visible(&pr(&f, &p));
    assert!(page.contains("no reviewer online"), "{page}");
    // To ask again is to have given up.
    let first = take(&f, "critic");
    assert!(first.is_some() && take(&f, "critic") == first);
    assert_eq!(stands(&f), "reviewing");
    assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "failed"));
    assert_eq!(take(&f, "second"), None);
    assert!(view(&f, "").contains("Review failed"));
    let page = pr(&f, &p);
    assert!(page.contains("failed twice"), "{page}");
    // Asked for once more, it has two runs again.
    done(&f, &form(&page, "ask"));
    let page = pr(&f, &p);
    assert!(page.contains("Review wanted. "), "{page}");
    assert!(!page.contains("name=\"ask\""), "{page}");
    assert!(take(&f, "second").is_some());
    assert!(visible(&pr(&f, &p)).contains("Reviewing"));
    assert!(view(&f, "").contains("<br>Reviewing"));
    assert!(posted(&f, "second", &line(&f, "comment"), "A note."));
    let page = pr(&f, &p);
    assert!(page.contains("Ask for another review"), "{page}");
    // A page from before a push asks for nothing.
    let stale = form(&page, "ask");
    again(&f, 11);
    let before = stands(&f);
    post(&f, &stale, 409);
    post(&f, "ask=x", 400);
    assert_eq!(stands(&f), before);
}

/// A review takes minutes and may ask to wait, a check takes hours.
#[test]
#[ignore = "requires host Git"]
fn a_branch_is_out_of_the_line_while_its_review_runs() {
    let place = |f: &Fixture| standing(f).last().unwrap().clone();
    let (f, _) = world("branch", RULES);
    f.run(AUTO);
    change(&f);
    let p = ready(&f);
    stand(&f, &p);
    p.pass(&f, &pin(&f), 0);
    // Reviewing.
    assert!(take(&f, "critic").is_some());
    assert!(!lands(&f));
    assert_eq!(place(&f), "-");
    assert!(pr(&f, &p).contains("Waiting for its review"));
    let queue = view(&f, "");
    assert!(queue.contains("Waiting for its review") && !queue.contains("in line"));
    // Wanted again: the reviewer gave it up.
    let first = again(&f, 11);
    first.pass(&f, &pin(&f), 0);
    assert_eq!(stands(&f), "wanted");
    assert!(!lands(&f));
    assert_eq!(place(&f), "-");
    review(&f, "comment", "Fine.");
    assert_eq!(place(&f), "1");
    assert!(lands(&f));
    // Nobody online, or two failed runs: it waits, and the page says so.
    for failed in [false, true] {
        let (f, _) = world("branch", RULES);
        f.run(AUTO);
        change(&f);
        let p = ready(&f);
        stand(&f, &p);
        f.run(LAND);
        if failed {
            for _ in 0..3 {
                take(&f, "critic");
            }
        }
        assert_eq!(stands(&f), if failed { "failed" } else { "offline" });
        assert_eq!(place(&f), "-");
        // The queue says so once, whatever else the branch waits for.
        let stands = match failed {
            true => "Review failed",
            false => "Review wanted: no reviewer online",
        };
        let told = |f: &Fixture| visible(&view(f, "")).contains(stands);
        assert!(told(&f));
        p.pass(&f, &pin(&f), 0);
        assert!(!told(&f));
        f.run(&["pause-landing", "repo"]);
        assert!(told(&f));
        f.run(&["resume-landing", "repo"]);
        assert!(!lands(&f));
        let says = if failed {
            "Waiting for an agent's review: it failed twice, ask for another"
        } else {
            "Waiting for an agent's review: no reviewer is connected"
        };
        let page = pr(&f, &p);
        assert!(visible(&page).contains(says), "{page}");
        assert!(visible(&view(&f, "")).contains(says));
        // The owner can still land it by hand.
        done(&f, &form(&page, "approve-land"));
        assert_eq!(main_id(&f), p.tip);
        assert_eq!(recorded(&f), "unreviewed");
    }
}

/// What the store does as time passes, with times of its own.
#[test]
#[ignore = "requires host Git"]
fn a_reviewer_that_is_gone_keeps_nothing() {
    let (f, _) = world("branch", RULES);
    f.run(AUTO);
    change(&f);
    let p = ready(&f);
    let ticket = id32(&p.ticket);
    let old = [Text("fourth"), Uint(0)];
    let first = f.db.txn_as(support::SCHEMA, &[("reviewer_asks", &old)]);
    assert!(first.1);
    let epoch = first.0.store_epoch;
    let main = main_id(&f);
    let call =
        |calls: &[(&str, &[td_db_types::Value<'_>])]| f.db.abort_as(support::SCHEMA, calls).1;
    let chosen = |name, tries, held, now, until| {
        let args = [
            Bytes(&ticket),
            Bytes(&epoch),
            Text(name),
            Uint(tries),
            Uint(held),
            Uint(now),
            Uint(until),
            Text(&main),
            Uint(now),
        ];
        let asks = [Text(name), Uint(now)];
        call(&[("reviewer_asks", &asks), ("take_review", &args)])
    };
    let took = |name, tries, now, until| chosen(name, tries, 0, now, until);
    assert_eq!(took("critic", 0, 1_000, 2_000), None);
    // While one has it no other takes it, and never on an old count.
    assert!(took("second", 1, 1_999, 9_000).is_some());
    assert!(took("second", 0, 2_000, 9_000).is_some());
    // Long past now: it is offered again, and nobody is online.
    assert_eq!(stands(&f), "offline");
    assert!(take(&f, "third").is_some());
    assert_eq!(stands(&f), "reviewing");
    assert!(took("second", 2, 2_000, 9_000).is_some());
    // Nor a push that was reviewed after it was chosen.
    assert!(posted(&f, "third", &line(&f, "approve"), ""));
    f.run(&["review-request", "repo", TOPIC]);
    assert!(chosen("second", 0, 0, 2_000, 9_000).is_some());
    assert_eq!(chosen("second", 0, 1, 2_000, 9_000), None);
}

/// Push a branch of its own on main, to be reviewed.
pub(super) fn beside(f: &Fixture, base: &str, n: usize) -> String {
    let topic = format!("refs/heads/work/beside-{n}");
    group::push_on(f, base, &topic, &format!("b/{n}.rs"), "new\n");
    topic
}

pub(super) fn stands_of(f: &Fixture, topic: &str) -> String {
    let said = f.run(&["reviews", "repo", topic]);
    let head = said.lines().next().unwrap();
    head.rsplit(' ').next().unwrap().to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn a_reviewer_runs_the_reviews_it_names() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    let topics = [0, 1, 2, 3, 4].map(|n| beside(&f, &base, n));
    f.run(PREPARE);
    let stand = || -> Vec<_> { topics.iter().map(|t| stands_of(&f, t)).collect() };
    // Each question names what runs, and gets another.
    let mut live: Vec<[String; 3]> = Vec::new();
    for topic in topics.iter().take(4) {
        let taken = take_beside(&f, "critic", &live.iter().collect::<Vec<_>>()).unwrap();
        assert_eq!(&taken[0], topic);
        live.push(taken);
    }
    assert_eq!(
        stand(),
        ["reviewing", "reviewing", "reviewing", "reviewing", "wanted"]
    );
    // Four at once are the most, so nobody names four and asks for more.
    let names = |of: &[[String; 3]]| -> String {
        of.iter()
            .map(|[topic, tip, _]| format!(" {topic} {tip}"))
            .collect()
    };
    let refused = |rest: &str| {
        !ask(&f, "critic", &(NEXT.to_owned() + rest), b"")
            .status
            .success()
    };
    assert!(refused(&names(&live)));
    let [one, two, three, four] = <[_; 4]>::try_from(live).unwrap();
    let fifth = topics.last().unwrap().clone();
    let [topic, tip, _] = &one;
    for bad in [
        format!(" {topic}"),
        format!(" {topic} {tip} {topic}"),
        format!(" main {tip}"),
        format!(" {topic} {}", &tip[1..]),
        format!(" {topic} {tip} "),
    ] {
        assert!(refused(&bad), "{bad:?}");
    }
    let probe = format!("review-next td.git test {topic} {tip}");
    assert!(!ask(&f, "critic", &probe, b"").status.success());
    assert_eq!(stand().iter().filter(|s| *s == "reviewing").count(), 4);
    // A review that is posted ends its own run alone.
    let post = |of: &[String; 3], name: &str| {
        let line = format!("review td.git {} approve neon-1 high", of.join(" "));
        ask(&f, name, &line, b"").status.success()
    };
    assert!(post(&two, "critic"));
    assert_eq!(
        stand(),
        ["reviewing", "none", "reviewing", "reviewing", "wanted"]
    );
    // One that failed, or an offer that was lost, is not named: it ends and
    // is offered again. No live one is, to its own reviewer or another.
    let again = take_beside(&f, "critic", &[&one, &four]).unwrap();
    assert_eq!(again, three);
    assert_eq!(
        stand(),
        ["reviewing", "none", "reviewing", "reviewing", "wanted"]
    );
    assert_eq!(take(&f, "second").unwrap()[0], fifth);
    assert_eq!(take_beside(&f, "second", &[]).unwrap()[0], fifth);
    assert_eq!(take(&f, "third"), None);
    // A name is of a run the reviewer has: it gives none of another's.
    assert_eq!(take_beside(&f, "third", &[&one]), None);
    assert!(post(&one, "critic"));
    assert_eq!(
        stand(),
        ["none", "none", "reviewing", "reviewing", "reviewing"]
    );
    // Started again it names none: all of its own end, and only those. One
    // had its second run, so it failed; the other it takes again.
    assert_eq!(take(&f, "critic").unwrap()[0], four[0]);
    assert_eq!(
        stand(),
        ["none", "none", "failed", "reviewing", "reviewing"]
    );
}

/// What the store does for a question that another overtook, and a run past
/// its time.
#[test]
#[ignore = "requires host Git"]
fn one_push_never_has_two_runs() {
    let (f, _) = world("branch", RULES);
    f.run(AUTO);
    change(&f);
    let p = ready(&f);
    let revision = pin(&f).split_once(':').unwrap().0.parse().unwrap();
    let ticket = id32(&p.ticket);
    let asks = [Text("critic"), Uint(500)];
    let first = f.db.txn_as(support::SCHEMA, &[("reviewer_asks", &asks)]);
    assert!(first.1);
    let epoch = first.0.store_epoch;
    let call =
        |calls: &[(&str, &[td_db_types::Value<'_>])]| f.db.abort_as(support::SCHEMA, calls).1;
    let main = main_id(&f);
    let take_at = |name, tries, now, asked| {
        call(&[(
            "take_review",
            &[
                Bytes(&ticket),
                Bytes(&epoch),
                Text(name),
                Uint(tries),
                Uint(0),
                Uint(now),
                Uint(2_000),
                Text(&main),
                Uint(asked),
            ],
        )])
    };
    let ask_at = |name, at| call(&[("reviewer_asks", &[Text(name), Uint(at)])]);
    let end_at = |name, asked| call(&[("end_review", &[Text(name), Uint(asked), Uint(revision)])]);
    // A question that a newer one overtook takes nothing.
    assert_eq!(ask_at("critic", 1_000), None);
    assert!(take_at("critic", 0, 1_000, 500).is_some());
    assert_eq!(take_at("critic", 0, 1_000, 1_000), None);
    // Its own run holds the push past its time too: it still names it.
    assert_eq!(ask_at("critic", 3_000), None);
    assert!(take_at("critic", 1, 3_000, 3_000).is_some());
    // Nor does an overtaken question end anything, or another reviewer's.
    assert!(end_at("critic", 1_000).is_some());
    assert_eq!(ask_at("second", 1_500), None);
    assert_eq!(end_at("second", 1_500), None);
    assert!(take_at("second", 1, 1_500, 1_500).is_some());
    assert_eq!(end_at("critic", 3_000), None);
    assert_eq!(take_at("second", 1, 1_500, 1_500), None);
}

/// The forge is updated while a review runs.
#[test]
#[ignore = "requires host Git"]
fn a_run_outlives_the_forge_s_update() {
    use td_db_types::Value::{Bool, Null};
    const BEFORE: &[u8] = include_bytes!("../../../schema/forge-v20.tdb");
    let mut f = Fixture {
        db: Database::start_at(20),
        scratch: TempDir::new("forge-wanted").unwrap(),
        hands: Hands::default(),
    };
    let (main, tip) = ("a".repeat(40), "b".repeat(40));
    let (none, suite, ticket) = ([0; 32], [9; 32], [11; 32]);
    let write = |calls: &[(&str, &[td_db_types::Value<'_>])]| {
        let (ready, why) = f.db.abort_as(BEFORE, calls);
        assert!(why.is_none(), "{:?}: {why:?}", calls.first().map(|c| c.0));
        ready
    };
    write(&[("initialize", &[Text("sha1")])]);
    for (g, name, tip, pushed) in [(1, MAIN, &main, false), (2, TOPIC, &tip, true)] {
        let pack = [g as u8; 32];
        let publish = [
            Uint(g),
            Uint(0),
            Text(name),
            Text("-"),
            Text(tip),
            Bytes(&pack),
            Uint(1),
            Bool(pushed),
            Bytes(&none),
            Uint(0),
        ];
        write(&[("advance", &[Uint(g - 1)]), ("publish", &publish)]);
    }
    let protect = [Text(&main), Uint(0), Text("topic"), Bytes(&suite)];
    let ready = write(&[("protect", &protect)]);
    let epoch = ready.store_epoch;
    let prepare = [
        Text(TOPIC),
        Uint(2),
        Text(&tip),
        Uint(0),
        Bytes(&ticket),
        Bytes(&epoch),
        Text(&tip),
        Text(&main),
        Text(&tip),
        Text(&tip),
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
    let ask = [Text(TOPIC), Uint(2), Text(&tip), Text(""), Bool(true)];
    write(&[("ask_review", &[&ask[..], &[Uint(0), Uint(1)]].concat())]);
    write(&[("reviewer_asks", &[Text("critic"), Uint(1)])]);
    let late = 1 << 50;
    let taking = [Bytes(&ticket), Bytes(&epoch), Text("critic"), Uint(0)];
    let taking = [&taking[..], &[Uint(0), Uint(1), Uint(late), Text(&main)]].concat();
    write(&[("take_review", &taking)]);
    f.db.migrate(&[]);
    let hex: String = ready.store_id.iter().map(|b| format!("{b:02x}")).collect();
    let root = f.scratch.join("repo");
    for dir in [&root, &root.join(format!("objects-{hex}"))] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    // No other reviewer is given the push, nor its own while it names it.
    let run = [TOPIC.to_owned(), tip, main];
    assert_eq!(stands(&f), "reviewing");
    assert_eq!(take(&f, "second"), None);
    assert_eq!(take_beside(&f, "critic", &[&run]), None);
    assert_eq!(stands(&f), "reviewing");
    // Its reviewer started again, and has it as any other from then on.
    assert_eq!(take(&f, "critic").as_ref(), Some(&run));
    assert_eq!(stands(&f), "reviewing");
    assert_eq!(take(&f, "second"), None);
    let post = format!("review td.git {} approve neon-1 high", run.join(" "));
    assert!(super::ask(&f, "critic", &post, b"").status.success());
    assert_eq!(stands(&f), "none");
}

#[test]
#[ignore = "requires host Git"]
fn a_review_that_main_overtook_still_counts() {
    // Replayed cleanly, the same commits need no other.
    let (f, base) = world("candidate", RULES);
    f.run(AUTO);
    change(&f);
    stand(&f, &ready(&f));
    assert!(take(&f, "critic").is_some());
    let old = line(&f, "approve");
    let onto = land_other(&f, &base, "b/y.rs", "other\n");
    // One it was never prepared on is no main a reviewer read.
    let unread = old.replace(&base, &onto);
    assert!(unread != old && !posted(&f, "critic", &unread, ""));
    ready(&f);
    assert_eq!(stands(&f), "reviewing");
    assert!(posted(&f, "critic", &old, ""));
    assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "none"));
    assert!(outcome(&f));
    assert_eq!(recorded(&f), "reviewed");
    drop(f);
    // Merged by lines, the result asks for no other.
    let (f, base) = world("candidate", RULES);
    f.run(AUTO);
    change(&f);
    stand(&f, &ready(&f));
    take(&f, "critic").unwrap();
    let old = line(&f, "approve");
    let theirs = MERGED.to_owned() + &lines("a/x.rs", 9);
    land_other(&f, &base, "a/x.rs", &theirs);
    ready(&f);
    assert!(posted(&f, "critic", &old, ""));
    assert_eq!((take(&f, "critic"), &*stands(&f)), (None, "none"));
    assert!(outcome(&f));
}

#[test]
#[ignore = "requires host Git"]
fn two_reviewers_share_the_work() {
    let (f, _) = world("branch", RULES);
    f.run(AUTO);
    change(&f);
    ready(&f);
    let given = std::thread::scope(|scope| {
        let threads = ["one", "two", "three"].map(|n| scope.spawn(|| take(&f, n).is_some()));
        threads.map(|t| t.join().unwrap())
    });
    assert_eq!(given.iter().filter(|g| **g).count(), 1, "{given:?}");
}

#[test]
#[ignore = "requires host Git"]
fn a_reviewer_waits_for_work_and_takes_none_once_gone() {
    let (f, _) = world("branch", RULES);
    change(&f);
    ready(&f);
    for bad in [
        "review-next td.git",
        "review-next td.git 41",
        "review-next td.git x",
        "review-next td.git 0 0",
        "review-next other.git 0",
    ] {
        assert!(!ask(&f, "critic", bad, b"").status.success(), "{bad}");
    }
    // `test` leaves no trace.
    let tried = ask(&f, "critic", "review-next td.git test", b"");
    assert_eq!(tried.stdout, b"none\n");
    f.run(&["review-request", "repo", TOPIC]);
    assert_eq!(stands(&f), "offline");
    take(&f, "critic").unwrap();
    review(&f, "approve", "");
    let wait = || {
        f.command(&["ssh-reviewer", "repo", "td.git", "critic"])
            .env("SSH_ORIGINAL_COMMAND", "review-next td.git 30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    // Its input ended, so nobody would read the answer: at once, with
    // work at hand, and while it waits.
    f.run(&["review-request", "repo", TOPIC]);
    let mut gone = wait();
    drop(gone.stdin.take());
    let out = gone.wait_with_output().unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
    assert_eq!(stands(&f), "wanted");
    take(&f, "critic").unwrap();
    review(&f, "approve", "");
    let mut gone = wait();
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(gone.stdin.take());
    assert!(!gone.wait().unwrap().success());
    let mut child = wait();
    let held = child.stdin.take();
    std::thread::sleep(std::time::Duration::from_millis(500));
    f.run(&["review-request", "repo", TOPIC]);
    let out = child.wait_with_output().unwrap();
    drop(held);
    assert!(out.status.success() && out.stdout.starts_with(b"wanted "));
    assert_eq!(stands(&f), "reviewing");
}

#[test]
#[ignore = "requires host Git"]
fn a_store_from_before_requests_takes_them() {
    for interrupt in [&[][..], &["prepare", "activate"]] {
        let mut f = Fixture {
            db: Database::start_at(13),
            scratch: TempDir::new("forge-wanted").unwrap(),
            hands: Hands::default(),
        };
        f.reject(&["review-auto", "repo"]);
        let steps = support::migration_steps(13, interrupt);
        assert_eq!(f.db.migrate(interrupt), steps);
        f.run(&["init", "repo", "sha1"]);
        assert_eq!(f.run(&["review-auto", "repo"]), "0 off - 0\n");
        f.run(AUTO);
        assert_eq!(take(&f, "critic"), None);
    }
}

/// What `review-stands` says of `tip`, none if it was refused.
fn still(f: &Fixture, topic: &str, tip: &str) -> Option<String> {
    let line = format!("review-stands td.git {topic} {tip}");
    let out = ask(f, "critic", &line, b"");
    assert!(out.status.success() || out.stdout.is_empty());
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap())
}

#[test]
#[ignore = "requires host Git"]
fn a_review_stands_until_its_push_is_replaced_decided_on_or_landed() {
    let (f, base, p) = unreviewed("branch");
    f.run(&["review-request", "repo", TOPIC]);
    assert!(take(&f, "critic").is_some());
    let says = |tip: &str| still(&f, TOPIC, tip).unwrap();
    assert_eq!(says(&p.tip), "running\n");
    // A move of main leaves it, and asking takes nothing and ends nothing.
    land_other(&f, &base, "b/y.rs", "other\n");
    ready(&f);
    assert_eq!(says(&p.tip), "running\n");
    assert_eq!(stands(&f), "reviewing");
    // A push replaces it.
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    let p2 = ready(&f);
    let tip = f.git(&["rev-parse", "HEAD"]);
    assert_eq!(says(&p.tip), "ended\n");
    assert_eq!(says(&tip), "running\n");
    // A landing deletes the branch.
    review(&f, "approve", "");
    p2.pass(&f, &pin(&f), 0);
    assert!(lands(&f));
    assert_eq!(says(&tip), "ended\n");
    assert_eq!(
        still(&f, "refs/heads/work/none", &tip).as_deref(),
        Some("ended\n")
    );
    for bad in [
        format!("review-stands other.git {TOPIC} {tip}"),
        format!("review-stands td.git {MAIN} {tip}"),
        format!("review-stands td.git {TOPIC} main"),
        format!("review-stands td.git {TOPIC}"),
        format!("review-stands td.git {TOPIC} {tip} {base}"),
    ] {
        let out = ask(&f, "critic", &bad, b"");
        assert!(!out.status.success() && out.stdout.is_empty(), "{bad}");
    }
}

/// The same commits are the same version, whatever was between them.
#[test]
#[ignore = "requires host Git"]
fn a_review_counts_once_its_commits_are_pushed_again() {
    let (f, ..) = unreviewed("branch");
    let old = f.git(&["rev-parse", "HEAD"]);
    let taken = line(&f, "approve");
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    ready(&f);
    assert!(!posted(&f, "critic", &taken, ""));
    f.git(&["reset", "--hard", &old]);
    push(&f);
    ready(&f);
    assert_eq!(still(&f, TOPIC, &old).as_deref(), Some("running\n"));
    assert!(posted(&f, "critic", &taken, ""));
}

/// `rest` ends what the reviewer does not name and takes nothing.
#[test]
#[ignore = "requires host Git"]
fn a_reviewer_that_rests_keeps_only_what_it_names() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    let topics = [0, 1, 2].map(|n| beside(&f, &base, n));
    f.run(PREPARE);
    let stand = || topics.each_ref().map(|t| stands_of(&f, t));
    let one = take(&f, "critic").unwrap();
    take_beside(&f, "critic", &[&one]).unwrap();
    assert_eq!(stand(), ["reviewing", "reviewing", "wanted"]);
    let [topic, tip, _] = &one;
    let rest = |names: &str| {
        let out = ask(
            &f,
            "critic",
            &format!("review-next td.git rest{names}"),
            b"",
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"none\n");
    };
    rest(&format!(" {topic} {tip}"));
    assert_eq!(stand(), ["reviewing", "wanted", "wanted"]);
    rest("");
    assert_eq!(stand(), ["wanted", "wanted", "wanted"]);
}
