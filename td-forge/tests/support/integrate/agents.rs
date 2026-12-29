//! Agents' PRs that main's policy approves in the owner's place.
use super::moves::{close, mark};
use super::*;

const KEEPS: &str = "auto-land 1\napprove-agents\nkeep a/key\nkeep b/\nkeep c/one.rs\n";
const FREE: &str = "a/x.rs";
const KEY: &str = "a/key";

fn pile(rules: &str) -> Pile {
    Pile::on(world("candidate", rules))
}

/// Pass the check and the review of a candidate that has none.
fn pass(pile: &Pile, topic: &str) {
    if pile.state(topic) == "unchecked" {
        passes(pile, topic);
    }
}

/// The PR's checks pass and its review allows it, and a landing pass runs:
/// whether main moved.
fn lands(pile: &Pile, topic: &str) -> bool {
    pile.prepare();
    pass(pile, topic);
    let main = pile.main();
    pile.f.run(LAND);
    pile.main() != main
}

/// Who approved the branch, or nobody.
fn by(pile: &Pile, topic: &str) -> Option<String> {
    let list = pile.f.run(&["standing-approvals", "repo"]);
    let line = list.lines().find(|l| l.contains(&format!(" {topic} ")))?;
    line.split(' ').nth(3).map(str::to_owned)
}

fn policy(pile: &Pile, topic: &str) -> bool {
    by(pile, topic).as_deref() == Some("policy")
}

fn told(pile: &Pile, line: &str) -> String {
    let mut out = pile.f.command(&["ssh", "repo", "td.git", "alpha"]);
    let out = out.env("SSH_ORIGINAL_COMMAND", line).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// The PR waits for the owner, and every place that lists it says why.
fn asks(pile: &Pile, topic: &str, why: &str, name: &str) {
    assert!(!lands(pile, topic), "{name}");
    assert_eq!(by(pile, topic), None, "{name}");
    let says = format!("Waits for your approval: {why}.");
    let page = visible(&pile.page(topic));
    assert!(page.contains(&says), "{name}: {page}");
    let row = below::says(pile, topic);
    assert!(row.contains(&says), "{name}: {row}");
    let says = format!("the owner decides, since {why}");
    let checks = told(pile, "checks td.git all");
    assert!(
        checks.contains(&format!("\n    not approved: {says}\n")),
        "{name}: {checks}"
    );
    let approvals = told(pile, "approvals td.git");
    let line = approvals
        .lines()
        .find(|l| l.starts_with(&format!("{topic} asks ")));
    assert!(line.unwrap().ends_with(&says), "{name}: {approvals}");
}

/// One commit of whatever `change` does to the checkout, pushed.
fn commit(pile: &Pile, topic: &str, change: impl FnOnce(&Path)) {
    let f = &pile.f;
    f.git(&["checkout", "-q", &local(topic)]);
    change(f.scratch.path());
    let mut add = vec!["add", "-A", "a", "b", POLICY];
    // Git refuses a path that is neither tracked nor there.
    add.extend(["c"].iter().filter(|dir| f.scratch.join(dir).exists()));
    f.git(&add);
    f.git(&["commit", "-q", "--allow-empty", "-m", "change"]);
    f.git(&["checkout", "-q", "work"]);
}

#[test]
#[ignore = "requires host Git"]
fn an_agent_s_pr_that_touches_nothing_kept_lands_without_the_owner() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    assert_eq!(f.run(&["landing-policy", "repo"]), "valid approve-agents\n");
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    pile.prepare();
    // The first pass approves it, and the next one has nothing to say.
    assert_eq!(f.run(LAND), format!("approved {LOWER}\n"));
    assert_eq!(f.run(LAND), "");
    assert!(policy(&pile, LOWER));
    let page = visible(&pile.page(LOWER));
    assert!(
        page.contains("Approved to land when ready by the policy, "),
        "{page}"
    );
    assert!(!page.contains("What changed since you approved"), "{page}");
    let row = below::says(&pile, LOWER);
    assert!(row.contains("Approved by the policy. "), "{row}");
    let checks = told(&pile, "checks td.git all");
    assert!(
        checks.contains("\n    approved by the policy: "),
        "{checks}"
    );
    let approvals = told(&pile, "approvals td.git");
    assert!(approvals.contains(" policy "), "{approvals}");
    // Its check and its review are still to come.
    let main = pile.main();
    f.run(LAND);
    assert_eq!(pile.main(), main);
    let ticket = pile.ticket(LOWER);
    assert!(lands(&pile, LOWER));
    let log = f.run(&["landing-log", "repo"]);
    assert!(log.ends_with(" reviewed policy\n"), "{log}");
    let audit = f.run(&["review-audit", "repo", &ticket]);
    assert!(audit.contains(" standing policy "), "{audit}");
    let history = visible(&view(f, &format!("history={ticket}")));
    assert!(
        history.contains("Landed automatically under the policy's approval of "),
        "{history}"
    );
}

