//! Several reviewers of one account, each with a name and a key at the forge,
//! a CLI and a setup of its own.
use super::wanted::{beside, stands_of, AUTO};
use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

/// The account of `own`, with `reviewer.conf.off` for `codex` besides, whose
/// CLI fails while `broken` is there. The forge knows each by its key.
fn two(f: &Fixture, cli: &str) -> Account {
    let account = Account::new(f, cli);
    let home = account.home.path();
    let at = |path: &str| home.join(path);
    let ssh = fs::read_to_string(at("bin/ssh")).unwrap();
    let ssh = ssh.strip_prefix("#!/bin/sh\n").unwrap().replacen(
        "td.git critic",
        "td.git $(case \"$*\" in *second*) echo codex;; *) echo critic;; esac)",
        1,
    );
    // `$*` after the loop that finds the last word is still all of them.
    script(&at("bin/ssh"), &ssh);
    script(
        &at("bin/codex"),
        "[ ! -e \"$HOME/.codex/broken\" ] || { echo 'Codex says no.' >&2; exit 1; }\n\
         echo Fine.; echo VERDICT comment",
    );
    for dir in [".codex", ".config", ".config/td-reviewers"] {
        fs::DirBuilder::new().mode(0o700).create(at(dir)).unwrap();
    }
    fs::write(at(".ssh/second"), "second\n").unwrap();
    fs::set_permissions(at(".ssh/second"), fs::Permissions::from_mode(0o600)).unwrap();
    account.configure("timeout 60", "timeout 300");
    fs::rename(at("reviewer"), at(".config/td-reviewer")).unwrap();
    add(home, "codex", "second");
    account
}

/// A setup that is off for the reviewer `name`, with the CLI codex.
fn add(home: &Path, name: &str, key: &str) {
    let dir = home.join(".config/td-reviewers").join(name);
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let conf = fs::read_to_string(home.join(".config/td-reviewer/reviewer.conf")).unwrap();
    let conf = conf
        .replace("/.ssh/key", &format!("/.ssh/{key}"))
        .replace("command agy", "command codex")
        .replace("state .agy", "state .codex")
        .replace("model neon-1", "model codex-1\nparallel 2")
        .replace("timeout 60", "timeout 300");
    fs::write(dir.join("reviewer.conf.off"), conf).unwrap();
}

fn ask(account: &Account, args: &[&str]) -> (bool, String) {
    let home = account.home.path();
    said(&mut own(home, &home.join("bin"), args))
}

fn good(account: &Account, args: &[&str]) -> String {
    let (good, text) = ask(account, args);
    assert!(good, "{args:?}: {text}");
    text
}

fn bad(account: &Account, args: &[&str], why: &str) {
    let (good, text) = ask(account, args);
    assert!(!good && text.contains(why), "{args:?}: {text}");
}

/// The one service finds a reviewer that is turned on while it runs. One that
/// cannot start, and one whose CLI fails, disturb neither the other nor each
/// other, and each is turned off by itself.
#[test]
#[ignore = "requires host Git"]
fn one_service_keeps_each_reviewer_apart() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    let topics = [0, 1, 2].map(|n| apart(&f, &base, n));
    f.run(PREPARE);
    let account = two(&f, HELD);
    let home = account.home.path();
    let agy = home.join(".agy");
    fs::write(home.join(".codex/broken"), "").unwrap();
    script(
        &home.join("bin/td-sandbox"),
        "echo 'No such sandbox.' >&2; exit 3",
    );
    let lost = home.join(".config/td-reviewers/lost");
    fs::DirBuilder::new().mode(0o700).create(&lost).unwrap();
    fs::write(lost.join("sandbox"), "gone\n").unwrap();
    let mut service = service(&account);
    let log = || fs::read_to_string(home.join("log")).unwrap();
    let stand = |n: usize| stands_of(&f, topics.get(n).unwrap());
    until("its review", || agy.join("on-00").exists());
    until("the broken one", || {
        log().contains("reviewer: lost ended by itself (exit status: 3) and starts again in 5 s")
    });
    let status = good(&account, &["status", "default"]);
    assert!(status.starts_with("reviewer: on, running\n"), "{status}");
    bad(&account, &["status", "lost"], "did not answer");
    good(&account, &["enable", "codex"]);
    until("its pause", || {
        good(&account, &["status", "codex"]).contains("on, but it needs you")
    });
    let (whole, status) = ask(&account, &["status"]);
    assert!(!whole);
    for part in [
        "default:\nreviewer: on, running\n",
        "codex:\nreviewer: on, but it needs you",
        "the CLI's end: Codex says no.",
        "lost:\nsandbox gone: on\nlast ended by itself: 20",
        "td-forge reviewer: lost: its sandbox did not answer",
    ] {
        assert!(status.contains(part), "{part}: {status}");
    }
    assert!(
        log().contains("td-forge reviewer codex: begins "),
        "{}",
        log()
    );
    until("its word", || {
        log().contains("run `td-forge reviewer enable codex`")
    });
    // The forge tells the two apart, and only one of them needs its person.
    until("the report", || {
        f.run(&["machines", "repo"])
            .matches("\nneeds-you\n")
            .count()
            == 1
    });
    let machines = f.run(&["machines", "repo"]);
    let codex = machines
        .split("\nkey ")
        .find(|k| k.starts_with("reviewer codex"));
    assert!(codex.unwrap().contains("needs-you"), "{machines}");
    // The first went on with its review meanwhile, and posts it.
    assert_eq!(stand(0), "reviewing");
    fs::write(agy.join("go-00"), "").unwrap();
    until("its verdict", || {
        log().contains(&format!("reviewer: approve {} ", topics[0]))
    });
    good(&account, &["disable"]);
    for n in ["11", "22"] {
        fs::write(agy.join(format!("go-{n}")), "").unwrap();
    }
    until("its end", || {
        good(&account, &["status", "default"]).starts_with("reviewer: off\n")
    });
    // The one that is mended serves alone.
    fs::remove_file(home.join(".codex/broken")).unwrap();
    let last = beside(&f, &base, 3);
    f.run(PREPARE);
    good(&account, &["enable", "codex"]);
    until("the other's verdict", || {
        log().contains(&format!("td-forge reviewer codex: comment {last} "))
    });
    let reviews = f.run(&["reviews", "repo", &last]);
    assert!(
        reviews.contains("\ncomment codex codex-1 high "),
        "{reviews}"
    );
    good(&account, &["disable", "codex"]);
    fs::rename(lost.join("sandbox"), lost.join("sandbox.off")).unwrap();
    assert!(service.0.wait().unwrap().success());
}

