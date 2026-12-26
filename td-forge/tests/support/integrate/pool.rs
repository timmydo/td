use super::*;
use crate::cancel_poll::CANCEL_POLL;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(25);

pub(in super::super) fn wait_for(ready: impl FnMut() -> bool) {
    wait_within(DEADLINE, ready);
}

fn wait_within(limit: Duration, mut ready: impl FnMut() -> bool) {
    let until = Instant::now() + limit;
    while !ready() {
        assert!(Instant::now() < until, "builder deadline");
        std::thread::sleep(Duration::from_millis(80));
    }
}

/// An endpoint notices a canceled job or a changed store only at its
/// next poll, up to CANCEL_POLL away; the ordinary deadline then covers
/// that poll's connection and what follows it.
pub(in super::super) fn after_poll(ready: impl FnMut() -> bool) {
    wait_within(CANCEL_POLL + DEADLINE, ready);
}

pub(in super::super) fn live(f: &Fixture, bin: &str, name: &str, dir: &str, mode: &str) -> Service {
    live_via(f, bin, name, dir, mode, &[])
}

/// A live worker whose transport runs the endpoint behind `wrap`.
fn live_via(f: &Fixture, bin: &str, name: &str, dir: &str, mode: &str, wrap: &[&str]) -> Service {
    let path = f.scratch.path().join(dir);
    std::fs::create_dir(&path).unwrap();
    let mut args = vec![
        "work-checks",
        SUITE,
        "live",
        "--",
        bin,
        path.to_str().unwrap(),
        mode,
        EVIDENCE,
        "--connect",
    ];
    args.extend_from_slice(wrap);
    args.extend_from_slice(&[SERVER, "serve-builder", "repo", name, IDENTITY, SUITE]);
    Service(f.command(&args).spawn().unwrap())
}

pub(in super::super) fn status(f: &Fixture, expected: &str) {
    wait_for(|| f.run(&["builder-status", "repo"]) == expected);
}

fn assigned(f: &Fixture, dir: &str, expected: &str) {
    let file = f.scratch.path().join(dir).join("bridge.job");
    wait_for(|| file.exists() && file.metadata().unwrap().len() > 0);
    let job = std::fs::read_to_string(&file).unwrap();
    let id = job.split_whitespace().next().unwrap();
    assert_eq!(f.run(&["job-builder", "repo", id]), expected);
    std::fs::remove_file(file).unwrap();
}

#[test]
#[ignore = "requires host Git"]
fn priority_draining_rotation_and_disconnect() {
    let (f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "a", "0", "1", "1"]);
    f.run(&["set-builder", "repo", "z", "0", "2", "1"]);
    let _low = live(&f, &bin, "a", "low", "pass");
    let high = live(&f, &bin, "z", "high", "pass");
    let both = "a 1 0\nz 1 0\n";
    status(&f, both);
    let tip = f.submit("priority");
    assigned(&f, "high", "z 1 1\n");
    status(&f, both);
    let plan = latest(&f, &format!("3:{tip}"));
    let builder = "Builder <strong>z</strong>";
    assert!(review::view(&f, &format!("pr={}", plan.ticket)).contains(builder));
    let page = review::view(&f, "builders");
    assert!(page.contains(&format!("?history={}", plan.ticket)) && page.contains("Passed"));
    assert!(page.contains("Full checks</strong> &middot; Completed in 24h &middot; 1"));
    assert!(page.contains("1 passed &middot; 0 failed"));
    for label in ["Mean queue", "Mean run", "<br>Waited ", "Ran for"] {
        assert!(page.contains(label), "{page}");
    }
    assert!(!page.contains("?report=") && !page.contains(" for a builder"));
    plan.approve(&f, "1");
    assert!(review::view(&f, &format!("history={}", plan.ticket)).contains(builder));
    f.run(&["set-builder", "repo", "a", "1", "2", "1"]);
    f.submit("equal priority");
    assigned(&f, "low", "a 2 2\n");
    status(&f, both);
    f.submit("rotate");
    assigned(&f, "high", "z 1 3\n");
    status(&f, both);
    f.run(&["set-builder", "repo", "z", "1", "99", "0"]);
    f.submit("drained");
    assigned(&f, "low", "a 2 4\n");
    status(&f, both);
    drop(high);
    status(&f, "a 1 0\nz 0 0\n");
    f.run(&["set-builder", "repo", "z", "2", "99", "1"]);
    f.submit("offline");
    assigned(&f, "low", "a 2 5\n");
    status(&f, "a 1 0\nz 0 0\n");
    let html = review::view(&f, "builders");
    for (name, count) in [("a", 3), ("z", 2)] {
        let row = html
            .split_once(&format!("<h2>{name}</h2>"))
            .unwrap()
            .1
            .split_once("</section>")
            .unwrap()
            .0;
        assert!(row.contains(&format!("{count} passed")));
        assert!(row.contains(&format!("Completed in 24h &middot; {count}")));
    }
}