#[test]
#[ignore = "requires host Git"]
fn without_the_switch_every_pr_asks_the_owner() {
    let off = KEEPS.replace("approve-agents\n", "");
    let wrong = format!("{KEEPS}keep ../a\n");
    let rules: [&str; 3] = [RULES, &off, &wrong];
    for rules in rules {
        let pile = pile(rules);
        pile.start(LOWER, &pile.base);
        pile.push(LOWER, FREE, "free\n");
        assert!(!lands(&pile, LOWER), "{rules}");
        assert_eq!(by(&pile, LOWER), None, "{rules}");
        let page = visible(&pile.page(LOWER));
        assert!(!page.contains("Waits for your approval"), "{page}");
    }
}

type Change = fn(&Pile);

/// What one PR does, and the entries of the policy that it touches.
const KEPT: &[(&str, &str, Change)] = &[
    ("a kept file", "a/key", |p| p.commit(LOWER, KEY, "new\n")),
    ("a file below a kept directory", "b/", |p| {
        p.commit(LOWER, "b/new.rs", "new\n");
    }),
    ("two entries", "a/key, b/", |p| {
        p.commit(LOWER, KEY, "new\n");
        p.commit(LOWER, "b/new.rs", "new\n");
        p.commit(LOWER, "b/other.rs", "new\n");
    }),
    ("a kept file put back by the next commit", "a/key", |p| {
        p.commit(LOWER, KEY, "new\n");
        commit(p, LOWER, |root| {
            fs::write(root.join(KEY), lines(KEY, 9)).unwrap();
        });
    }),
    ("a kept file renamed away", "a/key", |p| {
        commit(p, LOWER, |root| {
            fs::rename(root.join(KEY), root.join("a/free")).unwrap();
        });
    }),
    ("a removed kept file", "a/key", |p| {
        commit(p, LOWER, |root| fs::remove_file(root.join(KEY)).unwrap());
    }),
    ("a file renamed into a kept directory", "b/", |p| {
        commit(p, LOWER, |root| {
            fs::rename(root.join(FREE), root.join("b/x.rs")).unwrap();
        });
    }),
    ("the mode of a kept file", "a/key", |p| {
        commit(p, LOWER, |root| {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::Permissions::from_mode(0o755);
            fs::set_permissions(root.join(KEY), mode).unwrap();
        });
    }),
    ("a link in place of a kept file", "a/key", |p| {
        commit(p, LOWER, |root| {
            fs::remove_file(root.join(KEY)).unwrap();
            std::os::unix::fs::symlink("x.rs", root.join(KEY)).unwrap();
        });
    }),
    ("a link in place of a kept directory", "b/", |p| {
        commit(p, LOWER, |root| {
            fs::rename(root.join("b"), root.join("a/moved")).unwrap();
            std::os::unix::fs::symlink("a/moved", root.join("b")).unwrap();
        });
        p.f.git(&["checkout", "-q", "-f", "work"]);
    }),
    ("a kept file that is new", "c/one.rs", |p| {
        commit(p, LOWER, |root| {
            fs::create_dir(root.join("c")).unwrap();
            fs::write(root.join("c/one.rs"), "new\n").unwrap();
        });
    }),
    ("the policy itself", POLICY, |p| {
        commit(p, LOWER, |root| {
            fs::write(root.join(POLICY), "auto-land 1\napprove-agents\n").unwrap();
        });
    }),
];

#[test]
#[ignore = "requires host Git"]
fn a_pr_that_touches_a_kept_path_in_any_way_asks_the_owner() {
    for (name, entries, change) in KEPT {
        let pile = pile(KEEPS);
        fs::create_dir_all(pile.f.scratch.join("c")).unwrap();
        fs::remove_dir(pile.f.scratch.join("c")).unwrap();
        pile.start(LOWER, &pile.base);
        change(&pile);
        // What is free besides does not carry it.
        pile.commit(LOWER, "a/free.rs", "free\n");
        pile.send(LOWER);
        asks(&pile, LOWER, &format!("it touches {entries}"), name);
        // Nor does a push that takes nothing back.
        pile.push(LOWER, "a/free.rs", "more\n");
        asks(&pile, LOWER, &format!("it touches {entries}"), name);
        // The owner can approve it as ever.
        stands(&pile, LOWER);
        assert!(lands(&pile, LOWER), "{name}");
        let log = pile.f.run(&["landing-log", "repo"]);
        assert!(log.ends_with(" reviewed operator\n"), "{name}: {log}");
    }
}

/// Main has the same change of the kept file by then, so the candidate has
/// none, but the push does.
#[test]
#[ignore = "requires host Git"]
fn a_push_whose_kept_change_main_already_has_asks_the_owner() {
    let pile = pile(KEEPS);
    // Another commit than the one that lands, with the same change.
    pile.start(LOWER, &pile.base);
    commit(&pile, LOWER, |root| {
        fs::write(root.join(KEY), "new\n").unwrap();
    });
    pile.push(LOWER, FREE, "free\n");
    pile.start(TOP, &pile.base);
    pile.push(TOP, KEY, "new\n");
    pile.prepare();
    pile.land(TOP);
    pile.prepare();
    let series = pile.f.run(&["candidate-diff", "repo", &pile.ticket(LOWER)]);
    assert!(!series.contains(KEY), "{series:?}");
    asks(&pile, LOWER, "it touches a/key", "main has it");
}

