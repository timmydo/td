//! A publisher that ended during a send, as a restart of the forge ends it.
use super::mirror::{bare, held_transfer, landed, register};
use super::ready::wait_for;
use super::schedule::Service;
use super::*;

const STATUS: &[&str] = &["mirror-status", "repo", "peer"];
const LOG: &[&str] = &["mirror-log", "repo", "peer"];

fn live(f: &Fixture) -> Service {
    let recv = receiver();
    let mut live = f.command(&["publish-live", "repo", "peer", "1", "--", &recv, "peer"]);
    Service(live.stderr(std::process::Stdio::null()).spawn().unwrap())
}

fn queue(f: &Fixture) -> std::process::Output {
    let recv = receiver();
    f.command(&["publish-queue", "repo", "peer", "--", &recv, "peer"])
        .output()
        .unwrap()
}

fn said(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A landing whose publisher waits for the destination to move its main,
/// which this file holds back.
fn sending() -> (Fixture, Plan, Service, std::path::PathBuf) {
    let (f, base) = start("sha1", "branch");
    let p = landed(&f, &base, 3, "one");
    bare(&f, "peer", "sha1");
    f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
    register(&f, "peer", &p, &base);
    let lock = f.scratch.join("peer/refs/heads/main.lock");
    fs::write(&lock, []).unwrap();
    let recv = receiver();
    let args = ["publish-live", "repo", "peer", "1", "--", &recv, "peer"];
    let (child, _) = held_transfer(&f, f.command(&args));
    (f, p, Service(child), lock)
}

/// Another boot has neither the publisher nor what it started.
#[test]
#[ignore = "requires host Git"]
fn a_send_that_a_restart_cut_off_is_tried_again() {
    let (mut f, p, sender, _lock) = sending();
    drop(sender);
    f.db.restart();
    // The destination of before the update; what still sends writes elsewhere.
    fs::rename(f.scratch.join("peer"), f.scratch.join("gone")).unwrap();
    bare(&f, "peer", "sha1");
    let base = f.git(&["rev-parse", &format!("{}~1", p.tip)]);
    f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
    assert_eq!(f.run(LOG), format!("1 4 {} sending -\n", p.ticket));
    let _live = live(&f);
    wait_for(|| f.run(STATUS).starts_with("peer current 4 "));
    assert_eq!(f.git(&["-C", "peer", "rev-parse", MAIN]), p.tip);
    assert_eq!(
        f.run(LOG),
        format!(
            "1 4 {} uncertain -\n2 4 {} sent {}\n",
            p.ticket, p.ticket, p.tip
        )
    );
}

#[test]
#[ignore = "requires host Git"]
fn a_destination_that_took_the_cut_off_send_is_only_observed() {
    let (mut f, p, sender, lock) = sending();
    drop(sender);
    f.db.restart();
    // The receiver has the whole pack and goes on by itself.
    fs::remove_file(lock).unwrap();
    wait_for(|| f.git(&["-C", "peer", "rev-parse", MAIN]) == p.tip);
    let out = queue(&f);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        said(&out),
        "td-forge: attempt 1 to mirror peer ended without an outcome, trying again\n"
    );
    assert_eq!(
        f.run(LOG),
        format!(
            "1 4 {} uncertain -\n2 4 {} observed {}\n",
            p.ticket, p.ticket, p.tip
        )
    );
}

#[test]
#[ignore = "requires host Git"]
fn a_publisher_that_still_sends_is_not_overtaken() {
    let (f, p, mut sender, lock) = sending();
    let row = f.run(STATUS);
    let out = queue(&f);
    assert!(!out.status.success());
    assert!(said(&out).contains("another process still sends to this mirror"));
    // A second live one waits for it, and is there when it ends.
    let mut other = live(&f);
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert!(other.0.try_wait().unwrap().is_none());
    assert_eq!(f.run(STATUS), row);
    assert_eq!(f.run(LOG), format!("1 4 {} sending -\n", p.ticket));
    fs::remove_file(lock).unwrap();
    wait_for(|| f.run(STATUS).starts_with("peer current 4 "));
    assert_eq!(f.run(LOG), format!("1 4 {} sent {}\n", p.ticket, p.tip));
    assert!(sender.0.try_wait().unwrap().is_none());
}

#[test]
#[ignore = "requires host Git"]
fn a_restored_store_still_waits_for_resume_mirror() {
    let (mut f, p, sender, _lock) = sending();
    drop(sender);
    f.db.restore(f.scratch.path());
    let row = f.run(STATUS);
    assert!(row.starts_with("peer restore 0 "), "{row}");
    let out = queue(&f);
    assert!(
        !out.status.success() && said(&out).contains("Stale"),
        "{out:?}"
    );
    let mut live = live(&f);
    assert!(!live.0.wait().unwrap().success());
    assert_eq!(f.run(STATUS), row);
    assert_eq!(f.run(LOG), format!("1 4 {} sending -\n", p.ticket));
    let page = review::view(&f, "");
    assert!(page.contains("Mirror peer is 1 landing behind main. Restore reconciliation needed."));
}
