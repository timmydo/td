//! The list of open work through the operator's commands.
use super::*;
use std::io::Write;
use std::process::Stdio;

fn with_input(f: &Fixture, args: &[&str], input: &str) -> std::process::Output {
    let mut child = f
        .command(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A refusal may come before the input is read.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

pub(super) fn write(f: &Fixture, args: &[&str], input: &str) -> String {
    let r = with_input(f, args, input);
    let error = String::from_utf8_lossy(&r.stderr);
    assert!(r.status.success(), "{args:?} {error}");
    String::from_utf8(r.stdout).unwrap()
}

fn refuse(f: &Fixture, args: &[&str], input: &str, why: &str) {
    let r = with_input(f, args, input);
    let error = String::from_utf8(r.stderr).unwrap();
    assert!(!r.status.success() && r.stdout.is_empty(), "{args:?}");
    assert!(error.contains(why), "{args:?} {error}");
}

pub(super) fn file(f: &Fixture, area: &str, text: &str) -> String {
    write(f, &["issue-new", "repo", area], text)
        .trim_end()
        .to_owned()
}

fn store() -> Fixture {
    Fixture {
        db: Database::start(),
        scratch: TempDir::new("forge-issues").unwrap(),
        hands: Hands::default(),
    }
}

#[test]
fn an_issue_from_filing_to_closing_and_back() {
    let f = store();
    assert_eq!(f.run(&["issues", "repo"]), "");
    assert_eq!(f.run(&["issue-areas", "repo"]), "other\n");
    f.run(&["issue-area", "repo", "add", "td-web"]);
    f.run(&["issue-area", "repo", "add", "forge"]);
    assert_eq!(f.run(&["issue-areas", "repo"]), "forge\nother\ntd-web\n");

    let text = "Show drafts apart\r\n\r\nFirst line.\r\n\tSecond.\r\n\r\n";
    assert_eq!(file(&f, "forge", text), "1001");
    assert_eq!(file(&f, "td-web", "Dark mode"), "1002");
    assert_eq!(file(&f, "other", "Third\n"), "1003");
    let shown = f.run(&["issue", "repo", "1001"]);
    let mut lines = shown.lines();
    assert_eq!(lines.next(), Some("1 open unsorted forge"));
    assert!(lines.next().unwrap().starts_with("filed operator 20"));
    assert!(lines.next().unwrap().starts_with("changed operator 20"));
    assert!(
        shown.ends_with("Z\n\nShow drafts apart\n\nFirst line.\n\tSecond.\n"),
        "{shown}"
    );

    // Newest first within a priority, and only the owner's order above it.
    f.run(&["issue-priority", "repo", "1002", "1", "later"]);
    f.run(&["issue-priority", "repo", "1001", "1", "now"]);
    assert_eq!(file(&f, "forge", "Fourth"), "1004");
    assert_eq!(
        f.run(&["issues", "repo"]),
        "1001 now forge Show drafts apart\n1002 later td-web Dark mode\n\
         1004 unsorted forge Fourth\n1003 unsorted other Third\n"
    );
    assert_eq!(
        f.run(&["issues", "repo", "forge"]),
        "1001 now forge Show drafts apart\n1004 unsorted forge Fourth\n"
    );
    assert_eq!(f.run(&["issues", "repo", "none"]), "");

    // A write names the version it read.
    let edit = ["issue-edit", "repo", "1001", "2", "other"];
    write(&f, &edit, "Show drafts\n\nEdited.");
    refuse(&f, &edit, "Lost", "changed since that version");
    let shown = f.run(&["issue", "repo", "1001"]);
    assert!(shown.starts_with("3 open now other\n"), "{shown}");
    assert!(shown.ends_with("\n\nShow drafts\n\nEdited.\n"), "{shown}");

    let close =
        |number: &'static str, version: &'static str| ["issue-close", "repo", number, version];
    refuse(&f, &close("1001", "2"), "done", "changed since");
    refuse(&f, &close("1001", "3"), "two\nlines", "one line");
    refuse(&f, &close("1009", "1"), "done", "no such issue");
    write(&f, &close("1003", "1"), "not needed\n");
    write(&f, &close("1001", "3"), "done elsewhere");
    assert_eq!(
        f.run(&["issues", "repo"]),
        "1002 later td-web Dark mode\n1004 unsorted forge Fourth\n"
    );
    let closed = f.run(&["issues-closed", "repo"]);
    let row = |line: &str| {
        let (number, rest) = line.split_once(' ').unwrap();
        (
            number.to_owned(),
            rest.split_once(' ').unwrap().1.to_owned(),
        )
    };
    assert_eq!(
        closed.lines().map(row).collect::<Vec<_>>(),
        [
            ("1001".into(), "other Show drafts".into()),
            ("1003".into(), "other Third".into())
        ]
    );
    let shown = f.run(&["issue", "repo", "1001"]);
    assert!(shown.starts_with("4 closed now other\n"), "{shown}");
    assert!(shown.contains("\nreason done elsewhere\n"), "{shown}");

    // A closed one can only be reopened, and an open one not.
    let edit = ["issue-edit", "repo", "1001", "4", "other"];
    refuse(&f, &edit, "Changed", "is closed");
    refuse(&f, &close("1001", "4"), "again", "is closed");
    f.reject(&["issue-priority", "repo", "1001", "4", "next"]);
    refuse(&f, &["issue-reopen", "repo", "1002", "2"], "", "is open");
    f.run(&["issue-reopen", "repo", "1001", "4"]);
    assert!(f.run(&["issue", "repo", "1001"]).starts_with("5 open now "));
    assert!(!f.run(&["issues-closed", "repo"]).contains("1001"));
}

/// The line `issue` prints for a claim.
fn claimed(f: &Fixture, number: &str) -> Option<String> {
    f.run(&["issue", "repo", number])
        .lines()
        .take_while(|line| !line.is_empty())
        .find(|line| line.starts_with("claimed "))
        .map(str::to_owned)
}

#[test]
fn one_branch_holds_an_issue_until_it_ends() {
    use td_db_types::Value::{self, Text, Time, Uint};
    const SCHEMA: &[u8] = include_bytes!("../../../forge.tdb");
    let f = store();
    for text in ["One", "Two"] {
        file(&f, "other", text);
    }
    let claim = |number, branch| ["issue-claim", "repo", number, branch];
    let release = |number, branch| ["issue-release", "repo", number, branch];
    f.run(&claim("1001", "work/a"));
    assert_eq!(
        f.run(&["issues", "repo"]),
        "1002 unsorted other Two\n1001 unsorted other One [work/a]\n"
    );
    assert_eq!(
        f.run(&["issues", "repo", "other"]),
        f.run(&["issues", "repo"])
    );
    let line = claimed(&f, "1001").unwrap();
    assert!(
        line.starts_with("claimed work/a operator until 20"),
        "{line}"
    );
    // Another is refused, the holder renews, and the text's version stays.
    refuse(&f, &claim("1001", "work/b"), "", "another branch holds");
    f.run(&claim("1001", "refs/heads/work/a"));
    assert!(f.run(&["issue", "repo", "1001"]).starts_with("1 open "));
    refuse(&f, &release("1001", "work/b"), "", "no such claim");
    f.run(&release("1001", "work/a"));
    assert_eq!(claimed(&f, "1001"), None);
    refuse(&f, &release("1001", "work/a"), "", "no such claim");
    refuse(&f, &claim("1009", "work/a"), "", "no such issue");
    for bad in ["main", "refs/heads/main", "", "a..b", "-\n"] {
        f.reject(&claim("1001", bad));
    }

    // The owner ends whichever there is, and closing ends it too.
    f.run(&claim("1001", "work/b"));
    f.run(&["issue-release", "repo", "1001"]);
    refuse(&f, &["issue-release", "repo", "1001"], "", "no such claim");
    f.run(&claim("1002", "work/b"));
    write(&f, &["issue-close", "repo", "1002", "1"], "done");
    refuse(&f, &claim("1002", "work/b"), "", "is closed");
    f.run(&["issue-reopen", "repo", "1002", "2"]);
    assert_eq!(claimed(&f, "1002"), None);

    // A claim older than the given time no longer holds.
    f.run(&claim("1001", "work/a"));
    let take = |stale| {
        [
            Uint(1001),
            Text("refs/heads/work/b"),
            Time(stale),
            Text("operator"),
        ]
    };
    let run = |args: &[Value<'_>]| f.db.txn_as(SCHEMA, &[("claim_issue", args)]).1;
    assert!(!run(&take(0)));
    assert!(run(&take(i64::MAX)));
    assert!(claimed(&f, "1001").unwrap().starts_with("claimed work/b "));

    // One branch cannot take the whole list.
    for n in 1003..=1018 {
        assert_eq!(file(&f, "other", "More"), n.to_string());
        f.run(&["issue-claim", "repo", &n.to_string(), "work/c"]);
    }
    refuse(&f, &claim("1002", "work/c"), "", "at most 16");
    f.run(&claim("1003", "work/c"));

    // What has ended is not renewed or released, and makes room.
    let shown = claimed(&f, "1003");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let branch = Text("refs/heads/work/c");
    let ended = Time(i64::MAX);
    assert!(f.db.txn_as(SCHEMA, &[("renew_claims", &[branch, ended])]).1);
    assert_eq!(claimed(&f, "1003"), shown);
    let release = [Uint(1003), branch, ended];
    assert!(!f.db.txn_as(SCHEMA, &[("release_issue", &release)]).1);
    assert!(
        !f.db
            .txn_as(SCHEMA, &[("free_issue", &[Uint(1003), ended])])
            .1
    );
    assert!(
        f.db.txn_as(SCHEMA, &[("renew_claims", &[branch, Time(0)])])
            .1
    );
    assert!(claimed(&f, "1003") > shown);
    let next = [Uint(1002), branch, ended, Text("operator")];
    assert!(f.db.txn_as(SCHEMA, &[("claim_issue", &next)]).1);
    let list = f.run(&["issues", "repo"]);
    assert_eq!(list.matches("[work/c]").count(), 1, "{list}");
}

#[test]
#[ignore = "requires host Git"]
fn a_push_renews_what_its_branch_claims() {
    let (f, _) = ssh::fixture("sha256");
    for text in ["One", "Two"] {
        file(&f, "other", text);
    }
    f.run(&["issue-claim", "repo", "1001", TOPIC]);
    f.run(&["issue-claim", "repo", "1002", "work/else"]);
    let to = format!("HEAD:{TOPIC}");
    // The first push writes the branch whole and the second extends it.
    for text in ["one", "two"] {
        let before = (claimed(&f, "1001"), claimed(&f, "1002"));
        // The time is shown in seconds.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(f.scratch.join("renew"), text).unwrap();
        f.git(&["add", "renew"]);
        f.git(&["commit", "-m", text]);
        ssh::git_ssh(&f, &["push", "host:td.git", &to], true);
        assert!(claimed(&f, "1001") > before.0, "{before:?}");
        assert_eq!(claimed(&f, "1002"), before.1);
    }
}

#[test]
fn areas_are_a_list_the_owner_keeps() {
    let f = store();
    let new = ["issue-new", "repo", "forge"];
    refuse(&f, &new, "One", "not on the list");
    refuse(&f, &new, "One", "areas are:\nother\n");
    assert_eq!(file(&f, "other", "One"), "1001");
    f.run(&["issue-area", "repo", "add", "forge"]);
    refuse(&f, &["issue-area", "repo", "add", "forge"], "", "already");
    refuse(&f, &["issue-area", "repo", "add", "other"], "", "already");
    refuse(&f, &["issue-area", "repo", "add", "Forge"], "", "lowercase");
    // A refused one took no number.
    assert_eq!(file(&f, "forge", "Two"), "1002");

    // An issue keeps an area that is gone; no other can take it.
    f.run(&["issue-area", "repo", "remove", "forge"]);
    refuse(&f, &["issue-area", "repo", "remove", "forge"], "", "not on");
    refuse(&f, &["issue-area", "repo", "remove", "other"], "", "always");
    write(&f, &["issue-edit", "repo", "1002", "1", "forge"], "Two b");
    refuse(
        &f,
        &["issue-edit", "repo", "1001", "1", "forge"],
        "One",
        "not on",
    );
    assert_eq!(
        f.run(&["issues", "repo", "forge"]),
        "1002 unsorted forge Two b\n"
    );
    for n in 0..63 {
        f.run(&["issue-area", "repo", "add", &format!("area-{n}")]);
    }
    refuse(&f, &["issue-area", "repo", "add", "more"], "", "64 areas");
    assert_eq!(f.run(&["issue-areas", "repo"]).lines().count(), 64);
}

#[test]
fn a_text_is_bounded_and_plain() {
    let f = store();
    let new = ["issue-new", "repo", "other"];
    let long = "d".repeat(4096);
    let text = |lines: &str| format!("{}{lines}", "t".repeat(120));
    refuse(&f, &new, "", "a title is");
    refuse(&f, &new, &text("t"), "a title is");
    refuse(&f, &new, &"t".repeat(9000), "a title is");
    refuse(&f, &new, &text(&format!("\n{long}d")), "at most 4096 bytes");
    refuse(&f, &new, &"\r\n".repeat(20_000), "at most 4096 bytes");
    refuse(&f, &new, "One\n\u{202e}Two", "reorders");
    assert_eq!(file(&f, "other", &text(&format!("\n{long}"))), "1001");
    // Line ends of two bytes count as one.
    let lines = format!("One\r\n{}end", "\r\n".repeat(4093));
    assert_eq!(file(&f, "other", &lines), "1002");
    let shown = f.run(&["issue", "repo", "1002"]);
    assert!(shown.ends_with(&format!("One\n\n{}end\n", "\n".repeat(4092))));
    for args in [
        &["issue", "repo"][..],
        &["issue", "repo", "#1001"],
        &["issue", "repo", "1003"],
        &["issues", "repo", "other", "more"],
        &["issue-priority", "repo", "1001", "1", "urgent"],
        &["issue-reopen", "repo", "1001", "01"],
    ] {
        f.reject(args);
    }
}

#[test]
fn a_store_from_before_issues_or_claims_takes_them() {
    use td_db_types::Value::Text;
    const BEFORE: &[u8] = include_bytes!("../../../schema/forge-v11.tdb");
    for (from, interrupt) in [
        (10, &[][..]),
        (10, &["prepare", "activate"]),
        (11, &["begin", "activate"]),
    ] {
        let mut f = Fixture {
            db: Database::start_at(from),
            scratch: TempDir::new("forge-issues").unwrap(),
            hands: Hands::default(),
        };
        f.reject(&["issues", "repo"]);
        // One filed before claims takes one.
        let filed = [Text("other"), Text("Old"), Text(""), Text("operator")];
        if from == 11 {
            assert!(f.db.txn_as(BEFORE, &[("file_issue", &filed)]).1);
        }
        let steps = support::migration_steps(from, interrupt);
        assert_eq!(f.db.migrate(interrupt), steps);
        if from == 10 {
            assert_eq!(f.run(&["issues", "repo"]), "");
            assert_eq!(file(&f, "other", "Old"), "1001");
        }
        f.run(&["issue-claim", "repo", "1001", "work/a"]);
        assert_eq!(
            f.run(&["issues", "repo"]),
            "1001 unsorted other Old [work/a]\n"
        );
    }
}

#[test]
fn the_list_is_bounded() {
    use td_db_types::Value::{self, Text, Uint};
    const SCHEMA: &[u8] = include_bytes!("../../../forge.tdb");
    let f = store();
    let file = [Text("other"), Text("One"), Text(""), Text("operator")];
    let run = |calls: &[(&str, &[Value<'_>])]| assert!(f.db.txn_as(SCHEMA, calls).1);
    let numbers: Vec<u64> = (1001..=5098).collect();
    for part in numbers.chunks(128) {
        let closes: Vec<[Value<'_>; 4]> = part
            .iter()
            .map(|n| [Uint(*n), Uint(1), Text("done"), Text("operator")])
            .collect();
        let mut calls: Vec<(&str, &[Value<'_>])> = Vec::new();
        for close in &closes {
            calls.push(("file_issue", &file));
            calls.push(("close_issue", close));
        }
        run(&calls);
    }
    // Two went, of the 128 closed first and together the highest numbers.
    let closed = f.run(&["issues-closed", "repo"]);
    assert_eq!(closed.lines().count(), 4096);
    for (number, kept) in [(1001, true), (1126, true), (1127, false), (1128, false)] {
        let row = format!("{number} ");
        assert_eq!(
            closed.lines().any(|l| l.starts_with(&row)),
            kept,
            "{number}"
        );
    }
    assert_eq!(f.run(&["issues", "repo"]), "");
    for part in [512, 511] {
        let calls: Vec<(&str, &[Value<'_>])> = vec![("file_issue", &file); part];
        run(&calls);
    }
    let new = ["issue-new", "repo", "other"];
    assert_eq!(write(&f, &new, "Last"), "6122\n");
    refuse(&f, &new, "One more", "1024 issues are open");
    let reopen = ["issue-reopen", "repo", "5098", "2"];
    refuse(&f, &reopen, "", "1024 issues are open");
    write(&f, &["issue-close", "repo", "6122", "1"], "done");
    f.run(&reopen);
    assert_eq!(f.run(&["issues", "repo"]).lines().count(), 1024);
    assert_eq!(f.run(&["issues-closed", "repo"]).lines().count(), 4095);
}

fn request(f: &Fixture, actor: &str, line: &str) -> Command {
    let mut command = f.command(&["ssh", "repo", "td.git", actor]);
    command.env("SSH_ORIGINAL_COMMAND", line);
    command
}

fn answer(mut child: std::process::Child, input: &str) -> std::process::Output {
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn begin(mut command: Command) -> std::process::Child {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
#[ignore = "requires host Git"]
fn an_agent_with_access_files_edits_and_closes() {
    for format in ["sha1", "sha256"] {
        let (mut f, _) = ssh::fixture(format);
        let mode = if format == "sha1" {
            "trusted-sha1"
        } else {
            "write"
        };
        let ask = |f: &Fixture, line: &str, input: &str| {
            let r = answer(begin(request(f, "alpha", line)), input);
            let error = String::from_utf8(r.stderr).unwrap();
            if r.status.success() {
                Ok(String::from_utf8(r.stdout).unwrap())
            } else {
                assert!(r.stdout.is_empty());
                Err(error)
            }
        };
        let refused = |f: &Fixture, line: &str, input: &str, why: &str| {
            let error = ask(f, line, input).unwrap_err();
            assert!(error.contains(why), "{line}: {error}");
        };
        assert_eq!(ask(&f, "issues td.git", "").unwrap(), "");
        let new = "issue-new td.git other";
        assert_eq!(ask(&f, new, "One\n\nText\n").unwrap(), "1001\n");
        assert_eq!(file(&f, "other", "Two"), "1002");
        assert_eq!(
            ask(&f, "issues td.git other", "").unwrap(),
            "1002 unsorted other Two\n1001 unsorted other One\n"
        );
        let shown = ask(&f, "issue td.git 1001", "").unwrap();
        assert!(
            shown.starts_with("1 open unsorted other\nfiled alpha 20"),
            "{shown}"
        );
        assert_eq!(shown, f.run(&["issue", "repo", "1001"]));
        ask(&f, "issue-edit td.git 1002 1 other", "Two b").unwrap();
        assert!(f
            .run(&["issue", "repo", "1002"])
            .contains("\nchanged alpha 20"));
        ask(&f, "issue-close td.git 1001 1", "done").unwrap();
        assert!(ask(&f, "issue td.git 1001", "")
            .unwrap()
            .contains("\nreason done\n"));
        refused(&f, "issue-close td.git 1002 1", "done", "changed since");
        ask(&f, "issue-claim td.git 1002 work/a", "").unwrap();
        assert!(claimed(&f, "1002")
            .unwrap()
            .starts_with("claimed work/a alpha "));
        refused(&f, "issue-claim td.git 1002 work/b", "", "another branch");
        ask(&f, "issue-release td.git 1002 work/a", "").unwrap();
        refused(
            &f,
            "issue-new td.git gone",
            "One",
            "the areas are:\nother\n",
        );

        // What stays with the owner, and what is no request.
        for line in [
            "issue-priority td.git 1002 2 now",
            "issue-reopen td.git 1001 2",
            "issue-release td.git 1002",
            "issue-areas td.git",
            "issue-area td.git add one",
            "issues-closed td.git",
            "issues",
            "issues other.git",
            "issues  td.git",
            "issues td.git other more",
            "issue-new td.git other a b c",
            "issue td.git '1001'",
        ] {
            refused(&f, line, "One", "usage: ");
        }
        // Another name has no grant.
        for line in ["issues td.git", new] {
            let r = answer(begin(request(&f, "beta", line)), "One");
            assert!(!r.status.success() && r.stdout.is_empty());
        }

        // Access that ends while the text is on its way writes nothing,
        // whether or not it is given again. A request that was not
        // admitted yet when it changed proves nothing, so wait longer.
        let mut version = 1;
        for (line, taken) in [(new, false), ("issue-edit td.git 1002 1 other", true)] {
            for wait in 1.. {
                let late = begin(request(&f, "alpha", line));
                std::thread::sleep(std::time::Duration::from_secs(wait));
                for access in ["off", mode] {
                    f.run(&[
                        "set-agent",
                        "repo",
                        "alpha",
                        &version.to_string(),
                        TOPIC,
                        access,
                    ]);
                    version += 1;
                }
                let r = answer(late, "Late");
                let error = String::from_utf8(r.stderr).unwrap();
                if !r.status.success() && error.contains("access denied") {
                    break;
                }
                assert!(wait < 5, "{line}: {error}");
                // Admitted under the new grant, one was filed.
                if !taken {
                    let number = String::from_utf8(r.stdout).unwrap();
                    write(&f, &["issue-close", "repo", number.trim(), "1"], "late");
                }
            }
        }
        f.run(&[
            "set-agent",
            "repo",
            "alpha",
            &version.to_string(),
            TOPIC,
            "off",
        ]);
        for line in ["issues td.git", new] {
            refused(&f, line, "One", "access denied");
        }
        assert_eq!(f.run(&["issues", "repo"]), "1002 unsorted other Two b\n");

        // Neither does access from before a restore.
        version += 1;
        f.run(&[
            "set-agent",
            "repo",
            "alpha",
            &version.to_string(),
            TOPIC,
            mode,
        ]);
        ask(&f, "issues td.git", "").unwrap();
        let late = begin(request(&f, "alpha", new));
        std::thread::sleep(std::time::Duration::from_secs(1));
        f.db.restore(f.scratch.path());
        // Under load it may reach the store only while that is down.
        assert!(!answer(late, "Late").status.success());
        refused(&f, "issues td.git", "", "access denied");
        assert_eq!(f.run(&["issues", "repo"]), "1002 unsorted other Two b\n");
    }
}