#[test]
#[ignore = "requires host Git"]
fn a_new_link_asks_the_owner_wherever_it_is() {
    let pile = pile(KEEPS);
    pile.start(LOWER, &pile.base);
    commit(&pile, LOWER, |root| {
        std::os::unix::fs::symlink("key", root.join("a/link")).unwrap();
    });
    pile.send(LOWER);
    let why = "it adds or changes a symbolic link or a submodule";
    asks(&pile, LOWER, why, "a link");
}

#[test]
#[ignore = "requires host Git"]
fn a_later_push_into_a_kept_path_ends_the_policy_s_approval() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    pile.prepare();
    f.run(LAND);
    assert!(policy(&pile, LOWER));
    let old = pile.ticket(LOWER);
    pile.push(LOWER, KEY, "new\n");
    pile.prepare();
    pass(&pile, LOWER);
    let main = pile.main();
    assert_eq!(f.run(LAND), format!("asks {LOWER}\n"));
    assert_eq!(pile.main(), main);
    asks(&pile, LOWER, "it touches a/key", "a later push");
    let history = visible(&view(f, &format!("history={old}")));
    assert!(history.contains("Canceled by the policy, "), "{history}");
    // Of the push that has it no more, the command still tells.
    let approvals = told(&pile, "approvals td.git");
    let line = format!("{LOWER} asks ");
    assert!(approvals.contains(&line), "{approvals}");
    let line = format!("{LOWER} in-force ");
    assert!(!approvals.contains(&line), "{approvals}");
    // A push without it is approved again.
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free again\n");
    assert!(lands(&pile, LOWER));
}

