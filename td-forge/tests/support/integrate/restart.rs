//! A restart that an installed update waits for, and one that cuts checks
//! off. td-admin's file is written by hand here.
use super::*;
use std::path::PathBuf;

const LOST: &str = "Its check ended twice without a result: push again or retry it";
const HELD: &str = "Waiting for the forge to restart";
const NEXT: &str = "Waiting for a builder: it is next";

fn state(f: &Fixture) -> PathBuf {
    f.scratch.path().join("td-restart/state")
}

/// The words of td-admin, whose time is `left` seconds from now.
fn tell(f: &Fixture, word: &str, left: u64) {
    let text = std::fs::read_to_string("/proc/uptime").unwrap();
    let now: u64 = text.split('.').next().unwrap().parse().unwrap();
    std::fs::write(state(f), format!("{word} 7 {}\n", now + left)).unwrap();
}

fn swept(f: &Fixture) -> PathBuf {
    f.db.run().join("swept")
}

/// These branches on a machine that td-admin restarts, where the jobs of
/// before the boot have ended.
fn appliance(names: &[&str]) -> (Fixture, String) {
    let (f, base) = pushed_all("candidate", names);
    std::fs::create_dir(f.scratch.path().join("td-restart")).unwrap();
    std::fs::write(swept(&f), "").unwrap();
    f.run(&["set-builder", "repo", "z", "0", "2", "2"]);
    (f, base)
}