#[test]
#[ignore = "requires host Git"]
fn saturated_machine_yields_without_preemption() {
    let (f, base) = start("sha256", "branch");
    let bin = bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "a", "0", "1", "1"]);
    f.run(&["set-builder", "repo", "z", "0", "2", "1"]);
    let _low = live(&f, &bin, "a", "low", "pass");
    let _high = live(&f, &bin, "z", "high", "wait");
    status(&f, "a 1 0\nz 1 0\n");
    let _extra = live(&f, &bin, "z", "more", "pass");
    status(&f, "a 1 0\nz 2 0\n");
    f.submit("hold");
    assigned(&f, "high", "z 1 1\n");
    status(&f, "a 1 0\nz 1 1\n");
    let page = review::view(&f, "builders");
    assert!(page.contains("Busy") && page.contains("Available"));
    assert!(page.contains("slot limit keeps"));
    also_submit(&f, &base);
    assigned(&f, "low", "a 1 2\n");
    f.run(&["set-builder", "repo", "z", "1", "0", "0"]);
    status(&f, "a 1 0\nz 1 1\n");
    let status_page = review::view(&f, "builders");
    assert!(status_page.contains("Draining") && status_page.contains(">Running</a>"));
    assert!(status_page.contains("<br>Running for "));
    let waiting = status_page
        .split("<h2>z</h2>")
        .nth(1)
        .unwrap()
        .split("</section>")
        .next()
        .unwrap();
    assert!(waiting.contains("0 passed &middot; 0 failed &middot; 1 open"));
    assert!(waiting.contains("Mean queue") && !waiting.contains("Mean run"));
    // Newest first: the low builder's assignment came second.
    let on = |name: &str| {
        status_page
            .find(&format!(" on <strong>{name}</strong>"))
            .unwrap()
    };
    assert!(on("a") < on("z"));
    assert!(!status_page.contains("Turn ") && !status_page.contains("Version "));
    assert!(status_page.contains("Full check"));
    std::fs::write(f.scratch.path().join("high/release"), "").unwrap();
    status(&f, "a 1 0\nz 2 0\n");
    assert!(!f.scratch.path().join("more/bridge.job").exists());
}

