//! How main's stored history grows with landings.
use super::*;

const OTHER: &str = "refs/heads/work/other";

pub(super) fn push_to(f: &Fixture, branch: &str) -> String {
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

/// Opt-in because the stock Git fixture builds several GiB of real pack
/// files. The small run exercises the identical procedure at gate scale.
#[test]
#[ignore = "requires host Git"]
fn a_sparse_index_and_a_main_past_short_offsets() {
    use std::io::BufRead;
    let (count, size) = match std::env::var("TD_FORGE_LARGE_PACK").as_deref() {
        Ok("950") => (15, 63 << 20),
        Ok("1") => (34, 63 << 20),
        _ => (3, 1 << 17),
    };
    let f = Fixture::new("sha1");
    let base = main_tip(&f);
    let root = f.scratch.path();
    for n in 0..count {
        let file = format!("zero-{n}");
        File::create(root.join(&file))
            .unwrap()
            .set_len(size - n)
            .unwrap();
        f.git(&["add", &file]);
    }
    f.git(&["commit", "-q", "-m", "seed"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    f.git(&[
        "-c",
        "pack.compression=0",
        "-c",
        "pack.window=0",
        "bundle",
        "create",
        "seed.bundle",
        MAIN,
    ]);
    let bundle = root.join("seed.bundle");
    let mut source = std::io::BufReader::new(File::open(&bundle).unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(source.read_line(&mut line).unwrap() > 0);
        if line == "\n" {
            break;
        }
    }
    let path = root.join("seed.pack");
    let pack = File::create(&path).unwrap();
    let length = td_fs::sparse::copy(source, &pack, &mut [0; 4096], None).unwrap();
    assert!(length >= count * (size - count));
    assert_eq!(length > (1 << 31), count == 34);
    f.git(&["index-pack", "-o", "seed.idx", "seed.pack"]);
    let bytes = fs::read(&path).unwrap();
    let a = Alloc::UNLIMITED;
    let index = td_git::Tip::from_ref(td_git::Format::Sha1, &tip, MAIN)
        .unwrap()
        .time_bounded()
        .index_pack(&a, &bytes, |_, data| {
            td_git::pack::Id::Sha1(td_primitives::sha::sha1(data))
        })
        .unwrap();
    drop(bytes);
    assert_eq!(index, fs::read(root.join("seed.idx")).unwrap());
    f.run(&["update-refs", "repo", MAIN, &base, "seed.bundle"]);
    fs::remove_file(bundle).unwrap();
    f.run(&["protect-main", "repo", &tip, "0", "branch", SUITE]);
    whole_promotions(&f, 1);
    let tip = main_tip(&f);
    review::drop_indexes(&f);
    let measure = |args: &[&str]| {
        if count == 3 {
            f.run(args);
            return;
        }
        let mut child = f.command(args).spawn().unwrap();
        let status = format!("/proc/{}/status", child.id());
        let mut peak = 0;
        loop {
            if let Ok(text) = fs::read_to_string(&status) {
                if let Some(kib) = text.lines().find_map(|s| {
                    s.strip_prefix("VmHWM:")?
                        .split_whitespace()
                        .next()?
                        .parse::<u64>()
                        .ok()
                }) {
                    peak = peak.max(kib);
                }
            }
            if let Some(exit) = child.try_wait().unwrap() {
                assert!(exit.success(), "{args:?}: {exit}");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        eprintln!("{args:?}: pack {length} bytes, peak RSS {peak} KiB");
        assert!(peak > 0 && peak * 1024 < length / 2);
    };
    measure(&["main-size", "repo"]);
    measure(&["fsck", "repo", MAIN, &tip]);
    let url = format!("file://{}/repo", root.display());
    let upload = format!(r#"--upload-pack="$TD_FORGE_TEST" upload-ref {MAIN}"#);
    git_run(
        root,
        &["clone", "-q", "--bare", &upload, &url, "clone"],
        f.db.run(),
    );
    assert_eq!(git(&root.join("clone"), &["rev-parse", "HEAD"]).trim(), tip);
    git(&root.join("clone"), &["fsck", "--strict"]);
    f.run(&["repack-main", "repo"]);
    f.run(&["fsck", "repo", MAIN, &tip]);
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
    // What an approved PR lacked room for is no longer so.
    let note = f.scratch.join(format!("repo/no-room-{}", "1".repeat(64)));
    fs::write(&note, "").unwrap();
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
        assert!(note.exists());
    }
    let out = f.run(&["repack-main", "repo"]);
    assert!(!note.exists());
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

/// Commits each editing a line of one page and adding a file of their
/// own, so every commit's objects are new.
fn grow(f: &Fixture, range: std::ops::Range<usize>) -> Vec<String> {
    range
        .map(|i| {
            let page: String = (0..200)
                .map(|l| match l == i % 200 {
                    true => format!("line {l} edited by commit {i}\n"),
                    false => format!("line {l} of a page\n"),
                })
                .collect();
            fs::write(f.scratch.join("page"), page).unwrap();
            let file = format!("file{i}");
            fs::write(f.scratch.join(&file), format!("file {i}\n")).unwrap();
            f.git(&["add", "page", &file]);
            f.git(&["commit", "-q", "-m", &format!("commit {i}")]);
            f.git(&["rev-parse", "HEAD"])
        })
        .collect()
}

/// Land the commits as one branch pushed whole, so main stores a
/// boundary at the last only and a repack can shrink it.
fn land_commits(f: &Fixture, range: std::ops::Range<usize>) -> Vec<String> {
    let main = main_tip(f);
    if !f
        .run(&["show-ref", "repo"])
        .contains(&format!(" {TOPIC}\n"))
    {
        f.run(&["fork-ref", "repo", MAIN, &main, TOPIC]);
    }
    let commits = grow(f, range);
    let root = f.scratch.path();
    let url = format!("file://{}/repo", root.display());
    let options = ["-c", "core.compression=0", "-c", "pack.window=0"];
    let push = [
        &options[..],
        &["push", RECEIVE, &url, &format!("HEAD:{TOPIC}")],
    ];
    git_run(root, &push.concat(), f.db.run());
    let tip = commits.last().unwrap();
    land_branch(f, TOPIC, tip);
    assert_eq!(&main_tip(f), tip);
    commits
}

/// A client holding `at` of the work tree's history, and many commits
/// the forge never saw, newest first: its own branch, another mirror's
/// unrelated history and a rebased copy of older commits.
fn client(
    f: &Fixture,
    name: &str,
    format: &str,
    at: &str,
    rebase: &[String],
) -> std::path::PathBuf {
    let dir = f.scratch.join(name);
    let mark = format!("refs/heads/{name}");
    f.git(&["update-ref", &mark, at]);
    git(
        f.scratch.path(),
        &["init", "-q", "--bare", "--object-format", format, name],
    );
    git(
        &dir,
        &["fetch", "-q", "..", &format!("{mark}:refs/heads/main")],
    );
    let tree = git(&dir, &["rev-parse", &format!("{at}^{{tree}}")]);
    let commit = |parent: Option<&str>, tree: &str, date: u64, message: &str| {
        let mut args = vec!["commit-tree", tree.trim(), "-m", message];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        let out = git_command(&dir, Path::new(""))
            .env("GIT_COMMITTER_DATE", format!("{date} +0000"))
            .env("GIT_AUTHOR_DATE", format!("{date} +0000"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let mut lines = vec![("refs/heads/side", Some(at.to_owned()), 300, 1_900_000_000)];
    lines.push(("refs/remotes/mirror/main", None, 40, 1_950_000_000));
    for (r, mut parent, count, start) in lines {
        for n in 0..count {
            let message = format!("{r} {n}");
            parent = Some(commit(parent.as_deref(), &tree, start + n, &message));
        }
        git(&dir, &["update-ref", r, parent.as_deref().unwrap()]);
    }
    if let Some((first, rest)) = rebase.split_first() {
        let mut parent = git(&dir, &["rev-parse", &format!("{first}^")])
            .trim()
            .to_owned();
        for old in rest {
            let tree = git(&dir, &["rev-parse", &format!("{old}^{{tree}}")]);
            parent = commit(Some(&parent), &tree, 1_960_000_000, "rebased");
        }
        git(&dir, &["update-ref", "refs/heads/rebased", &parent]);
    }
    dir
}

fn loose(dir: &Path) -> usize {
    let counts = git(dir, &["count-objects", "-v"]);
    let count = counts.lines().find_map(|l| l.strip_prefix("count: "));
    count.unwrap().parse().unwrap()
}

/// Fetch main into `dir`, by SSH or the single-ref route, and return the
/// objects received, all of them unpacked.
fn fetch_into(f: &Fixture, dir: &Path, ssh: bool) -> usize {
    let before = loose(dir);
    let options = ["-c", "fetch.unpackLimit=1000000", "fetch"];
    let refspec = format!("+{MAIN}:refs/remotes/origin/main");
    let url = format!("file://{}/repo", f.scratch.path().display());
    let upload = format!(r#"--upload-pack="$TD_FORGE_TEST" upload-ref {MAIN}"#);
    let out = if ssh {
        let args = [&options[..], &["host:td.git", &refspec]].concat();
        channel(dir, f.db.run(), &f.scratch.join("repo"))
            .args(args)
            .output()
            .unwrap()
    } else {
        let args = [&options[..], &[&upload, &url, &refspec]].concat();
        git_output(dir, &args, f.db.run())
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("no common commits"), "{stderr}");
    git(dir, &["fsck", "--connectivity-only", "--no-dangling"]);
    assert_eq!(
        git(dir, &["rev-parse", "refs/remotes/origin/main"]).trim(),
        main_tip(f)
    );
    loose(dir) - before
}

/// A clone of a main with a damaged file fails and leaves the client with
/// no repository, not a wrong one.
#[test]
#[ignore = "requires host Git"]
fn a_clone_ends_at_a_damaged_pack_and_leaves_nothing() {
    let (f, _) = start("sha1", "branch");
    f.run(&["set-agent", "repo", "alpha", "0", TOPIC, "trusted-sha1"]);
    land_commits(&f, 0..2);
    let clone = |name: &str| {
        let out = channel(f.scratch.path(), f.db.run(), &f.scratch.join("repo"))
            .args(["clone", "-q", "--bare", "host:td.git", name])
            .output()
            .unwrap();
        let made = f.scratch.join(name).exists();
        assert_eq!(made, out.status.success(), "{out:?}");
        made
    };
    assert!(clone("whole"));
    let packs = repo_entry(f.scratch.path(), "objects-");
    let mut damaged = 0;
    for entry in fs::read_dir(packs).unwrap() {
        let path = entry.unwrap().path();
        let sound = fs::read(&path).unwrap();
        let mut bytes = sound.clone();
        // In the pack's own trailer, which is not sent: only the file's
        // digest tells.
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, bytes).unwrap();
        damaged += usize::from(!clone("damaged"));
        fs::write(&path, sound).unwrap();
        let _ = fs::remove_dir_all(f.scratch.join("damaged"));
    }
    assert!(damaged > 1, "{damaged} packs of main");
    assert!(clone("again"));
}

/// The same pack comes in side-band-64k packets as without them: main
/// whole, a stored suffix, what a selection finds and an empty pack.
#[test]
#[ignore = "requires host Git"]
fn a_pack_is_the_same_with_and_without_side_band() {
    let (f, base) = start("sha1", "branch");
    f.run(&["set-agent", "repo", "alpha", "0", TOPIC, "trusted-sha1"]);
    let tips = land_commits(&f, 0..5);
    let tip = tips.last().unwrap();
    let ask = |old: Option<&str>, caps: &str| {
        let fetch = hold_fetch(&f.db, f.scratch.path(), MAIN);
        let out = request_with(fetch, tip, old, caps);
        assert!(out.status.success());
        // The final line names the common commit, if there is one.
        let last = old.map_or("0008NAK\n".into(), |id| format!("ACK {id}\n"));
        let last = last.as_bytes();
        let at = out.stdout.windows(last.len()).rposition(|w| w == last);
        out.stdout.get(at.unwrap() + last.len()..).unwrap().to_vec()
    };
    for old in [None, Some(&base), tips.get(2), Some(tip)] {
        let old = old.map(String::as_str);
        let bare = ask(old, "ofs-delta");
        assert!(bare.starts_with(b"PACK"));
        for caps in [
            "side-band-64k ofs-delta",
            "side-band-64k no-progress ofs-delta",
        ] {
            let mut raw = ask(old, caps);
            let mut pack = Vec::new();
            loop {
                let size = std::str::from_utf8(raw.get(..4).unwrap()).unwrap();
                let size = usize::from_str_radix(size, 16).unwrap();
                if size == 0 {
                    assert_eq!(raw, b"0000");
                    break;
                }
                assert_eq!(raw.get(4), Some(&1), "only the pack, as nothing took long");
                pack.extend_from_slice(raw.get(5..size).unwrap());
                raw.drain(..size);
            }
            assert!(pack == bare, "{old:?} {caps}");
        }
    }
}

/// The objects reachable from `tip` and not from `held`.
fn lacking(f: &Fixture, held: &str, tip: &str) -> usize {
    let range = format!("{held}..{tip}");
    f.git(&["rev-list", "--objects", &range]).lines().count()
}

#[test]
#[ignore = "requires host Git"]
fn a_client_holding_any_commit_of_main_fetches_only_what_it_lacks() {
    for format in ["sha1", "sha256"] {
        let (f, _) = start(format, "branch");
        let mode = if format == "sha1" {
            "trusted-sha1"
        } else {
            "write"
        };
        f.run(&["set-agent", "repo", "alpha", "0", TOPIC, mode]);
        let mut c = Vec::new();
        for n in 0..4 {
            c.extend(land_commits(&f, n * 10..n * 10 + 10));
        }
        let at = |c: &[String], n: usize| c.get(n).unwrap().clone();
        // Neither client's commit of main is a stored boundary.
        let rebase = c.get(10..14).unwrap();
        let a = client(&f, "a", format, &at(&c, 15), rebase);
        let lacks = lacking(&f, &at(&c, 15), &at(&c, 39));
        assert_eq!(fetch_into(&f, &a, true), lacks);
        f.run(&["repack-main", "repo"]);
        c.extend(land_commits(&f, 40..50));
        let b = client(&f, "b", format, &at(&c, 25), &[]);
        let lacks = lacking(&f, &at(&c, 25), &at(&c, 49));
        assert_eq!(fetch_into(&f, &b, false), lacks);
        let lacks = lacking(&f, &at(&c, 39), &at(&c, 49));
        assert_eq!(fetch_into(&f, &a, true), lacks);
    }
}

/// A push whose base lost its index holds all of the base in memory, so
/// several at once take turns with it and with a read's rebuild.
#[test]
#[ignore = "requires host Git"]
fn a_push_without_an_index_takes_its_turn_to_rebuild() {
    let (f, _) = start("sha1", "branch");
    rebuild_rounds(&f, 1);
    let main = fetch_main(&f);
    f.run(&["fork-ref", "repo", MAIN, &main, TOPIC]);
    f.git(&["checkout", "-q", "-B", "next", &main]);
    f.git(&["commit", "-q", "--allow-empty", "-m", "next"]);
    review::drop_indexes(&f);
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {TOPIC}"#);
    let r = std::process::Command::new("git")
        .current_dir(f.scratch.path())
        .args(["push", &receive, "./repo", &format!("HEAD:{TOPIC}")])
        .env("TD_FORGE_TEST", SERVER)
        .env("TD_FORGE_RUN", f.db.run())
        .env("TD_FORGE_TIMINGS", "1")
        .output()
        .unwrap();
    assert!(r.status.success(), "{r:?}");
    let said = String::from_utf8(r.stderr).unwrap();
    let at = |stage: &str| said.find(&format!("stage {stage} "));
    let (turn, read) = (at("await-rebuild"), at("authenticate-base"));
    assert!(turn.is_some() && turn < read, "{said}");
}

/// Rebuild the read index before copying the seed to the new pack.
#[test]
#[ignore = "requires host Git"]
fn a_repack_reads_its_seed_once_the_index_is_there() {
    let (f, _) = start("sha1", "branch");
    rebuild_rounds(&f, 1);
    review::drop_indexes(&f);
    let r = f
        .command(&["repack-main", "repo"])
        .env("TD_FORGE_TIMINGS", "1")
        .output()
        .unwrap();
    assert!(r.status.success(), "{r:?}");
    let said = String::from_utf8(r.stderr).unwrap();
    let at = |stage: &str| said.find(&format!("stage {stage} ")).unwrap();
    assert!(at("verify-snapshot") < at("read-seed"), "{said}");
    assert!(at("encode-index") < at("read-seed"), "{said}");
}

// Only a debug build takes the allowed memory from the environment.
#[cfg(debug_assertions)]
#[test]
#[ignore = "requires host Git"]
fn a_full_forge_refuses_growth_with_its_sizes_and_keeps_reading() {
    const MEMORY: &str = "TD_FORGE_TEST_MEMORY";
    let (f, _) = start("sha1", "branch");
    rebuild_rounds(&f, 1);
    let size = |memory: &str| {
        let out = f
            .command(&["main-size", "repo"])
            .env(MEMORY, memory)
            .output();
        let out = String::from_utf8(out.unwrap().stdout).unwrap();
        let mut found = std::collections::BTreeMap::new();
        for line in out.lines() {
            let (name, n) = line.split_once(' ').unwrap();
            found.insert(name.to_owned(), n.parse::<u64>().unwrap());
        }
        assert_eq!(found.len(), 6);
        move |name: &str| *found.get(name).unwrap()
    };
    let tip = |branch: &str| {
        let refs = f.run(&["show-ref", "repo"]);
        let mut tips = refs.lines().filter_map(|l| l.split_once(' '));
        tips.find(|(_, name)| *name == branch).unwrap().0.to_owned()
    };
    let now = size("100000000000");
    let needed = now("memory_needed_bytes");
    assert!(needed > now("pack_bytes") && now("links") > 0 && now("objects") > 0);
    assert_eq!(now("full_percent"), 1);
    let needed = needed.to_string();
    assert_eq!(size(&needed)("full_percent"), 100);

    // An edit that is rebuilt on another landing, so main itself grows.
    let main = fetch_main(&f);
    let push = |branch: &str, memory: &str| {
        let receive =
            format!(r#"--receive-pack={MEMORY}={memory} "$TD_FORGE_TEST" receive-pack {branch}"#);
        std::process::Command::new("git")
            .current_dir(f.scratch.path())
            .args(["push", &receive, "./repo", &format!("HEAD:{branch}")])
            .env("TD_FORGE_TEST", SERVER)
            .env("TD_FORGE_RUN", f.db.run())
            .output()
            .unwrap()
    };
    // Local receive-pack can also create a branch without a base.
    let initial = "refs/heads/work/initial";
    let r = push(initial, "1");
    assert!(!r.status.success(), "{r:?}");
    assert!(String::from_utf8(r.stderr)
        .unwrap()
        .contains("(repository full)"));
    assert!(!f.run(&["show-ref", "repo"]).contains(initial));
    assert!(push(initial, "100000000000").status.success());

    let twin = "refs/heads/work/twin";
    f.run(&["fork-ref", "repo", MAIN, &main, twin]);
    for branch in [TOPIC, OTHER] {
        f.run(&["fork-ref", "repo", MAIN, &main, branch]);
        f.git(&["checkout", "-q", "-B", "next", &main]);
        let name = branch.rsplit('/').next().unwrap();
        fs::write(f.scratch.join(name), "more\n").unwrap();
        f.git(&["add", name]);
        f.git(&["commit", "-q", "-m", name]);
        // Its branch cannot grow while the forge is full.
        let r = push(branch, &needed);
        let said = String::from_utf8(r.stderr).unwrap();
        assert!(!r.status.success());
        for part in ["(repository full)", "of memory to verify", "repack-main"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert_eq!(tip(branch), main);
        push_to(&f, branch);
    }
    // A landing is refused too, whether main takes the pushed packs as they
    // are, on a machine made smaller since, or is given new ones.
    let refused = |plan: &Plan| {
        let before = main_tip(&f);
        let needed = size("100000000000")("memory_needed_bytes").to_string();
        let r = f
            .command(&plan.land())
            .env(MEMORY, &needed)
            .output()
            .unwrap();
        assert!(!r.status.success());
        let said = String::from_utf8(r.stderr).unwrap();
        assert!(said.contains("the repository is full"), "{said}");
        assert_eq!(main_tip(&f), before);
        before
    };
    let plan = approve_branch(&f, OTHER, &tip(OTHER));
    refused(&plan);
    f.run(&plan.land());
    // The same commits on the same main fit just where the landed ones do.
    let needed = size("100000000000")("memory_needed_bytes");
    assert!(!push(twin, &(needed - 1).to_string()).status.success());
    assert!(push(twin, &needed.to_string()).status.success());
    let plan = approve_branch(&f, TOPIC, &tip(TOPIC));
    let before = refused(&plan);
    // Reading and repacking what is stored need no room for more.
    for args in [
        &["fsck", "repo", MAIN, &before][..],
        &["cat-path", "repo", MAIN, &before, "large"],
        &["repack-main", "repo"],
    ] {
        let r = f.command(args).env(MEMORY, "1").output().unwrap();
        assert!(r.status.success(), "{args:?} {r:?}");
    }
    f.run(&plan.land());
    assert_ne!(main_tip(&f), before);
}