/// The owner's word on the review is none on the paths: the policy approves
/// what it approves, and no more.
#[test]
#[ignore = "requires host Git"]
fn the_policy_approves_an_accepted_push_as_any_other() {
    for (file, approved) in [(FREE, true), (KEY, false)] {
        let pile = pile(KEEPS);
        let f = &pile.f;
        pile.start(LOWER, &pile.base);
        pile.push(LOWER, file, "new\n");
        pile.prepare();
        opinion::review_on(f, LOWER, "wait", "Fix it.");
        opinion::remarks::accept::accepted(f, LOWER);
        f.run(LAND);
        assert_eq!(policy(&pile, LOWER), approved);
        let main = pile.main();
        assert!(!pile.check("pass").is_empty());
        f.run(LAND);
        assert_eq!(pile.main() != main, approved);
        let log = f.run(&["landing-log", "repo"]);
        assert_eq!(log.ends_with(" accepted policy\n"), approved, "{log}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_push_into_a_kept_path_leaves_the_group_that_is_checked() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    for (topic, file) in [(LOWER, "a/lower.rs"), (TOP, "a/top.rs")] {
        pile.start(topic, &pile.base);
        pile.push(topic, file, "free\n");
    }
    pile.prepare();
    f.run(LAND);
    for topic in [LOWER, TOP] {
        assert!(policy(&pile, topic));
        opinion::review_on(f, topic, "approve", "");
    }
    f.run(LAND);
    let job = group::Line::start(&pile);
    assert!(job.contains(&TOP.to_owned()), "{job:?}");
    pile.push(TOP, KEY, "new\n");
    // What it checked is no more what is pushed.
    f.reject(&[
        "complete-check",
        "repo",
        job.first().unwrap(),
        "pass",
        EVIDENCE,
    ]);
    let main = pile.main();
    f.run(LAND);
    pile.prepare();
    pass(&pile, TOP);
    for _ in 0..4 {
        f.run(LAND);
        pile.prepare();
    }
    let kept = f.run(&["cat-path", "repo", MAIN, &pile.main(), KEY]);
    assert_eq!(kept, lines(KEY, 9));
    assert_eq!(by(&pile, TOP), None);
    // The other one lands on a check of its own.
    assert_eq!(pile.main(), main);
    pass(&pile, LOWER);
    f.run(LAND);
    assert_ne!(pile.main(), main);
}

/// What the owner does to a PR that the policy approved.
const WORDS: &[(&str, Change)] = &[
    ("cancel", |p| line::act(&p.f, "cancel-landing", LOWER)),
    ("reject", |p| mark(p, LOWER, "rejected")),
    ("defer", |p| mark(p, LOWER, "deferred")),
    ("send back", |p| mark(p, LOWER, "changes")),
];

#[test]
#[ignore = "requires host Git"]
fn the_policy_never_undoes_what_the_owner_said() {
    let why = "an approval of this branch ended or the owner sent it back before";
    for (name, word) in WORDS {
        for approved in [true, false] {
            let pile = pile(KEEPS);
            pile.start(LOWER, &pile.base);
            if approved {
                pile.push(LOWER, FREE, "free\n");
            } else {
                pile.push(LOWER, KEY, "new\n");
            }
            pile.prepare();
            pile.f.run(LAND);
            assert_eq!(policy(&pile, LOWER), approved, "{name}");
            if !approved && *name == "cancel" {
                stands(&pile, LOWER);
            }
            word(&pile);
            pile.f.run(LAND);
            assert_eq!(by(&pile, LOWER), None, "{name}");
            // Another push, and the branch made anew, as an agent can.
            pile.start(LOWER, &pile.base);
            pile.push(LOWER, FREE, "again\n");
            asks(&pile, LOWER, why, name);
            close(&pile, LOWER);
            pile.f.run(LAND);
            pile.start(LOWER, &pile.base);
            pile.push(LOWER, FREE, "anew\n");
            asks(&pile, LOWER, why, name);
            // The owner's own approval lifts it, once all of it landed.
            stands(&pile, LOWER);
            assert!(lands(&pile, LOWER), "{name}");
            pile.start(LOWER, &pile.main());
            pile.push(LOWER, FREE, "other work\n");
            assert!(lands(&pile, LOWER), "{name}");
        }
    }
}

#[test]
#[ignore = "requires host Git"]
fn the_owner_s_hold_stays_whatever_is_pushed() {
    let pile = pile(KEEPS);
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    pile.prepare();
    pile.f.run(LAND);
    line::act(&pile.f, "hold-landing", LOWER);
    for (file, text) in [(FREE, "more\n"), (KEY, "new\n"), (FREE, "last\n")] {
        pile.push(LOWER, file, text);
        assert!(!lands(&pile, LOWER));
        assert!(policy(&pile, LOWER));
        assert_eq!(moves::place(&pile, LOWER), "held");
    }
    // Released, it is the policy's to judge.
    line::act(&pile.f, "release-landing", LOWER);
    asks(&pile, LOWER, "it touches a/key", "released");
}

#[test]
#[ignore = "requires host Git"]
fn an_approval_in_person_lasts_whatever_is_pushed() {
    for before in [true, false] {
        let pile = pile(KEEPS);
        pile.start(LOWER, &pile.base);
        pile.push(LOWER, FREE, "free\n");
        pile.prepare();
        if before {
            // The policy's own approval does not stand in the owner's way.
            pile.f.run(LAND);
            assert!(policy(&pile, LOWER));
        }
        stands(&pile, LOWER);
        if before {
            // The policy did not take its own back.
            let history = visible(&view(&pile.f, &format!("history={}", pile.ticket(LOWER))));
            let says = "Canceled by the owner, who gave their own approval, ";
            assert!(history.contains(says), "{history}");
            assert!(!history.contains("Canceled by the policy"), "{history}");
        }
        pile.f.run(LAND);
        assert_eq!(by(&pile, LOWER).as_deref(), Some("operator"));
        pile.push(LOWER, KEY, "new\n");
        assert!(lands(&pile, LOWER), "{before}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn commits_of_another_pr_ask_the_owner() {
    let pile = pile(KEEPS);
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, "a/upper.rs", "upper\n");
    pile.prepare();
    mark(&pile, LOWER, "rejected");
    pile.prepare();
    close(&pile, LOWER);
    asks(&pile, UPPER, "it has commits of another PR", "taken over");
}

/// The upper one is free by its own commits, and still lands after the one
/// that waits.
#[test]
#[ignore = "requires host Git"]
fn a_pr_on_one_that_waits_is_judged_by_its_own_commits() {
    let pile = pile(KEEPS);
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, KEY, "new\n");
    pile.start(UPPER, &local(LOWER));
    pile.push(UPPER, FREE, "free\n");
    pile.prepare();
    pile.f.run(LAND);
    assert_eq!(by(&pile, LOWER), None);
    assert!(policy(&pile, UPPER));
    asks(&pile, LOWER, "it touches a/key", "the lower one");
    assert_eq!(moves::place(&pile, UPPER), "-");
    stands(&pile, LOWER);
    assert!(lands(&pile, LOWER));
    assert!(lands(&pile, UPPER));
}

#[test]
#[ignore = "requires host Git"]
fn only_an_agent_with_access_is_trusted() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    pile.prepare();
    f.run(LAND);
    assert!(policy(&pile, LOWER));
    let access = |previous, access| {
        f.run(&[
            "set-agent",
            "repo",
            "alpha",
            previous,
            "refs/heads/",
            access,
        ]);
    };
    let why = "no agent that may write it pushed it";
    access("2", "off");
    pile.prepare();
    pass(&pile, LOWER);
    let main = pile.main();
    assert_eq!(f.run(LAND), format!("asks {LOWER}\n"));
    assert_eq!(pile.main(), main);
    access("3", "trusted-sha1");
    assert!(lands(&pile, LOWER));
    // A push that no agent made is the owner's to approve.
    group::push_on(f, &pile.base, TOPIC, "a/hand.rs", "by hand\n");
    asks(&pile, TOPIC, why, "no agent");
}