#[test]
#[ignore = "requires host Git"]
fn recheck_limits_after_bundle_and_before_claim() {
    use std::io::{Read, Write};
    use std::process::Stdio;
    let (f, _) = start("sha1", "branch");
    f.run(&["set-builder", "repo", "z", "0", "2", "1"]);
    let mut hello = b"td-forge check 2\n".to_vec();
    hello.extend_from_slice(&[0xaa; 32]);
    let connect = |name: &str| {
        Service(
            f.command(&["serve-builder", "repo", name, IDENTITY, SUITE])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    for (name, bytes) in [
        ("unknown", hello.as_slice()),
        ("z", b"td-forge check 1\n"),
        ("z", &[0u8; 49]),
    ] {
        let mut peer = connect(name);
        peer.0.stdin.take().unwrap().write_all(bytes).unwrap();
        assert!(!peer.0.wait().unwrap().success());
    }
    let tip = f.submit("recheck");
    let mut peer = connect("z");
    peer.0.stdin.as_mut().unwrap().write_all(&hello).unwrap();
    let ping = |peer: &mut Service| {
        let mut frame = [0; 19];
        peer.0
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut frame)
            .unwrap();
        assert_eq!(&frame, b"td-forge check 1\n\0\0");
    };
    ping(&mut peer);
    let pin = format!("3:{tip}");
    let plan = latest(&f, &pin);
    f.run(&["set-builder", "repo", "z", "1", "2", "0"]);
    peer.0.stdin.as_mut().unwrap().write_all(b"+").unwrap();
    ping(&mut peer);
    assert!(plan.status(&f).starts_with("unchecked "));
    assert_eq!(f.run(&["job-log", "repo", TOPIC, &pin, &plan.context]), "");
    // A stalled idle peer has a bounded lifetime even if its process lives.
    let file = std::fs::File::options()
        .write(true)
        .open(f.scratch.path().join("repo/builder-1-0"))
        .unwrap();
    file.set_modified(std::time::UNIX_EPOCH).unwrap();
    status(&f, "z 0 0\n");
    let local = std::fs::File::open(f.scratch.path().join("repo/builder-1-0.preparing")).unwrap();
    local.try_lock().unwrap();
    status(&f, "z 1 0\n");
    drop(local);
    f.run(&["set-builder", "repo", "z", "2", "10", "1"]);
    f.run(&["set-builder", "repo", "a", "0", "1", "1"]);
    let _lower = live(&f, &bridge(f.scratch.path()), "a", "lower", "pass");
    assigned(&f, "lower", "a 1 1\n");
    status(&f, "a 1 0\nz 0 0\n");
    peer.0.stdin.take().unwrap().write_all(b"-").unwrap();
    assert!(!peer.0.wait().unwrap().success());
}

#[test]
#[ignore = "requires host Git"]
fn split_stage_moves_to_another_builder_without_a_second_full_run() {
    let (f, _) = start("sha256", "split");
    let bin = bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "desk", "0", "9", "1"]);
    f.run(&["set-builder", "repo", "portable", "0", "1", "1"]);
    let _first = live(&f, &bin, "desk", "full", "wait");
    let _second = live(&f, &bin, "portable", "result", "pass");
    status(&f, "desk 1 0\nportable 1 0\n");
    let pin = format!("3:{}", f.submit("split"));
    assigned(&f, "full", "desk 1 1\n");
    f.run(&["set-builder", "repo", "desk", "1", "9", "0"]);
    std::fs::write(f.scratch.path().join("full/release"), "").unwrap();
    let record = f.scratch.path().join("result/bridge.job");
    wait_for(|| {
        std::fs::read_to_string(&record)
            .is_ok_and(|line| line.ends_with(&format!(" 1 1 {EVIDENCE}")))
    });
    assert!(std::fs::read_to_string(record)
        .unwrap()
        .contains(" record "));
    assigned(&f, "result", "portable 1 2\n");
    status(&f, "desk 1 0\nportable 1 0\n");
    let plan = latest(&f, &pin);
    assert!(plan.status(&f).starts_with("pass "));
    assert_eq!(
        f.run(&["job-log", "repo", TOPIC, &pin, &plan.context])
            .lines()
            .count(),
        1
    );
    f.reject(&plan.land());
}

