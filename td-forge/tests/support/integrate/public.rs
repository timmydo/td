use super::*;

const STATUS: &[&str] = &["public-status", "site"];
const UPLOAD: &str = r#"--upload-pack="$TD_FORGE_TEST" upload-public"#;

fn publish<'a>(p: &'a Plan, old: &'a str) -> [&'a str; 6] {
    ["publish-public", "repo", &p.ticket, &p.tip, old, "site"]
}

fn next(f: &Fixture, base: &str, n: u64, name: &str) -> Plan {
    let tip = f.submit(name);
    let pin = format!("{n}:{tip}");
    let p = prepare(f, &pin, base, &tip, "0");
    p.pass(f, &pin, 0);
    p.approve(f, "1");
    f.run(&p.land());
    p
}

#[test]
#[ignore = "requires host Git"]
fn group_read_preserves_the_reader_across_both_public_slots() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (f, base) = start("sha1", "topic");
    let parent = f.scratch.path().join("release");
    fs::create_dir(&parent).unwrap();
    let init = ["init-public", "release/main", "--group-read"];
    f.reject(&init);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o2750)).unwrap();
    f.reject(&["init-public", "release/main", "--unknown"]);
    let root = parent.join("main");
    fs::create_dir(&root).unwrap();
    let inode = root.metadata().unwrap().ino();
    f.reject(&init);
    assert_eq!(root.metadata().unwrap().ino(), inode);
    fs::remove_dir(&root).unwrap();
    f.run(&init);
    f.reject(&init);
    let gid = parent.metadata().unwrap().gid();
    let a = next(&f, &base, 3, "one");
    let b = next(&f, &a.tip, 5, "two");
    for (plan, old, slot) in [(&a, "-", "a"), (&b, a.tip.as_str(), "b")] {
        f.run(&[
            "publish-public",
            "repo",
            &plan.ticket,
            &plan.tip,
            old,
            "release/main",
        ]);
        f.run(&["verify-public", "release/main", &plan.tip]);
        let directory = root.join(slot);
        for file in [
            root.join("current"),
            directory.join("snapshot.head"),
            directory.join("snapshot.pack"),
            directory.join("snapshot.idx"),
        ] {
            let m = file.metadata().unwrap();
            assert_eq!((m.gid(), m.mode() & 0o7777), (gid, 0o640));
        }
    }
}