/// Once the owner asked for a fix, they see it before it lands, whether the
/// policy had approved the PR by then or not.
#[test]
#[ignore = "requires host Git"]
fn a_pr_that_the_owner_held_is_the_policy_s_no_more() {
    let why = "the owner asked for a fix, so the policy does not approve it any more";
    for (approved, lifted) in [(false, false), (true, false), (false, true), (true, true)] {
        let pile = pile(KEEPS);
        let f = &pile.f;
        pile.start(LOWER, &pile.base);
        pile.push(LOWER, FREE, "free\n");
        pile.prepare();
        if approved {
            f.run(LAND);
            assert!(policy(&pile, LOWER));
        }
        // Nothing but the hold keeps it from landing.
        pass(&pile, LOWER);
        assert!(opinion::remarks::tell(
            f,
            &[LOWER, "hold"],
            "Rename it first."
        ));
        asks(&pile, LOWER, why, "held");
        if lifted {
            // It is as if it had never been.
            f.run(&["lift-hold", "repo", LOWER]);
            assert!(lands(&pile, LOWER), "{approved}");
            continue;
        }
        // A push ends the hold, and the owner has not seen the fix.
        pile.push(LOWER, FREE, "fixed\n");
        asks(&pile, LOWER, why, "fixed");
        f.reject(&["lift-hold", "repo", LOWER]);
        pile.start(LOWER, &pile.base);
        pile.push(LOWER, FREE, "made anew\n");
        asks(&pile, LOWER, why, "made anew");
        stands(&pile, LOWER);
        assert!(lands(&pile, LOWER), "{approved}");
        // What follows under its name is other work.
        pile.start(LOWER, &pile.main());
        pile.push(LOWER, FREE, "other work\n");
        assert!(lands(&pile, LOWER), "{approved}");
    }
}

/// An agent's hold is no word of the owner's: once it ended, the policy
/// approves the PR as before.
#[test]
#[ignore = "requires host Git"]
fn an_agent_s_hold_leaves_a_pr_to_the_policy() {
    use opinion::remarks;
    for (approved, lifted) in [(false, false), (true, false), (false, true), (true, true)] {
        let pile = pile(KEEPS);
        let f = &pile.f;
        pile.start(LOWER, &pile.base);
        pile.push(LOWER, FREE, "free\n");
        pile.start(UPPER, &local(LOWER));
        pile.push(UPPER, "a/upper.rs", "upper\n");
        pile.prepare();
        if approved {
            f.run(LAND);
            assert!(policy(&pile, LOWER));
        }
        remarks::beta(f);
        pass(&pile, LOWER);
        remarks::stop(f, "beta", LOWER, "It breaks the build.");
        // What is on it waits with it.
        for topic in [LOWER, UPPER] {
            assert!(!lands(&pile, topic));
            assert!(policy(&pile, topic), "{topic}");
        }
        let line = told(&pile, "approvals td.git");
        assert!(!line.contains(" asks "), "{line}");
        let page = visible(&pile.page(LOWER));
        assert!(page.contains("an agent holds it"), "{page}");
        if lifted {
            remarks::lift(f, "beta", LOWER).unwrap();
        } else {
            pile.push(LOWER, FREE, "fixed\n");
        }
        assert!(lands(&pile, LOWER), "{approved} {lifted}");
        let log = f.run(&["landing-log", "repo"]);
        assert!(log.ends_with(" reviewed policy\n"), "{log}");
        if lifted {
            assert!(lands(&pile, UPPER), "{approved}");
        }
    }
}

/// A hold on a PR that the owner approved is over with the next push.
#[test]
#[ignore = "requires host Git"]
fn a_fix_of_what_the_owner_approved_lands_under_that_approval() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    pile.prepare();
    stands(&pile, LOWER);
    pass(&pile, LOWER);
    assert!(opinion::remarks::tell(f, &[LOWER, "hold"], "Rename it."));
    assert!(!lands(&pile, LOWER));
    pile.push(LOWER, FREE, "fixed\n");
    assert!(lands(&pile, LOWER));
}

/// The landing loop, as the machine runs it, until it is dropped.
fn landing_loop(f: &Fixture) -> schedule::Service {
    let who = "Scheduler <s@example.test>";
    let mut live = f.command(&["prepare-live", "repo", who, SUITE, "1"]);
    schedule::Service(live.stdout(std::process::Stdio::null()).spawn().unwrap())
}

/// Wait for it, two minutes at least, for a busy machine.
fn becomes(is: impl Fn() -> bool) -> bool {
    (0..2400).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        is()
    })
}

#[test]
#[ignore = "requires host Git"]
fn the_running_loop_sees_that_an_agent_lost_its_access() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    let _live = landing_loop(f);
    assert!(becomes(|| policy(&pile, LOWER)));
    for (previous, access) in [("2", "off"), ("3", "trusted-sha1")] {
        f.run(&[
            "set-agent",
            "repo",
            "alpha",
            previous,
            "refs/heads/",
            access,
        ]);
        let approved = access != "off";
        assert!(becomes(|| policy(&pile, LOWER) == approved), "{access}");
    }
}

