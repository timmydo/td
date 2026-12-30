//! What an agent's key reads of the whole forge, and that reading it
//! changes nothing.
use super::*;
use group::Line;
use line::act;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
/// A grant that covers none of the branches here.
const ELSEWHERE: &str = "refs/heads/elsewhere/";
const CLOSING: &str = "# A branch that is not listed as in-force has no approval in force\n";

fn ask(f: &Fixture, name: &str, line: &str) -> std::process::Output {
    f.command(&["ssh", "repo", "td.git", name])
        .env("SSH_ORIGINAL_COMMAND", line)
        .output()
        .unwrap()
}

fn told(f: &Fixture, line: &str) -> String {
    let out = ask(f, "gamma", line);
    assert!(out.status.success(), "{line}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn refused(f: &Fixture, name: &str, line: &str, why: &str) {
    let out = ask(f, name, line);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success() && out.stdout.is_empty(), "{line}");
    assert!(said.contains(why), "{line}: {said}");
}

/// The words of the line that begins with `head`.
fn line_of<'a>(said: &'a str, head: &str) -> Vec<&'a str> {
    let line = said.lines().find(|l| l.starts_with(head));
    assert!(line.is_some(), "no {head:?} in {said}");
    line.unwrap().split(' ').collect()
}

fn restart(f: &Fixture, file: &str, text: impl AsRef<[u8]>) {
    let dir = f.scratch.join("td-restart");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(file), text).unwrap();
}

/// Two approved branches with checks that passed, one of them pushed since,
/// a third whose approval was canceled and whose check a builder runs for as
/// long as the peer lives, and the first check's job.
fn busy() -> (Line, String, order::Peer) {
    let line = says::three("candidate");
    let f = &line.f;
    f.run(&["set-agent", "repo", "gamma", "0", ELSEWHERE, "trusted-sha1"]);
    let passed = line.check("pass").first().unwrap().clone();
    line.check("pass");
    f.run(&["set-builder", "repo", "z", "0", "2", "1"]);
    // No full check starts while an approved one can land.
    let mut peer = order::Peer::new(f, "z", 4);
    assert!(peer.job(30).unwrap().contains(group::THIRD));
    line.approve(TOPIC);
    line.approve(OTHER);
    stand(f, &line.plan(group::THIRD));
    act(f, "cancel-landing", group::THIRD);
    // The approval of a push stays through the next one.
    line.push(OTHER, "c/more", "more\n");
    f.run(PREPARE);
    (line, passed, peer)
}

