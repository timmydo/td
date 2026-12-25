//! Pushes that carry objects their branch already stores, as reverting
//! an older change does: a thin pack leaves out only what the boundary
//! commit's own tree holds.
use super::*;
use std::io::Write;
use std::process::Stdio;

const ORIGIN: &str = "host:td.git";

#[derive(Clone, Copy)]
enum Via {
    Ssh,
    Local,
}

fn text(name: &str, lines: std::ops::Range<usize>) -> String {
    lines
        .map(|i| format!("{name} line {i:04} {:x}\n", i * 7919))
        .collect()
}

fn commit(f: &Fixture, files: &[(&str, &str)]) -> String {
    for (file, content) in files {
        fs::create_dir_all(f.scratch.join(file).parent().unwrap()).unwrap();
        fs::write(f.scratch.join(file), content).unwrap();
        f.git(&["add", file]);
    }
    f.git(&["commit", "-m", "edit"]);
    f.git(&["rev-parse", "HEAD"])
}

// Bring `path` back exactly as `from` had it.
fn restore(f: &Fixture, from: &str, path: &str) -> String {
    f.git(&["checkout", from, "--", path]);
    f.git(&["commit", "-m", "restore"]);
    f.git(&["rev-parse", "HEAD"])
}

fn push(f: &Fixture, via: Via) {
    match via {
        Via::Ssh => {
            ssh::git_ssh(f, &["push", ORIGIN, "HEAD"], true);
        }
        Via::Local => {
            f.push();
        }
    }
}

// What a push of `new` onto `old` sends besides new objects.
fn resent(f: &Fixture, old: &str, new: &str) -> Vec<String> {
    let ids = |args: &[&str]| -> Vec<String> {
        f.git(args)
            .lines()
            .filter_map(|l| l.split_whitespace().next().map(str::to_owned))
            .collect()
    };
    let known = ids(&["rev-list", "--objects", old]);
    let mut sent = ids(&["rev-list", "--objects", new, &format!("^{old}")]);
    sent.retain(|id| known.contains(id));
    sent
}

// Every object of a self-contained pack, with its delta base if any.
fn shape(f: &Fixture, pack: &str) -> Vec<(String, Option<String>)> {
    f.git(&["index-pack", pack]);
    let index = format!("{}.idx", pack.strip_suffix(".pack").unwrap());
    f.git(&["verify-pack", "-v", &index])
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|l| {
            l.get(1)
                .is_some_and(|kind| ["commit", "tree", "blob"].contains(kind))
        })
        .map(|l| {
            let id = l.first().unwrap().to_string();
            (id, l.get(6).map(|base| base.to_string()))
        })
        .collect()
}