#[test]
#[ignore = "requires host Git"]
fn publish_only_landed_main_and_pin_old_fetch() {
    use std::io::Read;
    use std::process::Stdio;
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "topic");
        let root = f.scratch.path();
        f.run(&["init-public", "site"]);
        f.reject(&["init-public", "site"]);
        assert_eq!(f.run(STATUS), "-\n");
        f.reject(&["upload-public", "site"]);
        let tip = f.submit("first");
        let pin = format!("3:{tip}");
        let a = prepare(&f, &pin, &base, &tip, "0");
        a.pass(&f, &pin, 0);
        a.approve(&f, "1");
        f.reject(&publish(&a, "-"));
        f.run(&a.land());
        let b = next(&f, &a.tip, 5, "second");
        f.reject(&["publish-public", "repo", &a.ticket, &b.tip, "-", "site"]);
        f.reject(&publish(&a, &base));
        f.race(&publish(&a, "-"));
        let url = format!("file://{}/site", root.display());
        f.git(&["clone", "--bare", "--no-local", UPLOAD, &url, "clone"]);
        assert_eq!(
            f.git(&["-C", "clone", "show-ref"]),
            format!("{} {MAIN}", a.tip)
        );
        assert!(!git_output(
            &root.join("clone"),
            &["cat-file", "-e", &b.tip],
            Path::new("")
        )
        .status
        .success());
        let mut fetch = f
            .command(&["upload-public", "site"])
            .env_remove("TD_FORGE_RUN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        fetch
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut [0; 4])
            .unwrap();
        f.reject(&publish(&b, "-"));
        f.run(&publish(&b, &a.tip));
        let c = next(&f, &b.tip, 7, "third");
        f.run(&["init-public", "later"]);
        let mut jump = publish(&a, "-");
        *jump.last_mut().unwrap() = "later";
        f.run(&jump);
        f.run(&["publish-public", "repo", &c.ticket, &c.tip, &a.tip, "later"]);
        let other = "a".repeat(if format == "sha1" { 64 } else { 40 });
        f.reject(&publish(&c, &other));
        let reply = f
            .command(&["public-status", "later"])
            .env_remove("TD_FORGE_RUN")
            .output()
            .unwrap();
        assert!(reply.status.success());
        assert_eq!(reply.stdout, format!("{format} {}\n", c.tip).as_bytes());
        f.reject(&publish(&c, &a.tip));
        f.run(&publish(&c, &b.tip));
        f.reject(&publish(&a, &c.tip));
        f.reject(&publish(&c, &c.tip));
        assert_eq!(f.run(STATUS), format!("{format} {}\n", c.tip));
        check_full(&f.db, root, STATUS);
        let bytes = finish_fetch(fetch, &a.tip);
        let first = a.export(&f);
        assert!(bytes.ends_with(
            first
                .split_at(first.windows(2).position(|p| p == b"\n\n").unwrap() + 2)
                .1
        ));
        let upload = || {
            f.command(&["upload-public", "site"])
                .env_remove("TD_FORGE_RUN")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let suffix = fetch_since(upload(), &c.tip, &a.tip);
        let recent = fetch_since(upload(), &c.tip, &b.tip);
        assert!(recent.len() < suffix.len() && suffix.len() < c.export(&f).len());
        let other = "7".repeat(a.tip.len());
        let full = request_pack(upload(), &c.tip, Some(&other));
        assert!(full.status.success() && full.stdout.windows(8).any(|w| w == b"NAK\nPACK"));
        let selector = root.join("site/current");
        let original = fs::read(&selector).unwrap();
        let mut changed = original.clone();
        *changed.last_mut().unwrap() ^= 1;
        fs::write(&selector, &changed).unwrap();
        f.reject(STATUS);
        fs::write(&selector, original).unwrap();
        let pack = root.join("site/a/snapshot.pack");
        let original = fs::read(&pack).unwrap();
        let mut damaged = original.clone();
        let last = damaged.len() - c.tip.len() / 2 - 1;
        *damaged.get_mut(last).unwrap() ^= 1;
        fs::write(&pack, damaged).unwrap();
        let bad = request_pack(upload(), &c.tip, Some(&b.tip));
        assert!(!bad.status.success() && !bad.stdout.windows(4).any(|w| w == b"PACK"));
        fs::write(&pack, original).unwrap();
        let secret = f.submit("private");
        f.git(&[
            "-C",
            "clone",
            "fetch",
            UPLOAD,
            &url,
            "+refs/heads/main:refs/heads/main",
        ]);
        assert_eq!(
            f.git(&["-C", "clone", "show-ref"]),
            format!("{} {MAIN}", c.tip)
        );
        assert!(!git_output(
            &root.join("clone"),
            &["cat-file", "-e", &secret],
            Path::new("")
        )
        .status
        .success());
        f.git(&["-C", "clone", "fsck", "--strict"]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn interrupted_staging_leaves_current_readable() {
    use std::os::unix::fs::symlink;
    let (f, base) = start("sha1", "topic");
    let root = f.scratch.join("site");
    f.run(&["init-public", "site"]);
    let a = next(&f, &base, 3, "first");
    let before = packs(f.scratch.path());
    let b = next(&f, &a.tip, 5, "second");
    f.run(&publish(&a, "-"));
    let original = f.run(STATUS);
    let current = root.join("current");
    let selector = fs::read(&current).unwrap();
    let index = root.join("b/snapshot.idx");
    fs::create_dir(&index).unwrap();
    f.reject(&publish(&b, &a.tip));
    assert!(root.join("b/snapshot.pack").is_file());
    assert_eq!(original, f.run(STATUS));
    assert_eq!(fs::read(&current).unwrap(), selector);
    fs::remove_dir(index).unwrap();
    for raw in [
        b"".as_slice(),
        b"a",
        b"c bad\n",
        b"-\nextra",
        &[1; 68],
        format!("b {}\n", a.tip).as_bytes(),
        format!("a {}\n", b.tip).as_bytes(),
    ] {
        fs::write(&current, raw).unwrap();
        f.reject(STATUS);
        f.reject(&["upload-public", "site"]);
        f.reject(&publish(&b, &a.tip));
    }
    fs::rename(&current, root.join("saved")).unwrap();
    fs::write(root.join("saved"), &selector).unwrap();
    symlink("saved", &current).unwrap();
    f.reject(STATUS);
    f.reject(&publish(&b, &a.tip));
    fs::rename(root.join("saved"), &current).unwrap();
    fs::rename(root.join("a"), root.join("saved-a")).unwrap();
    f.git(&["branch", "other", &a.tip]);
    f.git(&["bundle", "create", "other.bundle", "refs/heads/other"]);
    f.run(&["import-bundle", "other.bundle", "site/a"]);
    f.reject(STATUS);
    fs::rename(root.join("a"), root.join("other")).unwrap();
    fs::rename(root.join("saved-a"), root.join("a")).unwrap();
    fs::rename(root.join("b"), root.join("saved-b")).unwrap();
    symlink("a", root.join("b")).unwrap();
    f.reject(&publish(&b, &a.tip));
    assert_eq!(original, f.run(STATUS));
    fs::remove_file(root.join("b")).unwrap();
    fs::rename(root.join("saved-b"), root.join("b")).unwrap();
    let path = packs(f.scratch.path())
        .into_iter()
        .find(|p| !before.contains(p))
        .unwrap();
    let raw = fs::read(&path).unwrap();
    fs::write(&path, b"broken").unwrap();
    f.reject(&publish(&b, &a.tip));
    assert_eq!(original, f.run(STATUS));
    fs::write(path, raw).unwrap();
    f.run(&publish(&b, &a.tip));
    assert_eq!(f.run(STATUS), format!("sha1 {}\n", b.tip));
}

#[test]
#[ignore = "requires host Git"]
fn verify_active_pack_and_index_without_database() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "topic");
        let a = next(&f, &base, 3, "first");
        let b = next(&f, &a.tip, 5, "later");
        f.run(&["init-public", "site"]);
        let verify = ["verify-public", "site", &a.tip];
        for id in [
            "-",
            "bad",
            &"0".repeat(a.tip.len()),
            &"B".repeat(a.tip.len()),
        ] {
            let response = f.command(&["verify-public", "site", id]).output().unwrap();
            assert!(!response.status.success() && response.stderr.starts_with(b"usage:"));
        }
        f.reject(&["verify-public", "site"]);
        f.reject(&["verify-public", "site", &a.tip, "extra"]);
        f.reject(&["verify-public", "/dev/null", &a.tip]);
        f.reject(&verify);
        f.run(&publish(&a, "-"));
        let check = || {
            f.command(&verify)
                .env_remove("TD_FORGE_RUN")
                .output()
                .unwrap()
        };
        let r = check();
        assert!(r.status.success() && r.stdout.is_empty());
        f.reject(&["verify-public", "site", &b.tip]);
        for file in ["snapshot.pack", "snapshot.idx", "snapshot.head"] {
            let path = f.scratch.join("site/a").join(file);
            let good = fs::read(&path).unwrap();
            let mut bad = good.clone();
            *bad.get_mut(16).unwrap() ^= 1;
            fs::write(&path, bad).unwrap();
            let failed = check();
            assert!(!failed.status.success() && failed.stdout.is_empty());
            fs::write(&path, good.get(..good.len() - 1).unwrap()).unwrap();
            assert!(!check().status.success());
            fs::write(&path, good).unwrap();
            let r = check();
            assert!(r.status.success() && r.stdout.is_empty());
        }
        // A wrong CRC with a valid index checksum still fails a scrub.
        let idx = f.scratch.join("site/a/snapshot.idx");
        let good = fs::read(&idx).unwrap();
        let mut longer = good.clone();
        longer.push(0);
        fs::write(&idx, longer).unwrap();
        assert!(!check().status.success());
        fs::remove_file(&idx).unwrap();
        std::os::unix::fs::symlink("snapshot.pack", &idx).unwrap();
        assert!(!check().status.success());
        fs::remove_file(&idx).unwrap();
        let mut altered = good.clone();
        let width = a.tip.len() / 2;
        let count = u32::from_be_bytes(good.get(1028..1032).unwrap().try_into().unwrap()) as usize;
        *altered.get_mut(1032 + width * count).unwrap() ^= 1;
        let (prefix, trailer) = altered.split_at_mut(good.len() - width);
        if width == 20 {
            trailer.copy_from_slice(&sha1(prefix));
        } else {
            trailer.copy_from_slice(&Sha256::digest(prefix));
        }
        fs::write(&idx, altered).unwrap();
        assert!(!check().status.success());
        fs::write(&idx, good).unwrap();
        f.run(&publish(&b, &a.tip));
        f.reject(&verify);
        f.run(&["verify-public", "site", &b.tip]);
    }
}