#[test]
#[ignore = "requires host Git"]
fn an_agent_reads_every_state_and_changes_nothing() {
    let (line, passed, _peer) = busy();
    let f = &line.f;
    restart(f, "update", format!("7 building {COMMIT}\n"));
    let main = main_id(f);
    let output = format!("check-output td.git {passed}");
    let requests = [
        "status td.git",
        "approvals td.git",
        "builders td.git",
        "machines td.git",
        "checks td.git",
        "checks td.git all",
        "landing-log td.git",
        "landing-log td.git 1",
    ];
    // What a first read of main leaves in its cache is there. None of the
    // requests leaves it, as the first of them would hide that it writes.
    view(f, "");
    let before = f.held();
    for request in requests {
        let said = told(f, request);
        assert!(said.starts_with("# "), "{request}: {said}");
        assert!(f.held() == before, "{request} changed a file");
        refused(f, "nobody", request, "access denied");
        refused(f, "gamma", &format!("{request} x y"), "usage: ");
        let other = request.replace("td.git", "other.git");
        refused(f, "gamma", &other, "usage: ");
    }
    // The program of this check left no report, only a verdict.
    refused(f, "gamma", &output, "no check output for this job");
    assert!(f.held() == before, "check-output changed a file");

    let status = told(f, "status td.git");
    assert_eq!(line_of(&status, "main "), ["main", &main]);
    assert_eq!(line_of(&status, "landing "), ["landing", "on"]);
    let update = line_of(&status, "update ");
    assert_eq!(
        update.get(..5).unwrap().join(" "),
        format!("update building {COMMIT} job 7")
    );
    assert!(update.last().unwrap().ends_with('Z'), "{status}");
    let store = support::schema_version().to_string();
    assert_eq!(line_of(&status, "runs ").last().unwrap(), &store);
    for line in [
        "branches open 3 approved 2 in-line 1\n",
        // The one that ran the two checks before may still look idle.
        " busy 1 away ",
        "reviewers online 0 away 0 reading 0\n",
    ] {
        assert!(status.contains(line), "{line}: {status}");
    }
    assert!(status.contains("\nchecks running 1 waiting "), "{status}");

    let approvals = told(f, "approvals td.git");
    let push = |topic: &str| pin_on(f, topic).split(':').next().unwrap().to_owned();
    let first = line_of(&approvals, TOPIC);
    let now = push(TOPIC);
    assert_eq!(first.get(1..4).unwrap(), ["in-force", &now, &now]);
    let second = line_of(&approvals, OTHER);
    let now = push(OTHER);
    // What was pushed since waits for its own review.
    assert_eq!(second.get(6), Some(&"review"), "{approvals}");
    let old = second.get(3).unwrap();
    assert_eq!(second.get(1..3).unwrap(), ["in-force", &now]);
    assert!(
        old.parse::<u64>().unwrap() < now.parse().unwrap(),
        "{approvals}"
    );
    let third = line_of(&approvals, group::THIRD);
    assert_eq!(third.get(1), Some(&"ended"), "{approvals}");
    assert!(approvals.contains(" - Canceled by "), "{approvals}");
    assert!(approvals.ends_with(CLOSING), "{approvals}");

    let builders = told(f, "builders td.git");
    let z = line_of(&builders, "builder z ");
    assert_eq!(z.get(1..3).unwrap(), ["z", "busy"]);
    assert_eq!(z.get(4..).unwrap(), ["1", "1"]);
    let check = line_of(&builders, "check ");
    assert_eq!(check.get(1..3).unwrap(), ["z", "full"]);
    assert!(check.last().unwrap().starts_with("refs/heads/work/"));

    // The grant covers none of them, and `all` lists every one.
    assert_eq!(told(f, "checks td.git").lines().count(), 1);
    let all = told(f, "checks td.git all");
    for topic in [TOPIC, OTHER, group::THIRD] {
        assert_eq!(line_of(&all, topic).len(), 9, "{all}");
    }

    // An ended grant reads nothing more.
    f.run(&["set-agent", "repo", "gamma", "1", ELSEWHERE, "off"]);
    for request in requests {
        refused(f, "gamma", request, "access denied");
    }
}

/// Nothing that a stolen agent key reads here opens anything.
#[test]
#[ignore = "requires host Git"]
fn what_an_agent_reads_names_no_key_and_no_identifier_of_an_approval() {
    let (line, _, _peer) = busy();
    let f = &line.f;
    let ids = f.run(&["standing-approvals", "repo"]);
    let said = ["status", "approvals", "builders"].map(|r| told(f, &format!("{r} td.git")));
    for line in ids.lines().skip(1).filter(|l| !l.starts_with("waits ")) {
        let id = line.split(' ').next().unwrap();
        assert_eq!(id.len(), 64);
        assert!(said.iter().all(|s| !s.contains(id)), "{said:?}");
    }
    for word in ["ssh-", "SHA256:", "/var/", "/run/"] {
        assert!(said.iter().all(|s| !s.contains(word)), "{word}: {said:?}");
    }
}