/// The loop remembers what was held before: that, too, is the owner's alone.
#[test]
#[ignore = "requires host Git"]
fn the_running_loop_tells_an_agent_s_hold_from_the_owner_s() {
    use opinion::remarks;
    let pile = pile(KEEPS);
    let f = &pile.f;
    remarks::beta(f);
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    let _live = landing_loop(f);
    assert!(becomes(|| policy(&pile, LOWER)));
    let given = || {
        let list = f.run(&["standing-approvals", "repo"]);
        let line = list.lines().find(|l| l.contains(LOWER)).unwrap_or_default();
        line.split(' ').next().unwrap().to_owned()
    };
    // Once another is approved, a whole pass has been.
    let passed = |topic: &str, file: &str| {
        pile.start(topic, &pile.base);
        pile.push(topic, file, "free\n");
        assert!(becomes(|| policy(&pile, topic)), "{topic}");
    };
    let first = given();
    remarks::stop(f, "beta", LOWER, "It breaks the build.");
    passed(UPPER, "a/upper.rs");
    pile.push(LOWER, FREE, "fixed\n");
    passed(TOPIC, "a/topic.rs");
    // That approval never ended, though an earlier push was held.
    assert_eq!(given(), first);
    let hold = || assert!(remarks::tell(f, &[LOWER, "hold"], "No."));
    // The owner's counts at once and until it is lifted, with an agent's or
    // without.
    hold();
    assert!(becomes(|| !policy(&pile, LOWER)));
    remarks::stop(f, "beta", LOWER, "Nor do I like it.");
    f.run(&["lift-hold", "repo", LOWER]);
    assert!(becomes(|| policy(&pile, LOWER)));
    hold();
    remarks::stop(f, "beta", LOWER, "No.");
    remarks::lift(f, "beta", LOWER).unwrap();
    assert!(becomes(|| !policy(&pile, LOWER)));
    passed(TOP, "a/top.rs");
    assert!(!policy(&pile, LOWER));
    pile.push(LOWER, FREE, "last\n");
    pile.push(TOP, "a/top.rs", "more\n");
    passed("refs/heads/work/other-one", "a/other.rs");
    assert!(!policy(&pile, LOWER));
}

/// A directory has the place of a note, which can neither be written nor
/// removed then.
#[test]
#[ignore = "requires host Git"]
fn the_running_loop_tries_a_note_again() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    let note = |id: &str| f.scratch.join("repo").join(format!("asks-owner-{id}"));
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, KEY, "new\n");
    pile.prepare();
    let lower = note(&pile.ticket(LOWER));
    fs::create_dir(&lower).unwrap();
    let live = landing_loop(f);
    // Once the second is approved, a whole pass has been.
    for (topic, file) in [(UPPER, "a/upper.rs"), (TOPIC, "a/topic.rs")] {
        pile.start(topic, &pile.base);
        pile.push(topic, file, "free\n");
        assert!(becomes(|| policy(&pile, topic)), "{topic}");
    }
    fs::remove_dir(&lower).unwrap();
    assert!(becomes(|| lower.is_file()));
    // Such a note goes after a month, and the PR may still wait.
    fs::remove_file(&lower).unwrap();
    assert!(becomes(|| lower.is_file()));
    drop(live);

    pile.start(TOP, &pile.base);
    pile.push(TOP, POLICY, RULES);
    pile.prepare();
    pile.land(TOP);
    let kept = note("kept");
    fs::create_dir(&kept).unwrap();
    let _live = landing_loop(f);
    assert!(becomes(|| !policy(&pile, UPPER) && !policy(&pile, TOPIC)));
    let late = note("late");
    fs::write(&late, "kept\na/key\n").unwrap();
    fs::remove_dir(&kept).unwrap();
    assert!(becomes(|| !late.exists()));
}

#[test]
#[ignore = "requires host Git"]
fn the_switch_ends_the_policy_s_approvals_and_no_other() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    for (topic, file) in [(LOWER, "a/lower.rs"), (UPPER, "a/upper.rs")] {
        pile.start(topic, &pile.base);
        pile.push(topic, file, "free\n");
    }
    pile.prepare();
    f.run(LAND);
    stands(&pile, UPPER);
    // The policy is a kept path, so the owner lands this one.
    pile.start(TOP, &pile.base);
    pile.push(TOP, POLICY, RULES);
    pile.start(TOPIC, &pile.base);
    pile.push(TOPIC, KEY, "new\n");
    asks(&pile, TOPIC, "it touches a/key", "before");
    f.run(LAND);
    assert_eq!(by(&pile, TOP), None);
    pile.land(TOP);
    pile.prepare();
    assert_eq!(f.run(LAND), format!("asks {LOWER}\n"));
    // No reason that the policy gave outlives it.
    assert!(!visible(&view(f, "")).contains("Waits for your approval"));
    assert_eq!(by(&pile, LOWER), None);
    assert_eq!(by(&pile, UPPER).as_deref(), Some("operator"));
    assert_eq!(f.run(LAND), "");
}