fn files(format: &str) -> (Fixture, Plan) {
    use std::os::unix::fs::symlink;
    let (f, base) = start(format, "topic");
    let root = f.scratch.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/code & text"), b"fn <main>() { 'x' }\n").unwrap();
    fs::write(root.join("src/image"), [255, 0, 8]).unwrap();
    fs::write(root.join("script"), b"executable").unwrap();
    symlink("../repo", root.join("src/link")).unwrap();
    f.git(&["add", "src", "script"]);
    f.git(&["update-index", "--chmod=+x", "script"]);
    f.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{base},vendor"),
    ]);
    let p = next(&f, &base, 3, "public <title>");
    f.run(&["init-public", "site"]);
    f.run(&publish(&p, "-"));
    (f, p)
}

#[test]
#[ignore = "requires host Git"]
fn browse_active_snapshot_against_git() {
    for format in ["sha1", "sha256"] {
        let (f, p) = files(format);
        let root = f.scratch.path();
        let read = |args: &[&str]| {
            let r = f.command(args).env_remove("TD_FORGE_RUN").output().unwrap();
            assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
            r.stdout
        };
        for (dir, refspec) in [(None, "HEAD"), (Some("src"), "HEAD:src")] {
            let mut args = vec!["public-tree", "site", &p.tip];
            args.extend(dir);
            assert_eq!(read(&args), git_bytes(root, &["ls-tree", "-z", refspec]));
            check_full(&f.db, root, &args);
        }
        for path in ["src/code & text", "src/image", "src/link", "script"] {
            assert_eq!(
                read(&["public-file", "site", &p.tip, path]),
                git_bytes(root, &["cat-file", "blob", &format!("HEAD:{path}")])
            );
        }
        for path in [
            "vendor",
            "src/link/file",
            "src/..",
            "../repo",
            "src/.git",
            "/src",
            "",
        ] {
            for op in ["public-tree", "public-file"] {
                f.reject(&[op, "site", &p.tip, path]);
            }
        }
        check_full(&f.db, root, &["public-file", "site", &p.tip, "script"]);
        f.run(&["init-public", "empty"]);
        for op in ["public-file", "public-tree"] {
            f.reject(&[op, "empty", &p.tip, "script"]);
            f.reject(&[op, "site", &p.tip, "script", "extra"]);
            for path in ["x".repeat(4097), "x/".repeat(64) + "x"] {
                let response = f.command(&[op, "site", &p.tip, &path]).output().unwrap();
                assert!(
                    !response.status.success()
                        && response.stdout.is_empty()
                        && String::from_utf8_lossy(&response.stderr)
                            .contains("repository path exceeds")
                );
            }
        }
        let bad = f
            .command(&["public-tree", "site", &p.tip, "script"])
            .output()
            .unwrap();
        assert!(
            !bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("no directory")
        );
        f.reject(&["public-file", "site", &p.tip]);
        f.reject(&["public-file", "site", &p.tip, "src"]);
        f.reject(&["public-tree", "site", &p.tip, "src/link"]);
        let b = next(&f, &p.tip, 5, "advance");
        f.run(&publish(&b, &p.tip));
        f.reject(&["public-tree", "site", &p.tip]);
        f.reject(&["public-file", "site", &p.tip, "script"]);
        let pack = root.join("site/b/snapshot.pack");
        let mut bytes = fs::read(&pack).unwrap();
        let i = bytes.len() - b.tip.len() / 2 - 1;
        *bytes.get_mut(i).unwrap() ^= 1;
        fs::write(&pack, &bytes).unwrap();
        f.reject(&["public-tree", "site", &b.tip]);
        *bytes.get_mut(i).unwrap() ^= 1;
        fs::write(&pack, bytes).unwrap();
        fs::write(root.join("site/b/snapshot.idx"), b"bad").unwrap();
        f.reject(&["public-tree", "site", &b.tip]);
        f.reject(&["public-file", "site", &b.tip, "script"]);
    }
}

#[path = "public/web.rs"]
mod web;
