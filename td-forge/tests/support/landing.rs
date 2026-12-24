use super::*;

impl Fixture {
    fn file(&self, path: &str, body: &str) {
        let file = self.scratch.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, body).unwrap();
        self.git(&["add", "--", path]);
    }

    fn commit(&self, message: &str) -> String {
        self.git(&["commit", "--allow-empty", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn advance_main(&self, base: &str) -> String {
        let target = self.commit("upstream");
        self.git(&["bundle", "create", "up.bundle", MAIN]);
        self.run(&["update-refs", "repo", MAIN, base, "up.bundle"]);
        target
    }
}

#[test]
fn validate_selection_before_database_access() {
    let tip = "a".repeat(40);
    for last in ["bad", &"b".repeat(64)] {
        let r = Command::new(SERVER)
            .env_remove("TD_FORGE_RUN")
            .args([
                "landing-trees",
                "repo",
                TOPIC,
                &format!("2:{tip}"),
                MAIN,
                &tip,
                last,
            ])
            .output()
            .unwrap();
        assert!(!r.status.success() && r.stderr.starts_with(b"usage:"));
    }
}

#[test]
#[ignore = "requires host Git"]
fn prune_empty_directories_and_require_a_linear_unlanded_series() {
    let f = Fixture::new("sha1");
    let start = f.git(&["rev-parse", "HEAD"]);
    f.file("dir/one", "1");
    f.file("dir/two", "2");
    let base = f.advance_main(&start);
    f.git(&["checkout", "-b", "topic"]);
    f.git(&["rm", "dir/one"]);
    let tip = f.submit("one");
    f.git(&["checkout", "main"]);
    f.git(&["rm", "dir/two"]);
    let target = f.advance_main(&base);
    let pin = format!("3:{tip}");
    let preview = f.run(&["landing-trees", "repo", TOPIC, &pin, MAIN, &target, &tip]);
    assert_eq!(
        preview,
        format!(
            "{tip} {}\n",
            f.git(&["rev-parse", &format!("{start}^{{tree}}")])
        )
    );
    let diff = f
        .command(&["landing-diff", "repo", TOPIC, &pin, MAIN, &target, &tip])
        .output()
        .unwrap();
    assert!(diff.status.success());
    assert_eq!(diff.stdout, raw_diff(f.scratch.path(), &target, &start));
    f.git(&["checkout", "topic"]);
    f.git(&["merge", "--no-commit", "--no-ff", "main"]);
    f.file("merge", "resolution");
    f.commit("merge");
    let merged = f.push();
    f.reject(&[
        "landing-trees",
        "repo",
        TOPIC,
        &format!("5:{merged}"),
        MAIN,
        &target,
        &tip,
    ]);
    f.git(&["branch", "-f", "main", &merged]);
    f.git(&["bundle", "create", "integrated.bundle", MAIN]);
    f.run(&["update-refs", "repo", MAIN, &target, "integrated.bundle"]);
    f.reject(&[
        "landing-trees",
        "repo",
        TOPIC,
        &format!("5:{merged}"),
        MAIN,
        &merged,
        &merged,
    ]);
}

#[test]
#[ignore = "requires host Git"]
fn landing_trees_match_git_through_a_prefix() {
    for format in ["sha1", "sha256"] {
        let f = Fixture::new(format);
        let base = f.git(&["rev-parse", "HEAD"]);
        f.git(&["checkout", "-b", "work"]);
        f.file("a/one", "1");
        f.file("a.c", "sibling");
        f.file("same", "same");
        let first = f.commit("first");
        f.file("a/two", "2");
        f.git(&["rm", "a/one"]);
        let second = f.commit("second");
        let tip = f.submit("empty");
        let pin = format!("2:{tip}");
        let args = |against: &str, through: &str| {
            f.run(&["landing-trees", "repo", TOPIC, &pin, MAIN, against, through])
        };
        assert_eq!(
            args(&base, &first),
            format!(
                "{first} {}\n",
                f.git(&["rev-parse", &format!("{first}^{{tree}}")])
            )
        );
        f.git(&["checkout", "main"]);
        f.file("a/other", "target");
        f.file("a.1", "another sibling");
        f.file("same", "same");
        let target = f.advance_main(&base);
        let before = f.run(&["ref-log", "repo"]);
        let mut expected = String::new();
        let mut series = Vec::new();
        let root = f.scratch.path();
        let read = |command: &str, end: &str| {
            let r = f
                .command(&[command, "repo", TOPIC, &pin, MAIN, &target, end])
                .output()
                .unwrap();
            assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
            r.stdout
        };
        for commit in [&first, &second, &tip] {
            f.git(&["cherry-pick", "--empty=keep", commit]);
            expected.push_str(&format!(
                "{commit} {}\n",
                f.git(&["rev-parse", "HEAD^{tree}"])
            ));
            assert_eq!(args(&target, commit), expected);
            series.extend_from_slice(commit.as_bytes());
            series.push(0);
            series.extend(raw_commit(root, "HEAD"));
            assert_eq!(read("landing-diff-series", commit), series);
            assert_eq!(
                read("landing-diff", commit),
                raw_diff(root, &target, "HEAD")
            );
        }
        assert_eq!(f.run(&["ref-log", "repo"]), before);
        for bad in [&base, &target] {
            f.reject(&["landing-trees", "repo", TOPIC, &pin, MAIN, &target, bad]);
        }
        f.reject(&["landing-trees", "repo", TOPIC, &pin, MAIN, &base, &tip]);
        f.reject(&["landing-trees", "repo", TOPIC, &tip, MAIN, &target, &tip]);
        f.reject(&[
            "landing-trees",
            "repo",
            TOPIC,
            &format!("1:{tip}"),
            MAIN,
            &target,
            &tip,
        ]);
        check_full(
            &f.db,
            f.scratch.path(),
            &["landing-trees", "repo", TOPIC, &pin, MAIN, &target, &tip],
        );
        for mode in ["landing-diff", "landing-diff-series"] {
            check_full(
                &f.db,
                root,
                &[mode, "repo", TOPIC, &pin, MAIN, &target, &tip],
            );
            f.reject(&[mode, "repo", TOPIC, &pin, MAIN, &base, &tip]);
        }
        for file in fs::read_dir(root.join("repo")).unwrap() {
            let file = file.unwrap();
            if file
                .file_name()
                .as_encoded_bytes()
                .starts_with(b"verified-")
            {
                fs::remove_file(file.path()).unwrap();
            }
        }
        assert_eq!(read("landing-diff-series", &tip), series);
        assert_eq!(read("landing-diff", &tip), raw_diff(root, &target, "HEAD"));
        f.git(&["checkout", "work"]);
        f.submit("later");
        f.reject(&["landing-trees", "repo", TOPIC, &pin, MAIN, &target, &tip]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn stop_at_the_first_conflict_even_if_later_undone() {
    let f = Fixture::new("sha1");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-b", "work"]);
    let clean = f.commit("empty");
    f.file("d/x\nbad", "one");
    let conflict = f.commit("conflict");
    f.git(&["rm", "d/x\nbad"]);
    let tip = f.submit("undo");
    f.git(&["checkout", "main"]);
    f.file("d/x\nbad", "another");
    let target = f.advance_main(&base);
    let pin = format!("2:{tip}");
    let preview = |through: &str| {
        f.command(&["landing-trees", "repo", TOPIC, &pin, MAIN, &target, through])
            .output()
            .unwrap()
    };
    assert!(preview(&clean).status.success());
    assert_eq!(
        f.run(&["landing-diff", "repo", TOPIC, &pin, MAIN, &target, &clean]),
        ""
    );
    assert_eq!(
        f.run(&[
            "landing-diff-series",
            "repo",
            TOPIC,
            &pin,
            MAIN,
            &target,
            &clean
        ]),
        format!("{clean}\0")
    );
    for mode in ["landing-diff", "landing-diff-series"] {
        f.reject(&[mode, "repo", TOPIC, &pin, MAIN, &target, &tip]);
    }
    for through in [&conflict, &tip] {
        let r = preview(through);
        assert!(!r.status.success() && r.stdout.is_empty());
        let err = String::from_utf8(r.stderr).unwrap();
        assert!(
            err.contains(&conflict) && err.contains("d/x\\nbad"),
            "{err}"
        );
    }
}

/// Two commits of one file onto a main that changed it elsewhere, as Git's
/// own replay leaves them.
#[test]
#[ignore = "requires host Git"]
fn replay_merges_a_file_by_lines_as_git_does() {
    for format in ["sha1", "sha256"] {
        let f = Fixture::new(format);
        let start = f.git(&["rev-parse", "HEAD"]);
        let body = |edits: &[(usize, &str)]| -> String {
            (0..40)
                .map(|i| match edits.iter().find(|e| e.0 == i) {
                    Some((_, text)) => format!("{text}\n"),
                    None => format!("line {i}\n"),
                })
                .collect()
        };
        f.file("d/x", &body(&[]));
        f.file("d/keep", "same");
        let base = f.advance_main(&start);
        f.git(&["checkout", "-b", "work"]);
        f.file("d/x", &body(&[(3, "ours")]));
        let first = f.commit("first");
        f.file("d/x", &body(&[(3, "ours"), (30, "ours too")]));
        let tip = f.submit("second");
        f.git(&["checkout", "main"]);
        f.file("d/x", &body(&[(16, "theirs")]));
        let target = f.advance_main(&base);
        let pin = format!("3:{tip}");
        let mut trees = String::new();
        let mut series = Vec::new();
        for commit in [&first, &tip] {
            f.git(&["cherry-pick", commit]);
            trees += &format!("{commit} {}\n", f.git(&["rev-parse", "HEAD^{tree}"]));
            series.extend_from_slice(commit.as_bytes());
            series.push(0);
            series.extend(raw_commit(f.scratch.path(), "HEAD"));
        }
        let args =
            |c: &'static str| [c, "repo", TOPIC, &pin, MAIN, &target, &tip].map(str::to_owned);
        let read = |c| {
            let args = args(c);
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            f.command(&args).output().unwrap().stdout
        };
        assert_eq!(read("landing-trees"), trees.as_bytes());
        assert_eq!(read("landing-diff-series"), series);
        assert_eq!(
            read("landing-diff"),
            raw_diff(f.scratch.path(), &target, "HEAD")
        );
    }
}

const WHO: &str = "Integrator <i@example.test> 1760000000 +0230";

#[test]
fn validate_committer_before_database_access() {
    let tip = "a".repeat(40);
    for last in ["bad", &"b".repeat(64)] {
        let r = Command::new(SERVER)
            .env_remove("TD_FORGE_RUN")
            .args([
                "landing-bundle",
                "repo",
                TOPIC,
                &format!("2:{tip}"),
                MAIN,
                &tip,
                &tip,
                WHO,
                last,
            ])
            .output()
            .unwrap();
        assert!(!r.status.success() && r.stderr.starts_with(b"usage:"));
    }
    for tail in [&[][..], &["bad"], &[WHO, "extra"]] {
        let r = Command::new(SERVER)
            .env_remove("TD_FORGE_RUN")
            .args([
                "landing-series",
                "repo",
                TOPIC,
                &format!("2:{tip}"),
                MAIN,
                &tip,
                &tip,
            ])
            .args(tail)
            .output()
            .unwrap();
        assert!(!r.status.success() && r.stderr.starts_with(b"usage:"));
    }
}

#[test]
#[ignore = "requires host Git"]
fn fast_forward_preserves_extra_headers_but_rewrite_fails_atomically() {
    let f = Fixture::new("sha1");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-b", "work"]);
    f.file("work", "topic");
    let first = f.commit("first");
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]);
    let raw=format!("tree {tree}\nparent {first}\nauthor {WHO}\ncommitter {WHO}\ngpgsig header\n continuation\n\nsigned\n");
    fs::write(f.scratch.join("commit"), raw).unwrap();
    let oid = f.git(&["hash-object", "-t", "commit", "-w", "commit"]);
    f.git(&["update-ref", "HEAD", &oid]);
    let tip = f.push();
    let pin = format!("2:{tip}");
    let series = |target: &str| {
        f.command(&[
            "landing-series",
            "repo",
            TOPIC,
            &pin,
            MAIN,
            target,
            &tip,
            WHO,
        ])
        .output()
        .unwrap()
    };
    let ff = series(&base);
    assert!(ff.status.success());
    assert_eq!(ff.stdout, git_series(f.scratch.path(), &base, &tip));
    f.git(&["checkout", "main"]);
    let target = f.advance_main(&base);
    let out = series(&target);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8(out.stderr)
        .unwrap()
        .contains(&format!("extra headers on commit {tip}")));
}

fn pick(root: &Path, commit: &str) {
    let out = git_command(root, Path::new(""))
        .env("GIT_COMMITTER_NAME", "Integrator")
        .env("GIT_COMMITTER_EMAIL", "i@example.test")
        .env("GIT_COMMITTER_DATE", "1760000000 +0230")
        .args(["cherry-pick", "--empty=keep", commit])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "requires host Git"]
fn candidate_objects_match_git_including_empty_steps() {
    for format in ["sha1", "sha256"] {
        let f = Fixture::new(format);
        let root = f.scratch.path();
        let base = f.git(&["rev-parse", "HEAD"]);
        f.git(&["checkout", "-b", "work"]);
        f.file("same", "identical");
        let first = f.commit("first\n\nReviewed-by: example");
        f.file("dir/file", "content");
        let tip = f.submit("second\n\nChecks: retained");
        let pin = format!("2:{tip}");
        let candidate = |target: &str, last: &str| {
            let r = f
                .command(&[
                    "landing-series",
                    "repo",
                    TOPIC,
                    &pin,
                    MAIN,
                    target,
                    last,
                    WHO,
                ])
                .output()
                .unwrap();
            assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
            r.stdout
        };
        assert_eq!(candidate(&base, &tip), git_series(root, &base, &tip));
        f.git(&["checkout", "main"]);
        f.file("same", "identical");
        f.file("dir/target", "target");
        let target = f.advance_main(&base);
        let before = f.run(&["ref-log", "repo"]);
        for commit in [&first, &tip] {
            pick(root, commit);
            let output = candidate(&target, commit);
            assert_eq!(output, git_series(root, &target, "HEAD"));
            assert_eq!(candidate(&target, commit), output);
        }
        assert_eq!(f.run(&["ref-log", "repo"]), before);
        for invalid in [
            "bad",
            "U <u> 1 +0000\nheader x",
            "A\rB <u> 1 +0000",
            "U <u> +0000",
        ] {
            f.reject(&[
                "landing-series",
                "repo",
                TOPIC,
                &pin,
                MAIN,
                &target,
                &tip,
                invalid,
            ]);
        }
        check_full(
            &f.db,
            root,
            &[
                "landing-series",
                "repo",
                TOPIC,
                &pin,
                MAIN,
                &target,
                &tip,
                WHO,
            ],
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn fetch_only_the_selected_candidate_onto_a_clean_target() {
    for format in ["sha1", "sha256"] {
        let f = Fixture::new(format);
        let root = f.scratch.path();
        let base = f.git(&["rev-parse", "HEAD"]);
        f.git(&["checkout", "-b", "work"]);
        f.file("dir/long", &"x".repeat(65536));
        f.file("duplicate", &"x".repeat(65536));
        f.file("empty", "");
        let first = f.commit("one");
        f.git(&["rm", "dir/long"]);
        f.file("dir/new", "hello");
        let second = f.commit("two");
        f.file("private", "unselected");
        let tip = f.submit("three");
        let pin = format!("2:{tip}");
        let private = f.git(&["rev-parse", "HEAD:private"]);
        let bundle = |against: &str, expected: &str| {
            f.command(&[
                "landing-bundle",
                "repo",
                TOPIC,
                &pin,
                MAIN,
                against,
                &second,
                WHO,
                expected,
            ])
            .output()
            .unwrap()
        };
        let ff = bundle(&base, &second);
        assert!(
            ff.status.success(),
            "{}",
            String::from_utf8_lossy(&ff.stderr)
        );
        f.git(&["checkout", "main"]);
        f.file("dir/target", "upstream");
        let target = f.advance_main(&base);
        pick(root, &first);
        pick(root, &second);
        let candidate = f.git(&["rev-parse", "HEAD"]);
        let result = bundle(&target, &candidate);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(bundle(&target, &candidate).stdout, result.stdout);
        for invalid in [bundle(&target, &tip), bundle(&base, &second)] {
            assert!(!invalid.status.success() && invalid.stdout.is_empty());
        }
        for (name, prerequisite, expected, bytes) in [
            ("ff", "base.bundle", &second, ff.stdout),
            ("replayed", "up.bundle", &candidate, result.stdout),
        ] {
            let dst = root.join(name);
            f.git(&["init", "--bare", &format!("--object-format={format}"), name]);
            let path = root.join(format!("{name}.bundle"));
            fs::write(&path, bytes).unwrap();
            let path = path.to_str().unwrap();
            f.reject(&["verify-bundle", path]);
            f.reject(&["import-bundle", path, "incomplete"]);
            let verify = ["bundle", "verify", path];
            assert!(!git_output(&dst, &verify, Path::new("")).status.success());
            git(
                &dst,
                &[
                    "fetch",
                    "--no-auto-maintenance",
                    root.join(prerequisite).to_str().unwrap(),
                    "refs/heads/main:refs/heads/main",
                ],
            );
            git(&dst, &verify);
            git(
                &dst,
                &[
                    "fetch",
                    "--no-auto-maintenance",
                    path,
                    "refs/heads/candidate:refs/heads/candidate",
                ],
            );
            assert_eq!(
                git(&dst, &["rev-parse", "refs/heads/candidate"]).trim(),
                expected
            );
            assert!(git(&dst, &["fsck", "--full", "--strict", "--unreachable"]).is_empty());
            for unwanted in [&private, &tip] {
                assert!(
                    !git_output(&dst, &["cat-file", "-e", unwanted], Path::new(""))
                        .status
                        .success()
                );
            }
            if name == "replayed" {
                for unwanted in [&first, &second] {
                    assert!(
                        !git_output(&dst, &["cat-file", "-e", unwanted], Path::new(""))
                            .status
                            .success()
                    );
                }
            }
        }
        check_full(
            &f.db,
            root,
            &[
                "landing-bundle",
                "repo",
                TOPIC,
                &pin,
                MAIN,
                &target,
                &second,
                WHO,
                &candidate,
            ],
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn fast_forward_bundle_reuses_the_verified_fetch_pack() {
    for format in ["sha1", "sha256"] {
        let f = Fixture::new(format);
        let root = f.scratch.path();
        let base = f.git(&["rev-parse", "HEAD"]);
        f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
        f.git(&["checkout", "-b", "work"]);
        let mut body = "abcdefghij\n".repeat(4096);
        f.file("data", &body);
        let first = f.submit("first");
        let bundle = |pin: &str, through: &str, expected: &str| {
            f.command(&[
                "landing-bundle",
                "repo",
                TOPIC,
                pin,
                MAIN,
                &base,
                through,
                WHO,
                expected,
            ])
            .output()
            .unwrap()
        };
        let verify = |tip: &str, rev: u32| {
            let pin = format!("{rev}:{tip}");
            let r = bundle(&pin, tip, tip);
            assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
            let suffix = fetch_since(hold_fetch(&f.db, root, TOPIC), tip, &base);
            let header = format!(
                "# v3 git bundle\n@object-format={format}\n-{base} target\n{tip} refs/heads/candidate\n\n"
            );
            assert_eq!(r.stdout.len(), header.len() + suffix.len());
            assert_eq!(
                r.stdout.strip_prefix(header.as_bytes()),
                Some(suffix.as_slice())
            );
            suffix
        };
        let initial = verify(&first, 3);
        f.git(&["branch", "start", &first]);
        f.git(&["bundle", "create", "start.bundle", "refs/heads/start"]);
        let other = "refs/heads/earlier";
        f.run(&["fork-ref", "repo", TOPIC, &first, other]);
        body.push_str("changed\n");
        f.file("data", &body);
        let tip = f.submit("second");
        verify(&tip, 5);
        let pin = format!("5:{tip}");
        let since_first = || {
            f.command(&[
                "landing-bundle",
                "repo",
                TOPIC,
                &pin,
                other,
                &first,
                &tip,
                WHO,
                &tip,
            ])
            .output()
            .unwrap()
        };
        let newer = since_first();
        assert!(newer.status.success());
        let suffix = fetch_since(hold_fetch(&f.db, root, TOPIC), &tip, &first);
        assert!(newer.stdout.ends_with(&suffix));
        check_full(
            &f.db,
            root,
            &[
                "landing-bundle",
                "repo",
                TOPIC,
                &pin,
                MAIN,
                &base,
                &tip,
                WHO,
                &tip,
            ],
        );
        let partial = bundle(&pin, &first, &first);
        assert!(partial.status.success());
        let bad = bundle(&pin, &tip, &first);
        assert!(!bad.status.success() && bad.stdout.is_empty());
        let path = root.join("candidate.bundle");
        for (name, seed, branch, bytes) in [
            (
                "worker",
                "base.bundle",
                MAIN,
                bundle(&pin, &tip, &tip).stdout,
            ),
            ("later", "start.bundle", "refs/heads/start", newer.stdout),
        ] {
            fs::write(&path, bytes).unwrap();
            let worker = root.join(name);
            f.git(&["init", "--bare", &format!("--object-format={format}"), name]);
            let fetch = |path: &Path, reference: &str| {
                git(
                    &worker,
                    &[
                        "fetch",
                        "--no-auto-maintenance",
                        path.to_str().unwrap(),
                        &format!("{reference}:{reference}"),
                    ],
                )
            };
            fetch(&root.join(seed), branch);
            git(&worker, &["bundle", "verify", path.to_str().unwrap()]);
            fetch(&path, "refs/heads/candidate");
            assert_eq!(
                git(&worker, &["rev-parse", "refs/heads/candidate"]).trim(),
                tip
            );
            git(&worker, &["fsck", "--full", "--strict"]);
        }
        // Damage a blob without changing the header, trailer or
        // commit records read by the indexed base walk.
        for (original, only) in [(initial, false), (suffix, true)] {
            let file = packs(root)
                .into_iter()
                .find(|p| fs::read(p).unwrap() == original)
                .unwrap();
            let mut corrupt = original.clone();
            let end = corrupt.len() - tip.len() / 2 - 1;
            *corrupt.get_mut(end).unwrap() ^= 1;
            fs::write(&file, corrupt).unwrap();
            let r = if only {
                since_first()
            } else {
                bundle(&pin, &tip, &tip)
            };
            assert!(!r.status.success() && r.stdout.is_empty());
            fs::write(file, original).unwrap();
        }
        f.git(&["checkout", "-b", "side", &first]);
        f.file("side", "other change");
        f.commit("side");
        f.git(&["checkout", "work"]);
        f.git(&["merge", "--no-ff", "-m", "merge", "side"]);
        let merge = f.push();
        let r = bundle(&format!("6:{merge}"), &merge, &merge);
        assert!(!r.status.success() && r.stdout.is_empty());
        assert!(String::from_utf8(r.stderr)
            .unwrap()
            .contains("expected a linear commit series"));
    }
}