/// The notes only tell, and what they say approves nothing.
/// An older forge would take one that is left for the owner's.
#[test]
#[ignore = "requires host Git"]
fn the_switch_ends_an_approval_whatever_became_of_its_branch() {
    const RIVAL: &str = "refs/heads/work/rival";
    let pile = pile(KEEPS);
    let f = &pile.f;
    // The first will conflict with main, and the owner holds the others.
    for (topic, file) in [(LOWER, FREE), (UPPER, "a/upper.rs"), (TOPIC, "a/own.rs")] {
        pile.start(topic, &pile.base);
        pile.push(topic, file, "free\n");
    }
    pile.prepare();
    f.run(LAND);
    stands(&pile, TOPIC);
    line::act(f, "hold-landing", UPPER);
    line::act(f, "hold-landing", TOPIC);
    let approved = pile.ticket(UPPER);
    pile.start(RIVAL, &pile.base);
    pile.push(RIVAL, FREE, "rival\n");
    pile.prepare();
    pile.land(RIVAL);
    pile.prepare();
    f.run(LAND);
    let all = || [LOWER, UPPER, TOPIC].map(|t| by(&pile, t).unwrap_or_default());
    assert_eq!(all(), ["policy", "policy", "operator"]);
    assert!(below::says(&pile, LOWER).contains("onflict"));

    // While the file says nothing they stay, and nothing lands.
    let becomes = |rules| {
        pile.start(TOP, &pile.main());
        pile.push(TOP, POLICY, rules);
        pile.prepare();
        pile.land(TOP);
        pile.prepare();
    };
    becomes("auto-land 2\n");
    assert_eq!(f.run(LAND), "");
    assert_eq!(all(), ["policy", "policy", "operator"]);

    becomes(RULES);
    let ended = f.run(LAND);
    let mut ended: Vec<_> = ended.lines().collect();
    ended.sort_unstable();
    let mut both = [LOWER, UPPER].map(|t| format!("asks {t}"));
    both.sort_unstable();
    assert_eq!(ended, both);
    assert_eq!(all(), ["", "", "operator"]);
    let history = visible(&view(f, &format!("history={approved}")));
    let says = "Canceled by the policy, while it was on hold, ";
    assert!(history.contains(says), "{history}");

    // The owner's hold is not forgotten once the line is back.
    becomes(KEEPS);
    f.run(LAND);
    assert_eq!(all(), ["", "", "operator"]);
}

/// Before each time that a pass turns to the store, do something to a new PR
/// that the policy would approve and that is ready to land. Whether the
/// policy had approved it, and main, are as they were just after that.
fn at_every_step(pile: &Pile, act: impl Fn(&str), then: impl Fn(&str, usize, bool, &str)) {
    let mut approved = [false; 2];
    for nth in 0.. {
        let topic = format!("refs/heads/work/n{nth}");
        pile.start(&topic, &pile.main());
        pile.push(&topic, &format!("a/n{nth}.rs"), "free\n");
        pile.prepare();
        pass(pile, &topic);
        let main = pile.main();
        let mut seen = None;
        let (_, done) = group::pass_at(&pile.f, nth, || {
            // Its landing was through already.
            if pile.main() == main {
                let given = policy(pile, &topic);
                act(&topic);
                seen = Some((given, pile.main()));
            }
        });
        if !done {
            // It landed, and both sides of the approval were seen.
            assert_ne!(pile.main(), main);
            assert_eq!(approved, [true; 2]);
            return;
        }
        if let Some((given, main)) = seen {
            if let Some(seen) = approved.get_mut(usize::from(given)) {
                *seen = true;
            }
            then(&topic, nth, given, &main);
        }
        if !pile.row(&topic).is_empty() {
            close(pile, &topic);
        }
    }
}

/// Nothing is approved on what was so before, nor lands on it.
#[test]
#[ignore = "requires host Git"]
fn a_push_while_a_pass_judges_is_not_approved_unseen() {
    let pile = pile(KEEPS);
    let act = |topic: &str| {
        pile.push(topic, KEY, "new\n");
    };
    at_every_step(&pile, act, |topic, nth, given, main| {
        // What was approved before the push stands until the next pass.
        assert!(given || by(&pile, topic).is_none(), "{nth}");
        assert_eq!(pile.main(), main, "{nth}");
        assert!(!lands(&pile, topic), "{nth}");
        assert_eq!(by(&pile, topic), None, "{nth}");
    });
}

#[test]
#[ignore = "requires host Git"]
fn what_the_owner_takes_back_while_a_pass_judges_does_not_land() {
    let pile = pile(KEEPS);
    let act = |topic: &str| {
        stands(&pile, topic);
        line::act(&pile.f, "cancel-landing", topic);
    };
    at_every_step(&pile, act, |topic, nth, _, main| {
        assert_eq!(pile.main(), main, "{nth}");
        assert!(!lands(&pile, topic), "{nth}");
        assert_eq!(by(&pile, topic), None, "{nth}");
    });
}

