//! A publisher that ended during a send, as a restart of the forge ends it.
use super::mirror::{bare, held_transfer, landed, register};
use super::schedule::Service;
use super::*;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;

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
/// which this file holds back. The destination has the whole pack.
fn sending() -> (Fixture, Plan, Service, std::path::PathBuf) {
    let (f, base) = start("sha1", "branch");
    let p = landed(&f, &base, 3, "one");
    bare(&f, "peer", "sha1");
    f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
    register(&f, "peer", &p, &base);
    let lock = f.scratch.join("peer/refs/heads/main.lock");
    fs::write(&lock, []).unwrap();
    // Git runs this hook once it has the pack. Told to keep the line alive,
    // it would end at its first word to a publisher that is gone.
    let taken = f.scratch.join("taken");
    hook(&f, "pre-receive", &format!(": > '{}'", taken.display()));
    f.git(&["-C", "peer", "config", "receive.keepAlive", "0"]);
    let recv = receiver();
    let args = ["publish-live", "repo", "peer", "1", "--", &recv, "peer"];
    let (child, _) = held_transfer(&f, f.command(&args));
    wait_for(|| taken.exists());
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
    // The receiver goes on by itself.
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
    let (mut f, p, sender, lock) = sending();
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

    // One that has every landing waits for it too.
    let token = row.split_whitespace().last().unwrap();
    f.run(&[
        "resume-mirror",
        "repo",
        "peer",
        token,
        "--",
        &receiver(),
        "peer",
    ]);
    fs::remove_file(lock).unwrap();
    // The cut-off send ends first, so that the two do not meet.
    wait_for(|| f.git(&["-C", "peer", "rev-parse", MAIN]) == p.tip);
    mirror::send(&f, "peer", &p);
    f.db.restore(f.scratch.path());
    let page = review::view(&f, "");
    assert!(page.contains("Mirror peer: Restore reconciliation needed. An update"));
}

/// A way to the store of `f` whose second connection waits for a word, which
/// it asks for first.
fn gate(f: &Fixture) -> (std::path::PathBuf, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let run = f.db.run().join("gate");
    for dir in [run.clone(), run.join("forge")] {
        td_fs::private_dir(&dir).unwrap();
    }
    let at = run.join("forge/socket");
    let door = UnixListener::bind(&at).unwrap();
    fs::set_permissions(&at, fs::Permissions::from_mode(0o600)).unwrap();
    let store = f.db.run().join("forge/socket");
    let ((asks, asked), (go, word)) = (mpsc::channel(), mpsc::channel());
    std::thread::spawn(move || {
        for n in 1..=3 {
            let mut near = door.accept().unwrap().0;
            if n == 2 {
                asks.send(()).unwrap();
                word.recv().unwrap();
            }
            let mut far = UnixStream::connect(&store).unwrap();
            let mut back = (far.try_clone().unwrap(), near.try_clone().unwrap());
            std::thread::spawn(move || std::io::copy(&mut back.0, &mut back.1));
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut near, &mut far);
                let _ = far.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    (run, asked, go)
}

/// `refused` and `diverged` wait for the owner. A queue that read `sending`
/// and found the lock free must not miss that the send ended so.
#[test]
#[ignore = "requires host Git"]
fn a_send_that_ends_for_the_owner_meanwhile_is_not_tried_again() {
    for outcome in ["refused", "diverged"] {
        let (f, base) = start("sha1", "branch");
        let a = landed(&f, &base, 3, "one");
        bare(&f, "peer", "sha1");
        f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
        register(&f, "peer", &a, &base);
        mirror::send(&f, "peer", &a);
        let hold = f.scratch.join("hold");
        fs::write(&hold, "").unwrap();
        let wait = format!("while [ -e '{}' ]; do sleep 0.1; done", hold.display());
        hook(&f, "pre-receive", &wait);
        if outcome == "refused" {
            f.git(&[
                "-C",
                "peer",
                "config",
                "receive.denyNonFastForwards",
                "true",
            ]);
        } else {
            // Somebody else moves its main right after the update.
            let moves = format!("git update-ref {MAIN} {base}");
            hook(&f, "post-receive", &moves);
        }
        set_main::rewind_branch(&f, &base, "back");
        set_main::set_main(&f, set_main::REWIND, &a.tip);
        let recv = receiver();
        let args = ["publish-queue", "repo", "peer", "--", &recv, "peer"];
        let (mut first, _) = held_transfer(&f, f.command(&args));

        // The first is taken for one that has let go of its lock.
        fs::remove_file(f.scratch.join("repo/mirror-peer")).unwrap();
        let (run, asked, go) = gate(&f);
        let mut second = f.command(&args);
        second.env("TD_FORGE_RUN", run);
        let second = second.stderr(std::process::Stdio::piped()).spawn().unwrap();
        asked.recv().unwrap();
        fs::remove_file(&hold).unwrap();
        assert!(!first.wait().unwrap().success());
        let row = f.run(STATUS);
        assert!(row.starts_with(&format!("peer {outcome} ")), "{row}");
        let log = f.run(LOG);
        go.send(()).unwrap();

        let out = second.wait_with_output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(f.run(LOG), log);
        assert_eq!(f.run(STATUS), row);
        let said = said(&out);
        assert!(
            said.contains("Stale") && !said.contains("trying again"),
            "{said}"
        );
    }
}

fn hook(f: &Fixture, name: &str, text: &str) {
    let hooks = f.scratch.join("peer/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let at = hooks.join(name);
    fs::write(&at, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(&at, fs::Permissions::from_mode(0o700)).unwrap();
}