/// What a person gives wrong changes nothing that is there.
#[test]
#[ignore = "requires host Git"]
fn each_reviewer_needs_a_name_a_key_and_a_sandbox_of_its_own() {
    let (f, _) = wanted();
    let account = two(&f, "echo Fine.; echo VERDICT approve");
    let home = account.home.path();
    script(&home.join("bin/td-sandbox"), "[ $2 = box ]");
    // A reviewer without a name alone is told of as ever.
    fs::rename(home.join(".config/td-reviewers"), home.join("aside")).unwrap();
    assert_eq!(good(&account, &["status"]), "reviewer: on, not running\n");
    fs::rename(home.join("aside"), home.join(".config/td-reviewers")).unwrap();
    for op in ["enable", "disable", "status"] {
        bad(&account, &[op, "codx"], "no reviewer here has that name");
        bad(&account, &[op, "a/b"], "a reviewer's name has");
    }
    bad(
        &account,
        &["enable", "typo", "--sandbox", "none"],
        "not turned on",
    );
    assert!(!home.join(".config/td-reviewers/typo").exists());
    // The forge ends what one key runs and does not name.
    add(home, "same", "key");
    bad(&account, &["enable", "same"], "on with the same `key`");
    good(&account, &["disable"]);
    good(&account, &["enable", "same"]);
    bad(&account, &["enable"], "on with the same `key`");
    good(&account, &["enable", "codex"]);
    good(&account, &["enable", "first", "--sandbox", "box"]);
    bad(
        &account,
        &["enable", "next", "--sandbox", "box"],
        "has that sandbox",
    );
    good(&account, &["disable", "first"]);
    bad(
        &account,
        &["enable", "next", "--sandbox", "box"],
        "has that sandbox",
    );
    let status = good(&account, &["status"]);
    let heads: Vec<_> = status.lines().filter(|l| l.ends_with(':')).collect();
    assert_eq!(heads, ["default:", "codex:", "first:", "same:"]);
}

/// A sandbox whose own setup is off ends as one that is to end. Here it is
/// on, so it is told of once and tried ever more rarely, and at once when it
/// is enabled.
#[test]
#[ignore = "requires host Git"]
fn one_that_is_off_only_in_its_sandbox_is_told_of_once() {
    let (f, _) = wanted();
    let account = two(&f, "echo Fine.; echo VERDICT approve");
    let home = account.home.path();
    good(&account, &["disable"]);
    script(
        &home.join("bin/td-sandbox"),
        "case \"$*\" in\n\
         *serve*) echo x >> \"$HOME/starts\"; [ ! -e \"$HOME/in\" ] || exec cat;;\n\
         *enable*) touch \"$HOME/in\";;\nesac",
    );
    let boxed = home.join(".config/td-reviewers/boxed");
    fs::DirBuilder::new().mode(0o700).create(&boxed).unwrap();
    fs::write(boxed.join("sandbox"), "box\n").unwrap();
    let service = service(&account);
    let starts = || fs::read_to_string(home.join("starts")).unwrap_or_default();
    let times = |n| starts().lines().count() == n;
    // After 5 s and after 10 s more, and not each second.
    until("its second try", || times(2));
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(times(2), "{}", starts());
    let log = fs::read_to_string(home.join("log")).unwrap();
    let says = "td-forge reviewer: boxed is on here, but off or not set up in its sandbox";
    assert_eq!(log.matches(says).count(), 1, "{log}");
    assert_eq!(log.matches("boxed").count(), 2, "{log}");
    let status = good(&account, &["status", "boxed"]);
    assert!(status.contains("set up in its sandbox: enable"), "{status}");
    good(&account, &["enable", "boxed"]);
    let asked = std::time::Instant::now();
    until("its start", || times(3));
    assert!(asked.elapsed() < std::time::Duration::from_secs(4));
    drop(service);
}