#[test]
#[ignore = "requires host Git"]
fn live_limits_and_unassigned_jobs() {
    use std::io::Write;
    use std::process::Stdio;
    let (f, _) = start("sha1", "branch");
    for flag in ["--when", "--pause-file"] {
        f.reject(&[
            "work-checks",
            SUITE,
            "live",
            flag,
            "/",
            "--",
            SERVER,
            "--connect",
            SERVER,
        ]);
    }
    assert_eq!(f.run(&["job-builder", "repo", SUITE]), "");
    f.submit("standalone");
    f.run(PREPARE);
    let line = f.run(CLAIM);
    assert_eq!(
        f.run(&[
            "job-builder",
            "repo",
            line.split_whitespace().next().unwrap()
        ]),
        ""
    );
    f.run(&["set-builder", "repo", "desk", "0", "1", "1"]);
    let _held: Vec<_> = (0..16)
        .map(|i| {
            let file = std::fs::File::create(f.scratch.path().join(format!("repo/builder-1-{i}")))
                .unwrap();
            file.lock().unwrap();
            file
        })
        .collect();
    let mut peer = f
        .command(&["serve-builder", "repo", "desk", IDENTITY, SUITE])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = peer.stdin.take().unwrap();
    input.write_all(b"td-forge check 2\n").unwrap();
    input.write_all(&[0xaa; 32]).unwrap();
    drop(input);
    let result = peer.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("builder connection limit"));
}

#[test]
#[ignore = "requires host Git"]
fn past_attempts_do_not_imply_live_work() {
    let (f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "desk", "0", "1", "1"]);
    let failed = live(&f, &bin, "desk", "failed", "fail");
    f.submit("first");
    assigned(&f, "failed", "desk 1 1\n");
    status(&f, "desk 1 0\n");
    drop(failed);
    status(&f, "desk 0 0\n");
    let _waiting = live(&f, &bin, "desk", "waiting", "wait");
    let tip = f.submit("second");
    let path = f.scratch.join("waiting/bridge.job");
    wait_for(|| path.metadata().is_ok_and(|m| m.len() > 0));
    let job = std::fs::read_to_string(&path).unwrap();
    let job = job.split_whitespace().next().unwrap();
    let ticket = latest(&f, &format!("4:{tip}")).ticket;
    f.run(&["retry-check", "repo", SUITE, &ticket, job, "running"]);
    let html = review::view(&f, "builders");
    std::fs::write(f.scratch.join("waiting/release"), "").unwrap();
    assert!(html.contains("Failed") && html.contains("Superseded"));
    assert!(html.contains("0 passed &middot; 1 failed &middot; 0 open &middot; 1 superseded"));
    assert!(html.contains("Completed in 24h &middot; 1"));
    assert!(html
        .split_once("Mean queue")
        .unwrap()
        .1
        .split_once(" (")
        .unwrap()
        .1
        .starts_with("2)"));
    assert!(html
        .split_once("Mean run")
        .unwrap()
        .1
        .split_once(" (")
        .unwrap()
        .1
        .starts_with("1)"));
}

