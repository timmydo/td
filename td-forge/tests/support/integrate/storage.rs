//! How main's stored history grows with landings.
use super::*;

const OTHER: &str = "refs/heads/work/other";

fn push_to(f: &Fixture, branch: &str) -> String {
    let root = f.scratch.path();
    let url = format!("file://{}/repo", root.display());
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {branch}"#);
    git_run(
        root,
        &["push", &receive, &url, &format!("HEAD:{branch}")],
        f.db.run(),
    );
    f.git(&["rev-parse", "HEAD"])
}

fn main_tip(f: &Fixture) -> String {
    let refs = f.run(&["show-ref", "repo"]);
    refs.lines()
        .find_map(|l| l.strip_suffix(&format!(" {MAIN}")))
        .unwrap()
        .to_owned()
}

/// Fetch main, which a rebuilding landing rewrote, into the work tree.
fn fetch_main(f: &Fixture) -> String {
    let root = f.scratch.path();
    let url = format!("file://{}/repo", root.display());
    let upload = format!(r#"--upload-pack="$TD_FORGE_TEST" upload-ref {MAIN}"#);
    git_run(root, &["fetch", "-q", &upload, &url, MAIN], f.db.run());
    let main = main_tip(f);
    assert_eq!(f.git(&["rev-parse", "FETCH_HEAD"]), main);
    main
}

/// Prepare, approve without checks and land the branch's submission
/// onto main's current tip.
fn land_branch(f: &Fixture, branch: &str, tip: &str) {
    f.run(&approve_branch(f, branch, tip).land());
}

/// Prepare and approve the branch's submission without checks.
fn approve_branch(f: &Fixture, branch: &str, tip: &str) -> Plan {
    let inbox = f.run(&["inbox", "repo"]);
    let revision = inbox
        .lines()
        .find_map(|l| l.strip_suffix(&format!(" {branch} {tip}")))
        .unwrap();
    let pin = format!("{revision}:{tip}");
    let p = plan_on(f, branch, &pin, &main_tip(f), tip, "0");
    f.run(&[
        "override-checks",
        "repo",
        &p.ticket,
        &p.tip,
        "no",
        "builder",
    ]);
    f.run(&["approve", "repo", &p.ticket, &p.tip, "0", "-"]);
    p
}

type Sizes = std::collections::BTreeMap<std::path::PathBuf, u64>;

fn sizes(f: &Fixture) -> Sizes {
    packs(f.scratch.path())
        .into_iter()
        .map(|p| {
            let size = fs::metadata(&p).unwrap().len();
            (p, size)
        })
        .collect()
}

fn large(edit: usize) -> String {
    (0..8000)
        .map(|n| {
            if n == edit {
                format!("line {n} was edited by a landing\n")
            } else {
                format!("line {n} of a large document every landing edits\n")
            }
        })
        .collect()
}

/// Land the large file, then edit it in rounds that each land a second
/// branch first, so the edit lands by rebuilding onto a moved main.
/// Returns the bytes each rebuilding landing added to storage.
fn rebuild_rounds(f: &Fixture, rounds: usize) -> Vec<u64> {
    fs::write(f.scratch.join("large"), large(usize::MAX)).unwrap();
    f.git(&["add", "large"]);
    f.git(&["commit", "-m", "large"]);
    let tip = push_to(f, TOPIC);
    land_branch(f, TOPIC, &tip);
    (0..rounds).map(|round| rebuild_round(f, round)).collect()
}

fn rebuild_round(f: &Fixture, round: usize) -> u64 {
    let main = fetch_main(f);
    f.run(&["fork-ref", "repo", MAIN, &main, TOPIC]);
    f.run(&["fork-ref", "repo", MAIN, &main, OTHER]);
    f.git(&["checkout", "-q", "-B", "edit", &main]);
    fs::write(f.scratch.join("large"), large(round * 97)).unwrap();
    f.git(&["commit", "-q", "-am", "edit"]);
    let edit = push_to(f, TOPIC);
    f.git(&["checkout", "-q", "-B", "other", &main]);
    fs::write(f.scratch.join("other"), round.to_string()).unwrap();
    f.git(&["add", "other"]);
    f.git(&["commit", "-q", "-m", "other"]);
    let other = push_to(f, OTHER);
    land_branch(f, OTHER, &other);
    let before = sizes(f);
    land_branch(f, TOPIC, &edit);
    let main = main_tip(f);
    assert_ne!(main, edit, "the edit was rebased onto the other branch");
    f.run(&["fsck", "repo", MAIN, &main]);
    assert_eq!(
        f.run(&["cat-path", "repo", MAIN, &main, "large"]),
        large(round * 97)
    );
    added(&before, &sizes(f))
}

fn added(before: &Sizes, after: &Sizes) -> u64 {
    after
        .iter()
        .filter(|(p, _)| !before.contains_key(*p))
        .map(|(_, n)| n)
        .sum()
}

#[test]
#[ignore = "requires host Git"]
fn a_rebuilt_landing_stores_an_edit_as_a_delta() {
    for format in ["sha1", "sha256"] {
        let (f, _) = start(format, "branch");
        let whole = large(0).len() as u64;
        let added = rebuild_rounds(&f, 3);
        // Each landing stores the edit against main's copy of the file,
        // not the file again: a commit, two trees and a short delta.
        for n in &added {
            assert!(
                *n < whole / 16,
                "{format}: a landing added {n} bytes for a {whole} byte file"
            );
        }
    }
}

/// Promote edits of the large file pushed whole and uncompressed, so
/// main holds them as landings stored every object before deltas.
fn whole_promotions(f: &Fixture, rounds: usize) {
    for round in 0..rounds {
        let main = main_tip(f);
        if !f
            .run(&["show-ref", "repo"])
            .contains(&format!(" {TOPIC}\n"))
        {
            f.run(&["fork-ref", "repo", MAIN, &main, TOPIC]);
        }
        fs::write(f.scratch.join("large"), large(round * 89)).unwrap();
        f.git(&["add", "large"]);
        f.git(&["commit", "-q", "-m", "whole"]);
        let root = f.scratch.path();
        let url = format!("file://{}/repo", root.display());
        let options = ["-c", "core.compression=0", "-c", "pack.window=0"];
        let push = [
            &options[..],
            &["push", RECEIVE, &url, "HEAD:refs/heads/work/topic"],
        ];
        git_run(root, &push.concat(), f.db.run());
        let tip = f.git(&["rev-parse", "HEAD"]);
        land_branch(f, TOPIC, &tip);
        assert_eq!(main_tip(f), tip, "promoted");
    }
}

#[test]
#[ignore = "requires host Git"]
fn repack_main_consolidates_and_survives_a_crash() {
    let (f, _) = start("sha1", "branch");
    f.reject(&["repack-main", "repo"]);
    whole_promotions(&f, 6);
    // A candidate approved before the repack lands after it.
    f.run(&["fork-ref", "repo", MAIN, &main_tip(&f), TOPIC]);
    fs::write(f.scratch.join("small"), "small\n").unwrap();
    f.git(&["add", "small"]);
    f.git(&["commit", "-q", "-m", "small"]);
    let small = push_to(&f, TOPIC);
    let pending = approve_branch(&f, TOPIC, &small);
    let main = main_tip(&f);
    let log = f.run(&["ref-log", "repo"]);
    let before = sizes(&f);
    let mut crashed = before.clone();
    if cfg!(debug_assertions) {
        // Killed once its pack is durable, the repack changed nothing:
        // main still names its old packs, and the new one is unreferenced.
        let r = f
            .command(&["repack-main", "repo"])
            .env("TD_FORGE_TEST_REPACK_CRASH", "1")
            .output()
            .unwrap();
        assert_eq!(r.status.code(), Some(71), "{r:?}");
        assert!(r.stdout.is_empty());
        assert_eq!(f.run(&["ref-log", "repo"]), log);
        f.run(&["fsck", "repo", MAIN, &main]);
        crashed = sizes(&f);
        assert_eq!(crashed.len(), before.len() + 1);
    }
    let out = f.run(&["repack-main", "repo"]);
    let [old, new]: [u64; 2] = out
        .split_whitespace()
        .map(|n| n.parse().unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    // Six whole copies of the file become one and five deltas.
    let whole = large(0).len() as u64;
    assert!(old > 6 * whole && new < 2 * whole, "{old} {new}");
    let after = sizes(&f);
    // The rerun stored the crashed run's pack again, the same bytes.
    if cfg!(debug_assertions) {
        assert_eq!(after, crashed);
    }
    assert_eq!(added(&before, &after), new);
    let g = log.lines().last().unwrap().split(' ').next().unwrap();
    let g: u64 = g.parse().unwrap();
    assert_eq!(
        f.run(&["ref-log", "repo"]),
        format!("{log}{} {MAIN} {main} {main}\n", g + 1)
    );
    f.run(&["fsck", "repo", MAIN, &main]);
    assert_eq!(
        f.run(&["cat-path", "repo", MAIN, &main, "large"]),
        large(5 * 89)
    );
    f.reject(&["repack-main", "repo"]);
    f.run(&pending.land());
    let main = main_tip(&f);
    assert_eq!(main, small);
    f.run(&["fsck", "repo", MAIN, &main]);
    // Stock Git clones the repacked main, and landings continue on it.
    let root = f.scratch.path();
    let url = format!("file://{}/repo", root.display());
    let upload = format!(r#"--upload-pack="$TD_FORGE_TEST" upload-ref {MAIN}"#);
    git_run(
        root,
        &["clone", "-q", "--bare", &upload, &url, "clone"],
        f.db.run(),
    );
    git(&root.join("clone"), &["fsck", "--strict"]);
    assert_eq!(
        git(&root.join("clone"), &["rev-parse", "HEAD"]).trim(),
        main
    );
    assert!(rebuild_round(&f, 7) < whole / 16);
    // The landings since make increments a second repack folds in.
    f.run(&["repack-main", "repo"]);
    let main = main_tip(&f);
    f.run(&["fsck", "repo", MAIN, &main]);
    f.reject(&["repack-main", "repo"]);
}
