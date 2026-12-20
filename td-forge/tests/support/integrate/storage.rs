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
    f.run(&p.land());
}

fn sizes(f: &Fixture) -> std::collections::BTreeMap<std::path::PathBuf, u64> {
    packs(f.scratch.path())
        .into_iter()
        .map(|p| {
            let size = fs::metadata(&p).unwrap().len();
            (p, size)
        })
        .collect()
}

pub(super) fn large(edit: usize) -> String {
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
pub(super) fn rebuild_rounds(f: &Fixture, rounds: usize) -> Vec<u64> {
    fs::write(f.scratch.join("large"), large(usize::MAX)).unwrap();
    f.git(&["add", "large"]);
    f.git(&["commit", "-m", "large"]);
    let tip = push_to(f, TOPIC);
    land_branch(f, TOPIC, &tip);
    let mut added = Vec::new();
    for round in 0..rounds {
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
        let after = sizes(f);
        added.push(
            after
                .iter()
                .filter(|(p, _)| !before.contains_key(*p))
                .map(|(_, n)| n)
                .sum(),
        );
        let main = main_tip(f);
        assert_ne!(main, edit, "the edit was rebased onto the other branch");
        f.run(&["fsck", "repo", MAIN, &main]);
        assert_eq!(
            f.run(&["cat-path", "repo", MAIN, &main, "large"]),
            large(round * 97)
        );
    }
    added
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