#[test]
#[ignore = "requires host Git"]
fn an_override_ends_the_running_job_and_frees_its_slot() {
    let (f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    let mut held = live(&f, &bin, "z", "held", "wait");
    status(&f, "z 1 0\n");
    let tip = f.submit("held");
    let file = f.scratch.path().join("held/bridge.job");
    wait_for(|| file.exists() && file.metadata().unwrap().len() > 0);
    let job = std::fs::read_to_string(&file).unwrap();
    let id = job.split_whitespace().next().unwrap().to_owned();
    std::fs::remove_file(&file).unwrap();
    status(&f, "z 0 1\n");
    let pin = format!("3:{tip}");
    let plan = latest(&f, &pin);
    f.run(&[
        "override-checks",
        "repo",
        &plan.ticket,
        &plan.tip,
        "landed",
        "elsewhere",
    ]);
    assert_eq!(
        f.run(&["check-log", "repo", TOPIC, &pin, &plan.context]),
        "1 canceled -\n"
    );
    // The endpoint holding the job frees its slot at its next poll: no
    // slot of the builder is busy or idle.
    after_poll(|| f.run(&["builder-status", "repo"]) == "z 0 0\n");
    f.reject(&["complete-check", "repo", &id, "pass", EVIDENCE]);
    // The endpoint kept the stream: the worker's late verdict gets a
    // receipt that discards it, and the same worker takes new work.
    std::fs::write(f.scratch.path().join("held/release"), "").unwrap();
    status(&f, "z 1 0\n");
    assert!(held.0.try_wait().unwrap().is_none());
    let next = f.submit("next");
    assigned(&f, "held", "z 1 2\n");
    status(&f, "z 1 0\n");
    assert_eq!(
        f.run(&["check-log", "repo", TOPIC, &pin, &plan.context]),
        "1 canceled -\n"
    );
    assert!(f
        .run(&["job-log", "repo", TOPIC, &pin, &plan.context])
        .contains(&format!("{id} {} full canceled", plan.ticket)));
    assert!(latest(&f, &format!("4:{next}"))
        .status(&f)
        .starts_with("pass "));
    assert!(plan.status(&f).starts_with("stale "));
}

/// Holds the first job of a fresh submission on one `wait` worker.
fn hold(f: &Fixture, bin: &str) -> (Service, String, Plan) {
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    let held = live(f, bin, "z", "held", "wait");
    status(f, "z 1 0\n");
    let tip = f.submit("held");
    let file = f.scratch.path().join("held/bridge.job");
    wait_for(|| file.exists() && file.metadata().unwrap().len() > 0);
    std::fs::remove_file(&file).unwrap();
    status(f, "z 0 1\n");
    let pin = format!("3:{tip}");
    let plan = latest(f, &pin);
    (held, pin, plan)
}

#[test]
#[ignore = "requires host Git"]
fn deleting_a_branch_ends_its_running_check() {
    let (f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    let (mut held, pin, plan) = hold(&f, &bin);
    let tip = pin.split_once(':').unwrap().1;
    f.run(&["update-refs", "repo", TOPIC, tip, "-"]);
    let log = || f.run(&["check-log", "repo", TOPIC, &pin, &plan.context]);
    assert_eq!(log(), "1 canceled -\n");
    after_poll(|| f.run(&["builder-status", "repo"]) == "z 0 0\n");
    // The report for the vanished branch is taken and discarded, and the
    // worker stays in the pool.
    std::fs::write(f.scratch.path().join("held/release"), "").unwrap();
    status(&f, "z 1 0\n");
    assert!(held.0.try_wait().unwrap().is_none());
    assert_eq!(log(), "1 canceled -\n");
}

#[test]
#[ignore = "requires host Git"]
fn a_new_push_ends_the_previous_revisions_check() {
    let (f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    let (mut held, pin, plan) = hold(&f, &bin);
    let next = f.submit("next");
    assert_eq!(
        f.run(&["check-log", "repo", TOPIC, &pin, &plan.context]),
        "1 canceled -\n"
    );
    after_poll(|| f.run(&["builder-status", "repo"]) == "z 0 0\n");
    std::fs::write(f.scratch.path().join("held/release"), "").unwrap();
    // The same worker discards the old report and checks the new push.
    assigned(&f, "held", "z 1 2\n");
    status(&f, "z 1 0\n");
    assert!(held.0.try_wait().unwrap().is_none());
    assert!(latest(&f, &format!("4:{next}"))
        .status(&f)
        .starts_with("pass "));
}

#[test]
#[ignore = "requires host Git"]
fn a_vanished_worker_loses_its_job_to_a_retry() {
    let (f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    let (held, pin, plan) = hold(&f, &bin);
    let log = || f.run(&["check-log", "repo", TOPIC, &pin, &plan.context]);
    // Only the endpoint could record the job; its stream ends with the
    // worker, and so does the job.
    drop(held);
    wait_for(|| log() == "1 canceled -\n");
    status(&f, "z 0 0\n");
    let _next = live(&f, &bin, "z", "next", "pass");
    assigned(&f, "next", "z 1 2\n");
    wait_for(|| log() == format!("1 canceled -\n2 pass {EVIDENCE}\n"));
    std::fs::write(f.scratch.path().join("held/release"), "").unwrap();
}

#[test]
#[ignore = "requires host Git"]
fn a_killed_endpoint_loses_its_job_at_the_next_assignment() {
    let (f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    let endpoint = f.scratch.path().join("endpoint.log");
    let wrap = [bin.as_str(), "stderr", endpoint.to_str().unwrap()];
    let mut held = live_via(&f, &bin, "z", "held", "wait", &wrap);
    status(&f, "z 1 0\n");
    let tip = f.submit("held");
    let file = f.scratch.path().join("held/bridge.job");
    wait_for(|| file.exists() && file.metadata().unwrap().len() > 0);
    let pin = format!("3:{tip}");
    let plan = latest(&f, &pin);
    let log = || f.run(&["check-log", "repo", TOPIC, &pin, &plan.context]);
    let pid = std::fs::read_to_string(f.scratch.path().join("endpoint.log.pid")).unwrap();
    // A killed endpoint records nothing, and its worker stops.
    assert!(std::process::Command::new("kill")
        .args(["-KILL", pid.trim()])
        .status()
        .unwrap()
        .success());
    std::fs::write(f.scratch.path().join("held/release"), "").unwrap();
    assert!(!held.0.wait().unwrap().success());
    assert_eq!(log(), "1 running -\n");
    // The next endpoint finds the job's slot free: the job is lost and
    // its check runs again.
    let _next = live(&f, &bin, "z", "next", "pass");
    wait_for(|| log() == format!("1 canceled -\n2 pass {EVIDENCE}\n"));
}

#[test]
#[ignore = "requires host Git"]
fn a_check_lost_twice_waits_for_an_explicit_retry() {
    let (f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    let (held, pin, plan) = hold(&f, &bin);
    let log = || f.run(&["check-log", "repo", TOPIC, &pin, &plan.context]);
    drop(held);
    wait_for(|| log() == "1 canceled -\n");
    let again = live(&f, &bin, "z", "again", "wait");
    wait_for(|| log() == "1 canceled -\n2 running -\n");
    drop(again);
    wait_for(|| log() == "1 canceled -\n2 canceled -\n");
    let _idle = live(&f, &bin, "z", "idle", "pass");
    status(&f, "z 1 0\n");
    // Several scheduling rounds pass without a claim.
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert_eq!(log(), "1 canceled -\n2 canceled -\n");
    let jobs = f.run(&["job-log", "repo", TOPIC, &pin, &plan.context]);
    let job = jobs
        .lines()
        .last()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap();
    f.run(&["retry-check", "repo", SUITE, &plan.ticket, job, "canceled"]);
    let passed = format!("1 canceled -\n2 canceled -\n3 canceled -\n4 pass {EVIDENCE}\n");
    wait_for(|| log() == passed);
    for dir in ["held", "again"] {
        std::fs::write(f.scratch.path().join(dir).join("release"), "").unwrap();
    }
}
#[test]
#[ignore = "requires host Git"]
fn a_replaced_store_ends_the_cancel_watch() {
    let (mut f, _) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    let log = f.scratch.path().join("endpoint.log");
    let wrap = [bin.as_str(), "stderr", log.to_str().unwrap()];
    let mut held = live_via(&f, &bin, "z", "held", "wait", &wrap);
    status(&f, "z 1 0\n");
    f.submit("held");
    let file = f.scratch.path().join("held/bridge.job");
    wait_for(|| file.exists() && file.metadata().unwrap().len() > 0);
    // A fresh store has another identity, and this repository holds no
    // objects directory for it. The watch ends rather than retrying.
    f.db.replace();
    after_poll(|| {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("the store changed; no longer watching its attempt")
    });
    // The report has no job to complete in the fresh store.
    std::fs::write(f.scratch.path().join("held/release"), "").unwrap();
    assert!(!held.0.wait().unwrap().success());
}
