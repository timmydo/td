//! The owner's direct move of protected main to a branch's exact tip.
use super::mirror::{bare, landed, register, send};
use super::ssh::{fixture, git_ssh, land_files, pin_of, read};
use super::*;

const WHY: &str = "catch up with history that already passed";
pub(super) const REWIND: &str = "refs/heads/rewind";

pub(super) fn set_main(f: &Fixture, branch: &str, old: &str) -> String {
    let mut args = vec!["set-main", "repo", branch, old];
    args.extend(WHY.split(' '));
    let out = f.run(&args);
    assert_eq!(out, "Agents can read this reason in the landing log\n");
    // The newest landing-log line is this move; return its ID.
    let log = f.run(&["landing-log", "repo"]);
    let last = log.lines().last().unwrap();
    let fields: Vec<&str> = last.splitn(10, ' ').collect();
    assert_eq!(fields.get(3), Some(&"set-main"), "{last}");
    fields.get(1).unwrap().to_string()
}

/// A branch the operator imports at a commit off `base` that main lacks.
pub(super) fn rewind_branch(f: &Fixture, base: &str, file: &str) -> String {
    let back = f.git(&["rev-parse", "--abbrev-ref", "HEAD"]);
    f.git(&["checkout", "-B", "rewind", base]);
    fs::write(f.scratch.join(file), "rewound").unwrap();
    f.git(&["add", file]);
    f.git(&["commit", "-m", "rewound"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    f.git(&["bundle", "create", "rewind.bundle", REWIND]);
    f.run(&["update-refs", "repo", REWIND, "-", "rewind.bundle"]);
    f.git(&["checkout", &back]);
    tip
}

fn main_tip(f: &Fixture) -> String {
    let refs = f.run(&["show-ref", "repo"]);
    refs.lines()
        .find_map(|l| l.strip_suffix(&format!(" {MAIN}")))
        .unwrap()
        .to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn fast_forward_main_to_a_branch_and_record_it() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        let one = f.submit("one");
        let two = f.submit("two");
        // Malformed requests, an unknown branch, main itself, a stale
        // lease and bad reasons change nothing.
        let refs = f.run(&["ref-log", "repo"]);
        for bad in [
            &["set-main", "repo", TOPIC, &base][..],
            &["set-main", "repo", TOPIC, &one, WHY],
            &["set-main", "repo", TOPIC, "nonsense", WHY],
            &["set-main", "repo", "refs/heads/missing", &base, WHY],
            &["set-main", "repo", MAIN, &base, WHY],
            &["set-main", "repo", "main", &base, WHY],
            &["set-main", "repo", TOPIC, &base, "tab\there"],
            &["set-main", "repo", TOPIC, &base, &"x".repeat(201)],
            &["set-main", "repo", TOPIC, &base, "\u{202e}"],
            &["set-main", "/dev/null", TOPIC, &base, WHY],
        ] {
            f.reject(bad);
        }
        let moved = f
            .command(&["set-main", "repo", TOPIC, &one, WHY])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&moved.stderr),
            "td-forge: main is not at the expected commit\n"
        );
        assert_eq!(f.run(&["ref-log", "repo"]), refs);
        let id = set_main(&f, TOPIC, &base);
        f.db.restart();
        // Main is the branch's exact tip; the branch is retired with it.
        assert_eq!(
            f.run(&["ref-log", "repo"]),
            format!("{refs}5 {MAIN} {base} {two}\n5 {TOPIC} {two} -\n")
        );
        assert_eq!(main_tip(&f), two);
        f.run(&["fsck", "repo", MAIN, &two]);
        let log = f.run(&["landing-log", "repo"]);
        let fields: Vec<&str> = log.trim_end().splitn(10, ' ').collect();
        let [g, logged, branch, op, kind, actor, old, new, at, reason]: [&str; 10] =
            fields.try_into().unwrap();
        assert_eq!(
            [g, logged, branch, op, kind, actor, old, new, reason],
            ["5", &id, TOPIC, "set-main", "forward", "operator", &base, &two, WHY]
        );
        assert!(at.parse::<u64>().unwrap() > 1_700_000_000_000);
        assert_eq!(
            f.run(&["review-audit", "repo", &id]),
            format!("5 set-main operator {at} forward {base} {two} {TOPIC} {WHY}\n")
        );
        f.reject(&["review-audit", "repo", &"c".repeat(64)]);
        // The move is not repeated, and later pushes start from it.
        f.reject(&["set-main", "repo", TOPIC, &base, WHY]);
        f.reopen();
        let three = f.submit("three");
        let pin = format!("7:{three}");
        let p = prepare(&f, &pin, &two, &three, "0");
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        f.run(&p.land());
        f.run(&["fsck", "repo", MAIN, &three]);
        assert_eq!(f.run(&["landing-log", "repo"]).lines().count(), 2);
        let page = review::view(&f, "");
        assert!(page.contains("Main set by the owner"), "{page}");
        assert!(page.contains("<li>Fast-forward from <bdi>") && !page.contains("Generation"));
        assert!(page.contains(WHY) && page.contains(&format!("<code>{two}</code>")));
    }
}