// A pack of exactly these objects, deltas among themselves.
fn packed(f: &Fixture, ids: &[&str], by_offset: bool) -> Vec<u8> {
    let mut cmd = git_command(f.scratch.path(), f.db.run());
    cmd.args(["pack-objects", "-q", "--stdout", "--no-reuse-delta"]);
    if by_offset {
        cmd.arg("--delta-base-offset");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{}", ids.join("\n")).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    output.stdout
}

// Speak the push protocol with a pack Git itself would not choose.
fn send(f: &Fixture, via: Via, format: &str, old: &str, new: &str, pack: &[u8]) {
    let mut cmd = match via {
        Via::Ssh => {
            let mut cmd = f.command(&["ssh", "repo", "td.git", "alpha"]);
            cmd.env("SSH_ORIGINAL_COMMAND", "git-receive-pack 'td.git'");
            cmd
        }
        Via::Local => f.command(&["receive-pack", TOPIC, "repo"]),
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let line = format!("{old} {new} {TOPIC}\0report-status object-format={format}");
    write!(input, "{:04x}{line}0000", line.len() + 4).unwrap();
    input.write_all(pack).unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && said.contains(&format!("ok {TOPIC}\n")),
        "{said} {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// The branch verifies from its packs alone, and a full fetch of it and
// one from `behind` are whole and carry no object twice.
fn check(f: &Fixture, tip: &str, behind: &str) {
    for index in repo_files(f) {
        fs::write(index, b"broken").unwrap();
    }
    f.run(&["fsck", "repo", TOPIC, tip]);
    let _ = fs::remove_dir_all(f.scratch.join("full"));
    ssh::git_ssh(f, &["clone", "--bare", ORIGIN, "full"], true);
    let mut ids = Vec::new();
    for entry in fs::read_dir(f.scratch.join("full/objects/pack")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "pack") {
            let copy = f.scratch.join("fetched.pack");
            fs::write(copy, fs::read(path).unwrap()).unwrap();
            ids.extend(shape(f, "fetched.pack").into_iter().map(|(id, _)| id));
        }
    }
    let sent = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert!(sent > 0);
    assert_eq!(ids.len(), sent);
    ssh::git_ssh(f, &["-C", behind, "fetch", "origin"], true);
    for (dir, name) in [("full", TOPIC), (behind, "refs/remotes/origin/work/topic")] {
        f.git(&["-C", dir, "fsck", "--strict"]);
        assert_eq!(f.git(&["-C", dir, "rev-parse", name]), tip);
        f.git(&["-C", dir, "rev-list", "--objects", name]);
    }
}

fn repo_files(f: &Fixture) -> Vec<std::path::PathBuf> {
    fs::read_dir(f.scratch.join("repo"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("verified-ref-"))
        })
        .collect()
}

#[test]
#[ignore = "requires host Git"]
fn a_push_may_carry_objects_its_branch_stores() {
    for format in ["sha1", "sha256"] {
        for via in [Via::Ssh, Via::Local] {
            let (f, base) = ssh::fixture(format);
            f.git(&["checkout", "-b", "work/topic"]);
            let page = text("page", 0..400);
            let a = commit(
                &f,
                &[
                    ("page", &page),
                    ("dir/one", &text("one", 0..50)),
                    ("dir/sub/two", &text("two", 0..50)),
                    ("other", "first"),
                ],
            );
            // The local receiver creates a branch only from a whole pack.
            push(&f, Via::Ssh);
            commit(
                &f,
                &[
                    ("page", &text("page", 1..400)),
                    ("dir/one", "changed"),
                    ("dir/sub/two", "changed"),
                ],
            );
            push(&f, via);
            let c = commit(&f, &[("other", "second")]);
            push(&f, via);
            ssh::git_ssh(&f, &["clone", ORIGIN, "behind"], true);

            // One file, then a whole directory.
            let d = restore(&f, &a, "page");
            assert_eq!(
                resent(&f, &c, &d),
                [f.git(&["rev-parse", &format!("{a}:page")])]
            );
            push(&f, via);
            check(&f, &d, "behind");
            let e = restore(&f, &a, "dir");
            assert_eq!(resent(&f, &d, &e).len(), 4);
            push(&f, via);
            check(&f, &e, "behind");

            // The stored page as a delta of a new object, and as the
            // base new objects name by ID and by offset.
            let stored = f.git(&["rev-parse", &format!("{a}:page")]);
            let mut old = e;
            for (n, by_offset, larger) in [
                (0, false, true),
                (1, true, true),
                (2, false, false),
                (3, true, false),
            ] {
                let content = match larger {
                    true => text("page", 0..420 + n),
                    false => text("page", 0..380 - n),
                };
                let new = commit(&f, &[("near", &content)]);
                let tree = f.git(&["rev-parse", "HEAD^{tree}"]);
                let near = f.git(&["rev-parse", "HEAD:near"]);
                let pack = packed(&f, &[&new, &tree, &near, &stored], by_offset);
                fs::write(f.scratch.join("sent.pack"), &pack).unwrap();
                let (child, parent) = match larger {
                    true => (&stored, &near),
                    false => (&near, &stored),
                };
                let entry = (child.clone(), Some(parent.clone()));
                assert!(shape(&f, "sent.pack").contains(&entry));
                send(&f, via, format, &old, &new, &pack);
                old = new;
            }
            check(&f, &old, "behind");

            // Landing the branch puts one copy on main, and a branch
            // from there may bring back what main itself changed.
            let pin = ssh::pin_of(&f, TOPIC);
            let p = prepare(&f, &pin, &base, &old, "0");
            p.pass(&f, &pin, 0);
            p.approve(&f, "1");
            f.run(&p.land());
            f.run(&["fsck", "repo", MAIN, &old]);
            f.git(&["rm", "-r", "dir"]);
            commit(&f, &[("page", "gone")]);
            push(&f, Via::Ssh);
            let again = restore(&f, &a, "dir");
            push(&f, via);
            check(&f, &again, "behind");
        }
    }
}