fn told(f: &Fixture) -> String {
    let mut ask = f.command(&["ssh", "repo", "td.git", "beta"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
    String::from_utf8(out.unwrap().stdout).unwrap()
}

/// `prepare-live`, stopped with the test.
struct Live(std::process::Child);

impl Live {
    fn new(f: &Fixture) -> Self {
        let who = "Scheduler <s@example.test>";
        let mut live = f.command(&["prepare-live", "repo", who, SUITE, "1"]);
        Self(live.stdout(std::process::Stdio::null()).spawn().unwrap())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_update_lets_the_running_check_end_and_starts_no_other() {
    let (f, base) = appliance(&[A, B]);
    let mut full = Peer::new(&f, "z", 4);
    assert!(full.job(30).unwrap().contains(A));
    assert!(!told(&f).contains("Update installed"));
    tell(&f, "waiting", 7200);
    // It says so to whoever looks, and why the next one waits.
    let words = "Update installed, restarts after the running check, at the latest at ";
    let list = told(&f);
    assert!(list.starts_with(words), "{list}");
    assert!(list.lines().next().unwrap().ends_with(" UTC"), "{list}");
    assert_eq!(said(&f, B), HELD);
    assert!(row(&f, B).contains(HELD));
    let page = view(&f, "");
    assert!(page.contains(&format!(r#"<div class="overview" id="restart">{words}"#)));
    assert_eq!(Peer::new(&f, "z", 4).job(4), None);
    // Nor do the operator's commands start one.
    assert_eq!(next(&f), "none");

    // Checks of seconds go on, and the restart does not wait for them.
    push_on(&f, &base, C, "unsafe/c.md", "new\n");
    f.run(PREPARE);
    let mut small = Peer::new(&f, "z", 8);
    assert!(small.job(30).unwrap().contains(C));
    let live = Live::new(&f);
    let hint = f.db.run().join("idle");
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(!hint.exists(), "a full check runs");
    drop(full);
    let idle = || std::fs::read_to_string(&hint).unwrap_or_default();
    wait_for(|| idle() == "idle 7\n");
    // The next update is another job.
    std::fs::write(
        state(&f),
        std::fs::read_to_string(state(&f))
            .unwrap()
            .replace(" 7 ", " 8 "),
    )
    .unwrap();
    wait_for(|| idle() == "idle 8\n");
    // Without td-admin's word the checks go on, and the hint goes.
    std::fs::remove_file(state(&f)).unwrap();
    wait_for(|| !hint.exists());
    drop(live);
    assert!(Peer::new(&f, "z", 4).job(30).is_some());
}

/// The builder has its check in hand when the update is installed.
#[test]
#[ignore = "requires host Git"]
fn an_update_installed_while_a_check_is_handed_out_keeps_it() {
    use std::io::{Read, Write};
    let (f, _) = appliance(&[A]);
    let mut full = Peer::new(&f, "z", 4);
    // The builder is asked whether it is there, with the check prepared.
    let mut frame = [0; 19];
    full.rx.read_exact(&mut frame).unwrap();
    assert!(frame.ends_with(&[0, 0]));
    tell(&f, "waiting", 7200);
    full.tx.as_mut().unwrap().write_all(b"+").unwrap();
    assert_eq!(full.job(4), None);
    std::fs::remove_file(state(&f)).unwrap();
    assert!(full.job(30).unwrap().contains(A));
}

/// A check that starts while the machine goes down would only be cut off.
#[test]
#[ignore = "requires host Git"]
fn no_full_check_starts_once_the_restart_comes() {
    let (f, _) = appliance(&[A]);
    tell(&f, "restarting", 0);
    assert_eq!(Peer::new(&f, "z", 4).job(4), None);
    assert_eq!(next(&f), "none");
    assert_eq!(said(&f, A), HELD);
    // Nothing waits any more: neither the words for that nor the hint.
    assert!(!told(&f).contains("Update installed"));
    std::fs::remove_file(state(&f)).unwrap();
    assert!(Peer::new(&f, "z", 4).job(30).unwrap().contains(A));
}

/// A check that ends with its worker's connection.
fn cut(f: &Fixture) {
    let mut full = Peer::new(f, "z", 4);
    assert!(full.job(30).unwrap().contains(A));
    full.tx.take();
    full.child.wait().unwrap();
}

#[test]
#[ignore = "requires host Git"]
fn a_restart_loses_no_attempt_and_one_that_never_came_excuses_none() {
    let (f, _) = appliance(&[A]);
    for _ in 0..3 {
        let mut full = Peer::new(&f, "z", 4);
        assert!(full.job(30).unwrap().contains(A));
        tell(&f, "restarting", 0);
        full.tx.take();
        full.child.wait().unwrap();
        assert_eq!(said(&f, A), HELD);
        // The supervisor refused: td-admin takes its word back.
        std::fs::remove_file(state(&f)).unwrap();
        assert_eq!(said(&f, A), NEXT);
    }
    cut(&f);
    assert_eq!(said(&f, A), NEXT);
    cut(&f);
    assert_eq!(said(&f, A), LOST);
}

/// Killed with its machine, an endpoint says nothing: the next one to come
/// recovers its job, and takes the check again if it may.
#[test]
#[ignore = "requires host Git"]
fn the_first_recovery_after_a_boot_loses_no_attempt() {
    let (f, _) = appliance(&[A]);
    let killed = || {
        let mut full = Peer::new(&f, "z", 4);
        assert!(full.job(30).unwrap().contains(A));
        full.child.kill().unwrap();
        full.child.wait().unwrap();
    };
    killed();
    std::fs::remove_file(swept(&f)).unwrap();
    killed();
    assert!(swept(&f).exists());
    // These two were lost.
    killed();
    assert_eq!(Peer::new(&f, "z", 4).job(6), None);
    assert_eq!(said(&f, A), LOST);
}

/// A mirror's publisher is cut off by a restart as a check is.
#[test]
#[ignore = "requires host Git"]
fn an_update_waits_for_a_send_and_its_restart_begins_none() {
    let (f, base) = start("sha1", "branch");
    std::fs::create_dir(f.scratch.path().join("td-restart")).unwrap();
    std::fs::write(swept(&f), "").unwrap();
    let p = mirror::landed(&f, &base, 3, "one");
    mirror::bare(&f, "peer", "sha1");
    f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
    mirror::register(&f, "peer", &p, &base);
    let recv = receiver();
    let publisher = || f.command(&["publish-live", "repo", "peer", "1", "--", &recv, "peer"]);
    tell(&f, "restarting", 60);
    let live = Live(publisher().spawn().unwrap());
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert_eq!(f.run(&["mirror-log", "repo", "peer"]), "");
    drop(live);

    // One that has begun ends first.
    tell(&f, "waiting", 7200);
    std::fs::write(f.scratch.path().join("peer/refs/heads/main.lock"), "").unwrap();
    let sender = Live(mirror::held_transfer(&f, publisher()).0);
    let _live = Live::new(&f);
    let hint = f.db.run().join("idle");
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(!hint.exists(), "a send runs");
    // One without its process holds nothing up.
    drop(sender);
    wait_for(|| hint.exists());
}