/// The file is root's, but it is read as anyone's: no more than its words
/// and an object id gets out of it.
#[test]
#[ignore = "requires host Git"]
fn an_update_file_says_a_known_word_or_unknown() {
    let line = Line::on(world("branch", RULES));
    let f = &line.f;
    f.run(&["set-agent", "repo", "gamma", "0", ELSEWHERE, "trusted-sha1"]);
    let update = || line_of(&told(f, "status td.git"), "update ").join(" ");
    assert_eq!(update(), "update none");
    let dir = f.scratch.join("td-restart");
    fs::create_dir(&dir).unwrap();
    assert_eq!(update(), "update none");
    let path = dir.join("update");
    for (text, says) in [
        (
            format!("7 failed {COMMIT}\n"),
            format!("failed {COMMIT} job 7 "),
        ),
        ("0 fetching -\n".into(), "fetching - job 0 ".into()),
    ] {
        fs::write(&path, text).unwrap();
        let said = update();
        assert!(said.starts_with(&format!("update {says}since ")), "{said}");
    }
    let long = format!("7 failed -\n{}", "x".repeat(1 << 20));
    for text in [
        "",
        "7 failed -",
        "7 failed\n",
        "7 failed - more\n",
        "7 failed -\n\n",
        "7  failed -\n",
        "-7 failed -\n",
        "07 failed -\n",
        "7 hacked -\n",
        "7 failed HEAD\n",
        "7 failed \x1b[2J\n",
        "7 failed 0123456789ABCDEF0123456789abcdef01234567\n",
        &long,
    ] {
        fs::write(&path, text).unwrap();
        assert_eq!(update(), "update unknown", "{text:.40?}");
    }
    fs::write(&path, b"7 failed \xff\n").unwrap();
    assert_eq!(update(), "update unknown");
    // Neither behind a link nor for a pipe, which must not hold it up.
    let other = f.scratch.join("other");
    fs::write(&other, "7 failed -\n").unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&other, &path).unwrap();
    assert_eq!(update(), "update unknown");
    fs::remove_file(&path).unwrap();
    assert!(Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap()
        .success());
    assert_eq!(update(), "update unknown");
}

/// When a restart that waits comes at the latest, by the state file's job.
#[test]
#[ignore = "requires host Git"]
fn an_installed_update_says_when_it_restarts_at_the_latest() {
    let line = Line::on(world("branch", RULES));
    let f = &line.f;
    f.run(&["set-agent", "repo", "gamma", "0", ELSEWHERE, "trusted-sha1"]);
    let uptime = fs::read_to_string("/proc/uptime").unwrap();
    let now: u64 = uptime.split('.').next().unwrap().parse().unwrap();
    restart(f, "state", format!("waiting 7 {}\n", now + 7200));
    restart(f, "update", format!("7 waiting {COMMIT}\n"));
    let status = told(f, "status td.git");
    let update = line_of(&status, "update ").join(" ");
    assert!(update.starts_with(&format!("update waiting {COMMIT} job 7 since ")));
    assert!(update.contains("Z restarts-by "), "{update}");
    // One about another job says nothing about this one.
    restart(f, "update", format!("8 installed {COMMIT}\n"));
    assert!(!told(f, "status td.git").contains("restarts-by"));
}

/// A mark that a reader held locked would look like another endpoint's.
#[test]
#[ignore = "requires host Git"]
fn reading_waits_for_no_lock_of_the_builders() {
    let (line, _, _peer) = busy();
    let f = &line.f;
    let root = fs::File::open(f.scratch.join("repo")).unwrap();
    root.lock().unwrap();
    for request in ["status", "approvals", "builders", "checks"] {
        told(f, &format!("{request} td.git"));
    }
}

/// The reason of `set-main` is the owner's; they are told who reads it.
#[test]
#[ignore = "requires host Git"]
fn an_agent_reads_the_landing_record_page_by_page() {
    let line = Line::on(world("branch", RULES));
    let f = &line.f;
    f.run(&["set-agent", "repo", "gamma", "0", ELSEWHERE, "trusted-sha1"]);
    // More than two pages of the store's.
    for n in 0..70 {
        let topic = format!("refs/heads/work/n{n}");
        let old = main_id(f);
        group::push_on(f, &old, &topic, &format!("c/{n}"), "new\n");
        let said = f.run(&["set-main", "repo", &topic, &old, "reason", &n.to_string()]);
        assert_eq!(said, "Agents can read this reason in the landing log\n");
    }
    let said = told(f, "landing-log td.git");
    let moves: Vec<_> = said.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(moves.len(), 70);
    for (n, line) in moves.iter().enumerate() {
        assert!(line.ends_with(&format!(" reason {n}")), "{line}");
    }
    assert_eq!(said.lines().filter(|l| l.starts_with('#')).count(), 2);
    let last = moves.last().unwrap();
    let before = moves.get(68).unwrap().split(' ').next().unwrap();
    let rest = told(f, &format!("landing-log td.git {before}"));
    assert_eq!(rest.lines().last(), Some(*last));
    assert_eq!(rest.lines().count(), 3);
    assert!(told(f, "status td.git").contains("main-moved by set-main of refs/heads/work/n69 to "));
}