/// Between the approval and the landing the pass looks once more.
#[test]
#[ignore = "requires host Git"]
fn access_that_ends_while_a_pass_judges_is_seen_before_the_landing() {
    let pile = pile(KEEPS);
    let last = std::cell::Cell::new(2);
    let becomes = |access: &str| {
        let previous = last.replace(last.get() + 1).to_string();
        let grant = "refs/heads/";
        pile.f
            .run(&["set-agent", "repo", "alpha", &previous, grant, access]);
    };
    let after = std::cell::Cell::new(false);
    let act = |_: &str| becomes("off");
    at_every_step(&pile, act, |topic, nth, given, main| {
        assert!(given || by(&pile, topic).is_none(), "{nth}");
        // Once the landing itself is under way, it goes through.
        if !after.replace(given) {
            assert_eq!(pile.main(), main, "{nth}");
            assert!(!lands(&pile, topic), "{nth}");
            assert_eq!(by(&pile, topic), None, "{nth}");
        }
        becomes("trusted-sha1");
    });
}

#[test]
#[ignore = "requires host Git"]
fn a_new_policy_while_a_pass_judges_is_the_one_that_counts() {
    let pile = pile(KEEPS);
    let becomes = |rules: &str| {
        pile.start(TOP, &pile.main());
        pile.push(TOP, POLICY, rules);
        pile.prepare();
        pile.land(TOP);
    };
    let act = |_: &str| becomes("auto-land 1\napprove-agents\nkeep a/\n");
    at_every_step(&pile, act, |topic, nth, given, main| {
        assert!(given || by(&pile, topic).is_none(), "{nth}");
        assert_eq!(pile.main(), main, "{nth}");
        assert!(!lands(&pile, topic), "{nth}");
        assert_eq!(by(&pile, topic), None, "{nth}");
        becomes(KEEPS);
    });
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_with_too_many_commits_asks_the_owner() {
    let pile = pile(KEEPS);
    pile.start(LOWER, &pile.base);
    pile.f.git(&["checkout", "-q", &local(LOWER)]);
    for n in 0..256 {
        let says = format!("n{n}");
        pile.f.git(&["commit", "-q", "--allow-empty", "-m", &says]);
    }
    pile.f.git(&["checkout", "-q", "work"]);
    pile.push(LOWER, FREE, "free\n");
    let why = "it has too many commits to compare with other PRs";
    asks(&pile, LOWER, why, "too many");
}

/// A pass that ends an approval leaves the one that the owner put on hold
/// since it looked.
#[test]
#[ignore = "requires host Git"]
fn a_hold_while_a_pass_ends_the_approval_is_kept() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    let mut held = [false; 2];
    for nth in 0.. {
        let topic = format!("refs/heads/work/n{nth}");
        pile.start(&topic, &pile.main());
        pile.push(&topic, &format!("a/n{nth}.rs"), "free\n");
        pile.prepare();
        f.run(LAND);
        assert!(policy(&pile, &topic), "{nth}");
        pile.push(&topic, KEY, "new\n");
        pile.prepare();
        let mut done = None;
        let (_, reached) = group::pass_at(f, nth, || {
            let stood = policy(&pile, &topic);
            if stood {
                line::act(f, "hold-landing", &topic);
            }
            done = Some(stood);
        });
        if !reached {
            assert_eq!(held, [true; 2]);
            break;
        }
        let stood = done.unwrap();
        assert_eq!(policy(&pile, &topic), stood, "{nth}");
        if let Some(seen) = held.get_mut(usize::from(stood)) {
            *seen = true;
        }
        close(&pile, &topic);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_reason_that_is_gone_is_not_told_again() {
    let pile = pile(KEEPS);
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, FREE, "free\n");
    pile.prepare();
    pass(&pile, LOWER);
    assert!(opinion::remarks::tell(f, &[LOWER, "hold"], "Rename it."));
    f.run(LAND);
    let says = "the owner asked for a fix";
    assert!(visible(&pile.page(LOWER)).contains(says));
    f.run(&["lift-hold", "repo", LOWER]);
    // No PR lands, so that this one stays open.
    f.run(&["pause-landing", "repo"]);
    f.run(LAND);
    assert!(policy(&pile, LOWER));
    line::act(f, "cancel-landing", LOWER);
    let page = visible(&pile.page(LOWER));
    assert!(!page.contains(says), "{page}");
}

#[test]
#[ignore = "requires host Git"]
fn a_lost_or_damaged_note_approves_nothing() {
    let pile = pile(KEEPS);
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, KEY, "new\n");
    asks(&pile, LOWER, "it touches a/key", "as noted");
    let name = format!("asks-owner-{}", pile.ticket(LOWER));
    let note = pile.f.scratch.join("repo").join(name);
    assert_eq!(fs::read_to_string(&note).unwrap(), "kept\na/key\n");
    let main = pile.main();
    for text in [None, Some(""), Some("free\n"), Some("kept\n"), Some("\0")] {
        fs::remove_file(&note).unwrap();
        if let Some(text) = text {
            fs::write(&note, text).unwrap();
        }
        let page = visible(&pile.page(LOWER));
        assert!(!page.contains("Waits for your approval"), "{page}");
        pile.f.run(LAND);
        assert_eq!((pile.main(), by(&pile, LOWER)), (main.clone(), None));
        // A pass that begins anew says it again.
        assert_eq!(fs::read_to_string(&note).unwrap(), "kept\na/key\n");
    }
}