#[test]
#[ignore = "requires host Git"]
fn rewrite_main_and_seed_later_agent_pushes() {
    let (f, base) = fixture("sha1");
    let origin = "host:td.git";
    // The agent's key reaches no operator command.
    read(&f, &format!("set-main {TOPIC} {base} {WHY}"), false);
    let landed = land_files(&f, &[("upstream", "landed")]);
    assert_eq!(main_tip(&f), landed);
    let rewound = rewind_branch(&f, &base, "recovered");
    let id = set_main(&f, REWIND, &landed);
    assert_eq!(main_tip(&f), rewound);
    assert!(!f.run(&["show-ref", "repo"]).contains(REWIND));
    f.run(&["fsck", "repo", MAIN, &rewound]);
    let log = f.run(&["landing-log", "repo"]);
    assert!(
        log.lines().last().unwrap().contains(&format!(
            " {REWIND} set-main rewrite operator {landed} {rewound} "
        )),
        "{log}"
    );
    assert!(f
        .run(&["review-audit", "repo", &id])
        .contains(&format!(" rewrite {landed} {rewound} {REWIND} {WHY}")));
    // Reads serve the new main; the old one stays only in history.
    let remote = git_ssh(&f, &["ls-remote", origin], true);
    assert!(remote.contains(&format!("{rewound}\t{MAIN}")), "{remote}");
    git_ssh(&f, &["fetch", origin, MAIN], true);
    assert_eq!(f.git(&["rev-parse", "FETCH_HEAD"]), rewound);
    // A push based on the new main seeds from that main state.
    f.git(&["checkout", "-b", "work/topic", &rewound]);
    fs::write(f.scratch.join("mine"), "mine").unwrap();
    f.git(&["add", "mine"]);
    f.git(&["commit", "-m", "mine"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let before = f.run(&["ref-log", "repo"]);
    git_ssh(&f, &["push", origin, "HEAD"], true);
    let seeded = f.run(&["ref-log", "repo"]);
    let added = seeded.strip_prefix(&before).unwrap();
    let lines: Vec<&str> = added.lines().collect();
    assert_eq!(lines.len(), 2, "{added}");
    assert!(lines
        .first()
        .unwrap()
        .ends_with(&format!(" {TOPIC} - {rewound}")));
    assert!(lines
        .get(1)
        .unwrap()
        .ends_with(&format!(" {TOPIC} {rewound} {tip}")));
    f.run(&["fsck", "repo", TOPIC, &tip]);
    // It lands on the rewritten main by the ordinary path.
    let pin = pin_of(&f, TOPIC);
    let p = prepare(&f, &pin, &rewound, &tip, "0");
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    f.run(&p.land());
    f.run(&["fsck", "repo", MAIN, &p.tip]);
    assert_eq!(
        f.run(&["cat-path", "repo", MAIN, &p.tip, "recovered"]),
        "rewound"
    );
    f.reject(&["cat-path", "repo", MAIN, &p.tip, "upstream"]);
}

#[test]
#[ignore = "requires host Git"]
fn open_candidates_go_stale_and_reprepare_without_old_markers() {
    let (f, base) = start("sha1", "branch");
    let moved = advance_main(&f, &base, 4);
    for file in ["a", "b"] {
        fs::write(f.scratch.join(file), file).unwrap();
        f.git(&["add", file]);
        f.git(&["commit", "-m", file]);
        f.push();
    }
    let a = f.git(&["rev-parse", "HEAD~1"]);
    let b = f.git(&["rev-parse", "HEAD"]);
    let pin = format!("7:{b}");
    // Land a prefix, rebased: the branch now carries an integration marker.
    let p = prepare(&f, &pin, &moved, &a, "0");
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    f.run(&p.land());
    let q = prepare(&f, &pin, &p.tip, &b, "1");
    assert_eq!(q.source, a);
    // Main returns to its state before the landing.
    f.git(&["branch", "rewind", &moved]);
    f.git(&["bundle", "create", "rewind.bundle", REWIND]);
    f.run(&["update-refs", "repo", REWIND, "-", "rewind.bundle"]);
    set_main(&f, REWIND, &p.tip);
    assert!(q.status(&f).starts_with("stale "));
    f.reject(&q.land());
    f.run(&["prepare-queue", "repo", "Scheduler <s@example.test>"]);
    let log = f.run(&["candidate-log", "repo", TOPIC, &pin]);
    let row: Vec<&str> = log.lines().last().unwrap().split_whitespace().collect();
    // The whole branch replays again, from the branch's real base.
    assert_eq!(row.first(), Some(&"3"));
    assert_eq!(row.get(2), Some(&base.as_str()));
    assert_eq!(row.get(3), Some(&b.as_str()));
    assert_eq!(row.get(4), Some(&moved.as_str()));
    let queue = f.run(&["queue", "repo"]);
    assert!(queue.starts_with(&format!("{moved} ")), "{queue}");
    assert!(queue.contains(&format!(" unchecked {} ", row.get(1).unwrap())));
}

#[test]
#[ignore = "requires host Git"]
fn mirrors_publish_a_move_and_lease_a_rewrite() {
    let (mut f, base) = start("sha1", "branch");
    let recv = receiver();
    for path in ["peer", "strict"] {
        bare(&f, path, "sha1");
        f.git(&["push", path, &format!("{base}:{MAIN}")]);
    }
    git(
        &f.scratch.join("strict"),
        &["config", "receive.denyNonFastForwards", "true"],
    );
    let a = landed(&f, &base, 3, "first");
    for path in ["peer", "strict"] {
        register(&f, path, &a, &base);
        send(&f, path, &a);
    }
    // A fast-forward publishes as a landing does.
    f.reopen();
    let two = f.submit("two");
    let forward = Plan {
        ticket: set_main(&f, TOPIC, &a.tip),
        source: String::new(),
        tip: two.clone(),
        context: String::new(),
    };
    let row = f.run(&["mirror-status", "repo", "peer"]);
    assert!(
        row.starts_with(&format!(
            "peer pending 4 {} 7 {} {two} ",
            a.tip, forward.ticket
        )),
        "{row}"
    );
    let page = review::view(&f, "mirrors=");
    assert!(
        page.contains("main set by the owner (fast-forward)"),
        "{page}"
    );
    for path in ["peer", "strict"] {
        send(&f, path, &forward);
    }
    // A rewrite sends the whole snapshot, leased on the previous main.
    let rewound = rewind_branch(&f, &base, "recovered");
    let rewrite = Plan {
        ticket: set_main(&f, REWIND, &two),
        source: String::new(),
        tip: rewound.clone(),
        context: String::new(),
    };
    assert!(review::view(&f, "mirrors=").contains("rewrite, published with a lease"));
    send(&f, "peer", &rewrite);
    assert!(f
        .run(&["mirror-status", "repo", "peer"])
        .starts_with(&format!("peer current 9 {rewound} 0 - - ")));
    // A receiver that cannot store the pack, as on a full disk, failed
    // transiently: the rewrite stays queued for retry.
    let objects = f.scratch.join("strict").join("objects");
    let mode = |m| {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&objects, fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o555);
    let failed = f
        .command(&[
            "publish",
            "repo",
            "strict",
            &rewrite.ticket,
            &rewound,
            "2",
            "--",
            &recv,
            "strict",
        ])
        .output()
        .unwrap();
    mode(0o755);
    assert!(!failed.status.success());
    let status = f.run(&["mirror-status", "repo", "strict"]);
    assert!(
        status.starts_with(&format!(
            "strict retry 7 {two} 9 {} {rewound} 3 ",
            rewrite.ticket
        )),
        "{status}"
    );
    let strict = |page: String| page.split_once("<h2>strict</h2>").unwrap().1.to_owned();
    let page = strict(review::view(&f, "mirrors="));
    assert!(
        page.contains(&format!("main at <code>{}</code>", &two[..12]))
            && page.contains(", failed: the destination did not confirm the update</p>"),
        "{page}"
    );
    // A destination that refuses it needs the owner: nothing retries it,
    // and a live publisher stops.
    let mut live = f
        .command(&["publish-live", "repo", "strict", "1", "--", &recv, "strict"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + HANG;
    let exit = loop {
        if let Some(exit) = live.try_wait().unwrap() {
            break exit;
        }
        let late = std::time::Instant::now() > deadline;
        if late {
            live.kill().unwrap();
        }
        assert!(!late, "publish-live kept running after the refusal");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(!exit.success());
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut live.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(stderr.contains("refused the rewrite"), "{stderr}");
    let status = f.run(&["mirror-status", "repo", "strict"]);
    assert!(
        status.starts_with(&format!(
            "strict refused 7 {two} 9 {} {rewound} 4 ",
            rewrite.ticket
        )),
        "{status}"
    );
    let log = f.run(&["mirror-log", "repo", "strict"]);
    assert!(
        log.ends_with(&format!(
            "3 9 {t} retry -\n4 9 {t} refused -\n",
            t = rewrite.ticket
        )),
        "{log}"
    );
    let page = strict(review::view(&f, "mirrors="));
    assert!(
        page.contains("Refused, needs the owner")
            && page.contains(", refused: the destination would not accept the rewrite of main</p>"),
        "{page}"
    );
    f.reject(&["publish-queue", "repo", "strict", "--", &recv, "strict"]);
    assert_eq!(f.run(&["mirror-log", "repo", "strict"]), log);
    assert_eq!(
        git(&f.scratch.join("strict"), &["rev-parse", MAIN]).trim_end(),
        two
    );
    assert!(review::view(&f, "mirrors=").contains("Refused, needs the owner"));
    f.db.restart();
    // Once the owner lets the destination accept it, an explicit retry
    // publishes it.
    git(
        &f.scratch.join("strict"),
        &["config", "receive.denyNonFastForwards", "false"],
    );
    send(&f, "strict", &rewrite);
    assert!(f
        .run(&["mirror-status", "repo", "strict"])
        .starts_with("strict current 9 "));
    // A move of main can also be a new destination's first entry.
    f.run(&[
        "add-mirror",
        "repo",
        "late",
        &rewrite.ticket,
        &rewound,
        &two,
        "--",
        &recv,
        "late",
    ]);
    assert!(f
        .run(&["mirror-status", "repo", "late"])
        .starts_with(&format!(
            "late pending 0 {two} 9 {} {rewound} ",
            rewrite.ticket
        )));
}

#[test]
#[ignore = "requires host Git"]
fn landings_and_mirrors_survive_the_set_main_migration() {
    use td_db_types::Value::{Bool, Bytes, Text, Uint};
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    const OLD: &str = "refs/heads/old";
    // The probe's steps through every later version, also when the
    // server restarts after each prepare, begin and activate.
    for interrupt in [&[][..], &["prepare", "begin", "activate"]] {
        let mut f = Fixture {
            db: Database::start_at(3),
            scratch: TempDir::new("forge-inbox").unwrap(),
            hands: Hands::default(),
        };
        f.git(&["init", "--object-format=sha1", "-b", "main"]);
        f.git(&["commit", "--allow-empty", "-m", "base"]);
        let base = f.git(&["rev-parse", "HEAD"]);
        let tree = f.git(&["rev-parse", "HEAD^{tree}"]);
        f.git(&["bundle", "create", "base.bundle", MAIN]);
        // What the previous build stored: a landing on protected main,
        // already published to a mirror.
        let ready =
            f.db.call_as(support::earlier(3), "initialize", &[Text("sha1")]);
        let epoch = ready.store_epoch;
        let bundle = fs::read(f.scratch.join("base.bundle")).unwrap();
        let start = bundle.windows(2).position(|w| w == b"\n\n").unwrap() + 2;
        let pack = bundle.get(start..).unwrap();
        let digest = Sha256::digest(pack);
        let objects = f
            .scratch
            .join("repo")
            .join(format!("objects-{}", hex(&ready.store_id)));
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&objects)
                .unwrap();
        }
        fs::write(objects.join(hex(&digest)), pack).unwrap();
        let size = pack.len() as u64;
        for (g, name, received) in [(1, MAIN, false), (2, OLD, true)] {
            f.db.call_as(support::earlier(3), "advance", &[Uint(g - 1)]);
            f.db.call_as(
                support::earlier(3),
                "publish",
                &[
                    Uint(g),
                    Uint(0),
                    Text(name),
                    Text("-"),
                    Text(&base),
                    Bytes(&digest),
                    Uint(size),
                    Bool(received),
                    Bytes(&[0; 32]),
                    Uint(0),
                ],
            );
        }
        f.db.call_as(
            support::earlier(3),
            "protect",
            &[Text(&base), Uint(0), Text("topic"), Bytes(&[0xaa; 32])],
        );
        let (ticket, context, evidence) = ([1; 32], [4; 32], [0xbb; 32]);
        f.db.call_as(
            support::earlier(3),
            "prepare",
            &[
                Text(OLD),
                Uint(2),
                Text(&base),
                Uint(0),
                Bytes(&ticket),
                Bytes(&epoch),
                Text(&base),
                Text(&base),
                Text(&base),
                Text(&tree),
                Bytes(WHO.as_bytes()),
                Uint(0),
                Uint(1),
                Bytes(&context),
                Text(&base),
                Uint(1),
            ],
        );
        f.db.call_as(
            support::earlier(3),
            "start_check",
            &[Text(OLD), Uint(2), Text(&base), Bytes(&context), Uint(0)],
        );
        f.db.call_as(
            support::earlier(3),
            "finish_check",
            &[
                Text(OLD),
                Uint(2),
                Text(&base),
                Bytes(&context),
                Uint(1),
                Text("pass"),
                Bytes(&evidence),
                Uint(5),
            ],
        );
        f.db.call_as(
            support::earlier(3),
            "approve",
            &[
                Bytes(&ticket),
                Bytes(&epoch),
                Text(&base),
                Uint(1),
                Bytes(&evidence),
                Uint(0),
                Bytes(&[0; 32]),
            ],
        );
        f.db.call_as(support::earlier(3), "advance", &[Uint(2)]);
        f.db.call_as(
            support::earlier(3),
            "land",
            &[
                Bytes(&ticket),
                Bytes(&epoch),
                Text(&base),
                Uint(1),
                Bytes(&evidence),
                Uint(3),
                Bytes(&digest),
                Uint(size),
                Bytes(&digest),
                Uint(0),
                Uint(0),
                Uint(0),
                Bytes(&[0; 32]),
                Uint(0),
            ],
        );
        let recv = receiver();
        let mut binding = Sha256::new();
        binding.update(b"td-forge receive-pack argv v1\0");
        for arg in [recv.as_str(), "peer"] {
            binding.update(&(arg.len() as u32).to_be_bytes());
            binding.update(arg.as_bytes());
        }
        let binding = binding.finalize();
        f.db.call_as(
            support::earlier(3),
            "add_mirror",
            &[
                Text("peer"),
                Bytes(&binding),
                Bytes(&epoch),
                Bytes(&ticket),
                Text(&base),
                Text("-"),
            ],
        );
        f.db.call_as(
            support::earlier(3),
            "start_delivery",
            &[
                Text("peer"),
                Bytes(&binding),
                Bytes(&epoch),
                Uint(0),
                Uint(3),
                Bytes(&ticket),
                Uint(0),
            ],
        );
        f.db.call_as(
            support::earlier(3),
            "finish_delivery",
            &[
                Text("peer"),
                Bytes(&epoch),
                Uint(1),
                Bytes(&ticket),
                Text("sent"),
                Text(&base),
            ],
        );
        f.reject(&["landing-log", "repo"]);
        assert_eq!(
            f.db.migrate(interrupt),
            support::migration_steps(3, interrupt)
        );
        // The stored landing and delivery read as before.
        let t = hex(&ticket);
        let landing = f.run(&["landing-log", "repo"]);
        assert!(landing.starts_with(&format!("3 {t} {OLD} 2:{base} ")));
        assert_eq!(landing.lines().count(), 1);
        assert!(f
            .run(&["mirror-status", "repo", "peer"])
            .starts_with(&format!("peer current 3 {base} 0 - - 1 ")));
        assert_eq!(
            f.run(&["mirror-log", "repo", "peer"]),
            format!("1 3 {t} sent {base}\n")
        );
        // A confirmation from before times were recorded invents none.
        let page = review::view(&f, "mirrors=");
        assert!(
            page.contains(&format!(
                "main at <code>{}</code> &middot; confirmed before times were recorded</p>",
                &base[..12]
            )) && !page.contains("Last try"),
            "{page}"
        );
        // New work moves main by set-main, and the mirror publishes it.
        f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
        f.git(&["checkout", "-b", "work"]);
        let tip = f.submit("after the migration");
        let id = set_main(&f, TOPIC, &base);
        bare(&f, "peer", "sha1");
        f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
        let moved = Plan {
            ticket: id.clone(),
            source: String::new(),
            tip: tip.clone(),
            context: String::new(),
        };
        send(&f, "peer", &moved);
        assert_eq!(
            f.run(&["mirror-log", "repo", "peer"]),
            format!("1 3 {t} sent {base}\n2 6 {id} sent {tip}\n")
        );
        let page = review::view(&f, "mirrors=");
        assert!(
            page.contains(&format!(
                "main at <code>{}</code> &middot; confirmed 20",
                &tip[..12]
            )) && !page.contains("before times"),
            "{page}"
        );
        assert_eq!(f.run(&["landing-log", "repo"]).lines().count(), 2);
        // The history the earlier build wrote lists after the migration
        // beside deletions, past one query's 16 generations, and a
        // repack's equal-tip entry.
        let mut history = format!(
            "1 {MAIN} - {base}\n2 {OLD} - {base}\n3 {MAIN} {base} {base}\n3 {OLD} {base} -\n\
             4 {TOPIC} - {base}\n5 {TOPIC} {base} {tip}\n6 {MAIN} {base} {tip}\n6 {TOPIC} {tip} -\n"
        );
        let rewound = rewind_branch(&f, &base, "rewound");
        f.run(&["update-refs", "repo", REWIND, &rewound, "-"]);
        for g in (7..17).step_by(2) {
            if g > 7 {
                f.run(&["update-refs", "repo", REWIND, "-", "rewind.bundle"]);
                f.run(&["update-refs", "repo", REWIND, &rewound, "-"]);
            }
            history += &format!("{g} {REWIND} - {rewound}\n{} {REWIND} {rewound} -\n", g + 1);
        }
        f.run(&["repack-main", "repo"]);
        history += &format!("17 {MAIN} {tip} {tip}\n");
        assert_eq!(f.run(&["ref-log", "repo"]), history);
    }
}

#[test]
#[ignore = "requires host Git"]
fn set_main_needs_protection_and_a_new_tip() {
    let f = Fixture::new("sha1");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
    f.git(&["checkout", "-b", "work"]);
    let tip = f.submit("one");
    let refs = f.run(&["ref-log", "repo"]);
    f.reject(&["set-main", "repo", TOPIC, &base, WHY]);
    assert_eq!(f.run(&["ref-log", "repo"]), refs);
    f.run(&["protect-main", "repo", &base, "0", "branch", SUITE]);
    const SAME: &str = "refs/heads/same";
    f.run(&["fork-ref", "repo", MAIN, &base, SAME]);
    let same = f
        .command(&["set-main", "repo", SAME, &base, WHY])
        .output()
        .unwrap();
    assert!(!same.status.success());
    assert_eq!(
        String::from_utf8_lossy(&same.stderr),
        "td-forge: main is already at that commit\n"
    );
    let id = set_main(&f, TOPIC, &base);
    assert_eq!(main_tip(&f), tip);
    // A set ID is no landing ticket.
    f.reject(&["landed-bundle", "repo", &id, &tip]);
    f.reject(&["candidate-status", "repo", &id]);
}

#[test]
#[ignore = "requires host Git"]
fn landing_log_pages_interleave_landings_and_sets() {
    let (f, base) = start("sha1", "branch");
    let mut main = base;
    let mut kinds = Vec::new();
    for i in 0..40 {
        if !f
            .run(&["show-ref", "repo"])
            .contains(&format!(" {TOPIC}\n"))
        {
            f.run(&["fork-ref", "repo", MAIN, &main, TOPIC]);
        }
        let tip = f.submit(&format!("step {i}"));
        if i % 10 == 5 {
            let pin = pin_of(&f, TOPIC);
            let p = prepare(&f, &pin, &main, &tip, "0");
            p.pass(&f, &pin, 0);
            p.approve(&f, "1");
            f.run(&p.land());
            kinds.push("landing");
        } else {
            set_main(&f, TOPIC, &main);
            kinds.push("set-main");
        }
        main = tip;
    }
    let log = f.run(&["landing-log", "repo"]);
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 40);
    let mut last = 0;
    for (line, kind) in lines.iter().zip(&kinds) {
        let fields: Vec<&str> = line.split(' ').collect();
        let g: u64 = fields.first().unwrap().parse().unwrap();
        assert!(g > last, "{log}");
        last = g;
        assert_eq!(fields.get(3) == Some(&"set-main"), *kind == "set-main");
    }
    let middle = lines.get(19).unwrap().split(' ').next().unwrap();
    let rest = f.run(&["landing-log", "repo", middle]);
    assert_eq!(rest.lines().collect::<Vec<_>>(), lines.get(20..).unwrap());
    assert!(lines.last().unwrap().contains(&main));
}
