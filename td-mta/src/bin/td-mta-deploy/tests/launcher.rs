#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;
use td_fs::TempDir;

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

#[test]
fn accepts_only_exact_release_and_origin_fields() {
    let rev = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(advertised(&format!("{rev}\trefs/heads/main")).unwrap(), rev);
    assert!(advertised(&format!("{rev} refs/heads/main extra")).is_err());
    assert_eq!(live_path(&format!("{RELEASES}{rev}/td-mta")).unwrap(), rev);
    assert!(live_path(&format!("{RELEASES}{rev}/another")).is_err());
    assert!(words(&td_alloc::Alloc::new(0), &["x"]).is_err());
    assert_eq!(
        words(&td_alloc::Alloc::new(usize::MAX), &["hello world", "a'b"]).unwrap(),
        "'hello world' 'a'\\''b'"
    );
    let unknown = ["--skip".into()];
    {
        let error = parse(&td_alloc::Alloc::new(0), &unknown).err().unwrap();
        assert!(crate::common::allocation_error(&*error));
        let error = parse(&UNLIMITED, &unknown).err().unwrap();
        assert!(error.to_string().contains("unknown option --skip"));
    }
    assert!(parse(&UNLIMITED, &["--s".into()]).is_err());
    assert!(parse(&UNLIMITED, &["--skip-tests".into()]).unwrap().skip);
    assert!(parse(&UNLIMITED, &["--window-seconds".into(), "0".into()]).is_err());

    let defaults = parse(&UNLIMITED, &[]).unwrap();
    assert_eq!((defaults.account, defaults.config), (None, None));
    let args = [
        "--jmap-account".into(),
        "alice".into(),
        "--config".into(),
        "/home/alice/target.json".into(),
    ];
    let chosen = parse(&UNLIMITED, &args).unwrap();
    assert_eq!(chosen.account, Some("alice"));
    assert_eq!(chosen.config, Some("/home/alice/target.json"));
    assert!(parse(&UNLIMITED, &["--config".into()]).is_err());
}
fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn fixture_local<'a>(host: &'a Host, root: &Path) -> Local<'a> {
    Local {
        host,
        root: root.into(),
        destination: "alice@192.0.2.10".into(),
        key: PathBuf::new(),
        ssh_options: Vec::new(),
    }
}
fn commit(root: &Path, subject: &str) -> String {
    git(root, &["commit", "--allow-empty", "-qm", subject]);
    git(root, &["rev-parse", "HEAD"])
}
#[test]
fn forward_and_maintenance_select_their_release_and_both_require_live_ancestry() {
    let tmp = TempDir::new("mta-deploy-select").unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    let before = commit(root, "before");
    let live = commit(root, "live");
    let tip = commit(root, "tip");
    git(root, &["checkout", "-qb", "side", &before]);
    let side = commit(root, "side");
    let build = |limit| Host::new(td_alloc::Alloc::new(limit));
    let host = build(0);
    let local = fixture_local(&host, root);
    {
        assert_eq!(local.select(&tip, &live, true).unwrap(), tip);
        assert_eq!(local.select(&tip, &live, false).unwrap(), live);
        for forward in [false, true] {
            assert!(crate::common::allocation_error(
                &*local.select(&side, &live, forward).unwrap_err()
            ));
            let host = build(1);
            assert_eq!(
                fixture_local(&host, root)
                    .select(&side, &live, forward)
                    .unwrap_err()
                    .to_string(),
                "live release is not an ancestor of advertised main"
            );
        }
    };
    let command = local.git();
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        assert!(command
            .get_envs()
            .any(|(key, value)| key == name && value.is_none()));
    }
    let scratch = TempDir::new_in(root, "qualification").unwrap();
    let worktrees = || git(root, &["worktree", "list", "--porcelain"]);
    let initial = worktrees();
    let hooks = root.join("hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(&hook, "#!/bin/sh\ntouch hook-modified-source\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
    git(root, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
    {
        let error = local
            .with_mail_source(scratch.path(), &tip, |_| Err("unexpected checkout".into()))
            .unwrap_err();
        assert!(crate::common::allocation_error(&*error));
    }
    assert_eq!(worktrees(), initial);
    let host = build(1);
    let local = fixture_local(&host, root);
    let error = local
        .with_mail_source(scratch.path(), &tip, |candidate| {
            assert_eq!(git(candidate, &["rev-parse", "HEAD"]), tip);
            assert!(candidate.join(".git").is_file());
            assert!(!candidate.join("hook-modified-source").exists());
            fs::write(candidate.join("build-output"), "owned fixture").unwrap();
            Err("qualifying mail failed".into())
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "qualifying mail failed");
    assert_eq!(worktrees(), initial);
    let host = build(1);
    let error = fixture_local(&host, root)
        .with_mail_source(scratch.path(), &tip, |_| {
            host.deadline(Some(std::time::Instant::now()));
            Err(td_alloc::Error.into())
        })
        .unwrap_err();
    assert!(crate::common::allocation_error(&*error));
    assert_eq!(worktrees(), initial);
    // Even if the qualification removed the checkout, keep its original failure.
    let host = build(1);
    let error = fixture_local(&host, root)
        .with_mail_source(scratch.path(), &tip, |candidate| {
            git(
                root,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    "--",
                    candidate.to_str().unwrap(),
                ],
            );
            Err("original qualification failure".into())
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "original qualification failure");
    assert_eq!(worktrees(), initial);
    assert_eq!(git(root, &["rev-parse", "HEAD"]), side);
}

#[test]
fn mail_verdict_requires_all_checks_and_binds_release_and_controller() {
    let tmp = TempDir::new("mta-deploy-mail-checks").unwrap();
    let cache = tmp.path();
    let scratch = TempDir::new_in(cache, "scratch").unwrap();
    let run = |revision: &str, controller: &str, ok: bool| {
        checks::verified(
            &UNLIMITED,
            cache,
            scratch.path(),
            revision,
            controller,
            || require(ok, "mail test failed"),
        )
    };
    fs::create_dir(cache.join("verdicts")).unwrap();
    fs::write(cache.join("verdicts/a"), "pass 0 1 2\n").unwrap();
    assert!(run("a", "x", false).is_err());
    let calls = std::cell::Cell::new(0);
    let verified = |admission: &td_alloc::Alloc| {
        checks::verified(admission, cache, scratch.path(), "a", "x", || {
            calls.set(calls.get() + 1);
            Ok(())
        })
    };
    let pass = crate::tests::admitted(|admission| {
        verified(admission).inspect_err(|_| {
            assert_eq!(calls.get(), 0);
            assert!(!cache.join("mail-release-passes").exists());
        })
    });
    assert_eq!(calls.get(), 1);
    assert_eq!(crate::tests::admitted(verified), pass);
    assert_eq!(calls.get(), 1);
    assert_eq!(pass, "mail-postgres pass a controller x");
    assert_eq!(run("a", "x", false).unwrap(), pass);
    assert!(run("b", "x", false).is_err());
    assert!(run("a", "y", false).is_err());
    fs::write(cache.join("mail-release-passes/a"), "partial").unwrap();
    assert!(run("a", "x", false).is_err());
    let record = cache.join("mail-release-passes/a");
    fs::write(&record, [b'x'; 256]).unwrap();
    assert_eq!(run("a", "x", true).unwrap(), pass);
    fs::write(&record, [b'x'; 257]).unwrap();
    assert!(run("a", "x", true).is_err());
    assert_eq!(fs::read(&record).unwrap(), [b'x'; 257]);
}

#[test]
fn fetches_only_advertised_main_and_requires_an_already_submitted_controller() {
    let tmp = TempDir::new("mta-deploy-origin").unwrap();
    let root = tmp.path();
    let origin = root.join("origin");
    fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    let live = commit(&origin, "live");
    git(
        root,
        &["clone", "-q", "--no-local", "--", "origin", "client"],
    );
    let client = root.join("client");
    let tip = commit(&origin, "tip");
    let origin_revisions = || {
        (|| {
            for limit in 0..32 {
                let host = Host::new(td_alloc::Alloc::new(limit));
                let result = fixture_local(&host, &client).origin_revisions();
                if !result
                    .as_ref()
                    .is_err_and(|e| crate::common::allocation_error(&**e))
                {
                    return result;
                }
            }
            Err("origin revisions did not finish".into())
        })()
    };
    assert_eq!(origin_revisions().unwrap(), (tip.clone(), live));
    // A fetch by object ID leaves the local origin/main tracking ref unchanged.
    // The exact fetched object still qualifies through main ancestry.
    git(&client, &["checkout", "--detach", "-q", &tip]);
    assert_eq!(origin_revisions().unwrap(), (tip.clone(), tip.clone()));
    git(&client, &["checkout", "-qb", "controller"]);
    let submitted = commit(&client, "controller");
    assert_eq!(
        origin_revisions().unwrap_err().to_string(),
        "controller revision has not been submitted"
    );
    git(&client, &["push", "-q", "-u", "origin", "controller"]);
    assert_eq!(origin_revisions().unwrap(), (tip, submitted));
}

#[test]
fn retiring_rollback_material_needs_irreversible_and_runs_alone() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let retire = args(&["--retire-rollback", "--irreversible"]);
    let opts = parse(&UNLIMITED, &retire).unwrap();
    assert!(opts.retire && opts.irreversible && !opts.binaries);
    assert!(!opts.all);
    let early = args(&["--retire-rollback", "--irreversible", "--all"]);
    let opts = parse(&UNLIMITED, &early).unwrap();
    assert!(opts.retire && opts.irreversible && opts.all);
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let deploy = args(&["--irreversible", "--schema-target", "7", "--revision", rev]);
    let opts = parse(&UNLIMITED, &deploy).unwrap();
    assert!(opts.irreversible && opts.schema_target == Some(7) && opts.revision == Some(rev));
    let upper = rev.to_ascii_uppercase();
    for refused in [
        // A deployment authorises one named migration, retirement none.
        args(&["--irreversible"]),
        args(&["--schema-target", "7"]),
        args(&["--irreversible", "--schema-target", "7"]),
        args(&["--schema-target", "7", "--revision", rev]),
        args(&[
            "--irreversible",
            "--schema-target",
            "seven",
            "--revision",
            rev,
        ]),
        args(&["--irreversible", "--schema-target", "+7", "--revision", rev]),
        args(&[
            "--irreversible",
            "--schema-target",
            "7",
            "--revision",
            &upper,
        ]),
        args(&[
            "--irreversible",
            "--schema-target",
            "7",
            "--revision",
            "abc",
        ]),
        args(&["--irreversible", "--schema-target"]),
        args(&["--irreversible", "--revision", rev]),
        args(&[
            "--retire-rollback",
            "--irreversible",
            "--schema-target",
            "7",
        ]),
        args(&["--retire-rollback", "--irreversible", "--revision", rev]),
        args(&["--retire-rollback"]),
        args(&["--retire-rollback", "--irreversible", "--skip-tests"]),
        args(&[
            "--retire-rollback",
            "--irreversible",
            "--window-seconds",
            "60",
        ]),
        args(&["--retire-rollback", "--irreversible", "--postgres-binaries"]),
        args(&["--postgres-binaries", "--irreversible"]),
        // Early retirement is a retirement, irreversible like the rest.
        args(&["--all"]),
        args(&["--retire-rollback", "--all"]),
        args(&["--irreversible", "--all"]),
        args(&[
            "--irreversible",
            "--all",
            "--schema-target",
            "7",
            "--revision",
            rev,
        ]),
        args(&["--postgres-binaries", "--all"]),
        args(&["--recover", "--all"]),
    ] {
        assert!(parse(&UNLIMITED, &refused).is_err(), "{refused:?}");
    }
}

#[test]
fn recovery_runs_alone() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let alone = args(&["--recover"]);
    let opts = parse(&UNLIMITED, &alone).unwrap();
    assert!(opts.recover && !opts.retire && !opts.irreversible);
    for other in [
        "--skip-tests",
        "--postgres-binaries",
        "--retire-rollback",
        "--irreversible",
    ] {
        assert!(
            parse(&UNLIMITED, &args(&["--recover", other])).is_err(),
            "{other}"
        );
    }
    assert!(parse(&UNLIMITED, &args(&["--recover", "--window-seconds", "60"])).is_err());
}

#[test]
fn a_rollback_is_its_own_binary_only_activation() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let alone = args(&["--rollback", "--window-seconds", "120"]);
    let opts = parse(&UNLIMITED, &alone).unwrap();
    assert!(opts.rollback && opts.budget == 120 && !opts.irreversible);
    for other in [
        "--skip-tests",
        "--postgres-binaries",
        "--retire-rollback",
        "--recover",
        "--irreversible",
    ] {
        assert!(
            parse(&UNLIMITED, &args(&["--rollback", other])).is_err(),
            "{other}"
        );
    }
}

#[test]
fn the_binary_switch_takes_no_attestation() {
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let only = args(&["--postgres-binaries"]);
    let opts = parse(&UNLIMITED, &only).unwrap();
    assert!(opts.binaries && !opts.to_debian);
    let back = args(&["--postgres-binaries", "--to-debian"]);
    let back = parse(&UNLIMITED, &back).unwrap();
    assert!(back.binaries && back.to_debian);
    for refused in [
        args(&["--to-debian"]),
        args(&["--postgres-binaries", "--to-debian", "--irreversible"]),
        args(&["--postgres-binaries", "--postgres-minor-reviewed", "17.6"]),
        args(&["--postgres-binaries", "--skip-tests"]),
    ] {
        assert!(parse(&UNLIMITED, &refused).is_err(), "{refused:?}");
    }
}

const PG: &str = "31f6m76fp7k1scqd064a892wz5d4aqcq-postgresql-x86-64-17.12";
const GLIBC: &str = "dgkqaph4a8q8hk5b5qg4prcp0q5q17x0-glibc-x86-64-2.41";

#[test]
fn build_run_reports_one_path_per_output() {
    let report = format!(
        "TD_RECIPE_RUN_WORK /w\nTD_RECIPE_RUN_OUT postgresql-x86-64 /s/tdstore/{PG}\n\
         TD_RECIPE_RUN_OUT glibc-x86-64 /s/tdstore/{GLIBC}\n"
    );
    let paths = closure::run_outputs(&report).unwrap();
    assert_eq!(
        paths,
        [
            PathBuf::from(format!("/s/tdstore/{PG}")),
            PathBuf::from(format!("/s/tdstore/{GLIBC}"))
        ]
    );
    for refused in [
        report.replace("glibc-x86-64 /", "zlib-x86-64 /"),
        report.replacen("TD_RECIPE_RUN_OUT glibc-x86-64", "x", 1),
        format!("{report}TD_RECIPE_RUN_OUT glibc-x86-64 /s/tdstore/{GLIBC}\n"),
        report.replace(&format!("/s/tdstore/{PG}"), &format!("s/tdstore/{PG}")),
        report.replace(PG, GLIBC),
    ] {
        assert!(closure::run_outputs(&refused).is_err(), "{refused}");
    }
}

#[test]
fn loaded_references_must_stay_inside_the_closure() {
    let interp =
        format!("/td/store/{GLIBC}/stage/td/store/glibc-2.41-x86_64/lib/ld-linux-x86-64.so.2");
    let report = format!(
        "ELF Header:\n  Type:                              DYN (Position-Independent Executable file)\n\
         Program Headers:\n      [Requesting program interpreter: {interp}]\n\
         Dynamic section at offset 0x1 contains 30 entries:\n\
         \x200x0000000000000001 (NEEDED)             Shared library: [libpq.so.5]\n\
         \x200x000000000000001d (RUNPATH)            Library runpath: [/td/store/{GLIBC}/stage/td/store/glibc-2.41-x86_64/lib:/td/store/{PG}/lib]\n"
    );
    let elf = closure::parse(&UNLIMITED, &report).unwrap();
    assert!(elf.loadable);
    assert_eq!(elf.needed, ["libpq.so.5"]);
    let found: Vec<&str> = elf.references().copied().collect();
    let lib = format!("/td/store/{PG}/lib");
    assert_eq!(found.len(), 3);
    assert_eq!(found[0], interp);
    assert_eq!(found[2], lib);
    assert_eq!(elf.run_paths(), &found[1..]);
    let names = [PG, GLIBC];
    assert!(found.iter().all(|r| closure::in_closure(r, &names)));
    assert!(closure::parse(
        &UNLIMITED,
        &report.replace("[libpq.so.5]", "[/usr/lib/libpq.so.5]")
    )
    .is_err());
    let rpath = report.replace(
        "(RUNPATH)            Library runpath",
        "(RPATH) Library rpath",
    );
    let elf = {
        assert!(closure::parse(&td_alloc::Alloc::new(0), &rpath).is_err());
        closure::parse(&td_alloc::Alloc::new(8), &rpath)
    }
    .unwrap();
    assert_eq!(elf.references().copied().collect::<Vec<_>>(), found);
    assert_eq!(elf.run_paths(), &found[1..]);
    assert!(
        !closure::parse(&UNLIMITED, &report.replace("DYN (", "REL ("))
            .unwrap()
            .loadable
    );
    for allowed in ["$ORIGIN", "$ORIGIN/lib", "${ORIGIN}/gconv"] {
        assert!(closure::in_closure(allowed, &names), "{allowed}");
    }
    for refused in [
        "/lib64/ld-linux-x86-64.so.2".to_owned(),
        "/opt/td-mta/postgresql/usr/lib/x86_64-linux-gnu".to_owned(),
        format!("/td/store/{PG}-other/lib"),
        format!("/td/store/{PG}/../evil/lib"),
        "/td/store/zzz-zlib-x86-64-1.4/lib".to_owned(),
        "$ORIGIN/../../evil".to_owned(),
        "$ORIGINAL".to_owned(),
        "lib".to_owned(),
        String::new(),
    ] {
        assert!(!closure::in_closure(&refused, &names), "{refused}");
    }
}

// A `readelf -h -l -d -W` report as the launcher reads one.
fn readelf(
    kind: &str,
    interp: Option<&str>,
    soname: Option<&str>,
    needed: &[&str],
    runpath: &[&str],
) -> String {
    let mut out = format!("ELF Header:\n  Type:                              {kind} (x)\n");
    if let Some(interp) = interp {
        out.push_str(&format!(
            "      [Requesting program interpreter: {interp}]\n"
        ));
    }
    for name in needed {
        out.push_str(&format!(
            " 0x1 (NEEDED)             Shared library: [{name}]\n"
        ));
    }
    if let Some(soname) = soname {
        out.push_str(&format!(
            " 0xe (SONAME)             Library soname: [{soname}]\n"
        ));
    }
    if !runpath.is_empty() {
        out.push_str(&format!(
            " 0x1d (RUNPATH)            Library runpath: [{}]\n",
            runpath.join(":")
        ));
    }
    out
}

#[test]
fn every_library_the_postgresql_output_loads_resolves_inside_the_closure() {
    let g = format!("/td/store/{GLIBC}/stage/td/store/glibc-2.41-x86_64/lib");
    let p = format!("/td/store/{PG}/lib");
    let loader = format!("{g}/ld-linux-x86-64.so.2");
    let both = [g.as_str(), p.as_str()];
    let files = |server_needs: &[&str], module_path: &[&str]| {
        vec![
            (
                format!("/td/store/{PG}/bin/postgres"),
                readelf("DYN", Some(&loader), None, server_needs, &both),
            ),
            (
                format!("{p}/libpq.so.5.17"),
                readelf(
                    "DYN",
                    None,
                    Some("libpq.so.5"),
                    &["libm.so.6", "libc.so.6"],
                    &both,
                ),
            ),
            (
                format!("{p}/pg_trgm.so"),
                readelf("DYN", None, None, &["libc.so.6"], module_path),
            ),
            (
                format!("{p}/utf8_and_big5.so"),
                readelf("DYN", None, None, &[], &[&g]),
            ),
            (
                loader.clone(),
                readelf("DYN", None, Some("ld-linux-x86-64.so.2"), &[], &[]),
            ),
            (
                format!("{g}/libc.so.6"),
                readelf(
                    "DYN",
                    Some(&loader),
                    Some("libc.so.6"),
                    &["ld-linux-x86-64.so.2"],
                    &[],
                ),
            ),
            (
                format!("{g}/libm.so.6"),
                readelf(
                    "DYN",
                    None,
                    Some("libm.so.6"),
                    &["libc.so.6", "ld-linux-x86-64.so.2"],
                    &[],
                ),
            ),
            (
                format!("{g}/libresolv.so.2"),
                readelf("DYN", None, Some("libresolv.so.2"), &["libc.so.6"], &[]),
            ),
            (
                format!("{g}/gconv/ISO-2022-KR.so"),
                readelf("DYN", None, None, &["libKSC.so", "libc.so.6"], &["$ORIGIN"]),
            ),
            (
                format!("{g}/gconv/libKSC.so"),
                readelf("DYN", None, Some("libKSC.so"), &["libc.so.6"], &[]),
            ),
            // Never loaded by the PostgreSQL output: not a root.
            (
                format!("/td/store/{GLIBC}/stage/td/store/glibc-2.41-x86_64/bin/zdump"),
                readelf("DYN", Some(&loader), None, &["libc.so.6"], &[]),
            ),
            (format!("{p}/libpq.a"), readelf("REL", None, None, &[], &[])),
        ]
    };
    // The loader opens a candidate if a file is there; libpq.so.5 is a link.
    let find = |candidate: &str, output: &mut String| -> R<bool> {
        let target = if candidate == format!("{p}/libpq.so.5") {
            format!("{p}/libpq.so.5.17")
        } else {
            candidate.to_owned()
        };
        let present = files(&[], &[]).iter().any(|(path, _)| *path == target)
            || target == format!("{p}/README");
        if present {
            *output = target;
        }
        Ok(present)
    };
    let check_in = |admission: &td_alloc::Alloc, files: &[(String, String)]| -> R<()> {
        let mut objects = Vec::new();
        for (path, report) in files {
            objects.push((path.as_str(), closure::parse(admission, report)?));
        }
        closure::check_loading(admission, &objects, PG, &mut { find })
    };
    let good = files(&["libpq.so.5", "libm.so.6", "libc.so.6"], &[&g]);
    let finite = |files: &[(String, String)]| -> R<()> {
        (|| {
            for limit in 0..256 {
                match check_in(&td_alloc::Alloc::new(limit), files) {
                    Err(error)
                        if error.is::<td_alloc::Error>()
                            || error.downcast_ref::<td_alloc::FormatError>()
                                == Some(&td_alloc::FormatError::Allocation) =>
                    {
                        continue
                    }
                    result => {
                        assert!(limit > 0);
                        return result;
                    }
                }
            }
            Err("closure check never admitted".into())
        })()
    };
    finite(&good).unwrap();

    let refused = |files: Vec<(String, String)>, why: &str| {
        let err = finite(&files).unwrap_err().to_string();
        assert!(err.contains(why), "{err}");
    };
    // A module without a run path to td glibc would reach the host's libc.
    refused(
        files(&["libpq.so.5", "libc.so.6"], &[]),
        "pg_trgm.so needs libc.so.6",
    );
    // td glibc's objects carry no run path: libresolv only resolves if the
    // root's own run path provides it before something needs it.
    refused(
        files(&["libpq.so.5", "libc.so.6", "libfoo.so.1"], &[&g]),
        "postgres needs libfoo.so.1",
    );
    let mut needs_resolv = good.clone();
    needs_resolv[6].1 = readelf(
        "DYN",
        None,
        Some("libm.so.6"),
        &["libc.so.6", "libresolv.so.2"],
        &[],
    );
    refused(needs_resolv, "libm.so.6 needs libresolv.so.2");
    // An object the run path names that is not an ELF object of the closure.
    let mut readme = good.clone();
    readme[3].1 = readelf("DYN", None, None, &["README"], &[&p]);
    refused(readme, "README is not an ELF object");
    // $ORIGIN resolves next to the object, and a name loaded already
    // satisfies a later NEEDED without a run path.
    let mut gconv = good.clone();
    gconv[3].1 = readelf(
        "DYN",
        None,
        None,
        &["libc.so.6", "ISO-2022-KR.so"],
        &[&g, &format!("{g}/gconv")],
    );
    finite(&gconv).unwrap();
    gconv[8].1 = readelf("DYN", None, None, &["libKSC.so", "libc.so.6"], &[]);
    refused(gconv, "ISO-2022-KR.so needs libKSC.so");
    // Nothing in the PostgreSQL output is loadable.
    let none: Vec<(String, String)> = good
        .into_iter()
        .filter(|(path, _)| !path.starts_with(&format!("/td/store/{PG}/")))
        .collect();
    refused(none, "loads nothing");
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

const TARGET_ARGS: &[&str] = &[
    "--host",
    "192.0.2.10",
    "--host-name",
    "mx1",
    "--account",
    "alice",
    "--identity",
    "~/.ssh/deploy",
    "--jmap-account",
    "alice",
    "--jmap-url",
    "https://mx.example.org/.well-known/jmap",
];

#[test]
fn the_file_commands_take_each_field_once_by_flag() {
    let args = strings(TARGET_ARGS);
    let v = crate::tests::admitted(|admission| {
        files::values(admission, &args, crate::target::TARGET_FLAGS, "all")
    });
    assert_eq!((v.config, v.replace), (None, false));
    assert_eq!(v.fields.len(), 6);
    assert!(v.fields.contains(&("identity", "~/.ssh/deploy")));
    let mut more = args.clone();
    more.extend(strings(&["--replace", "--config", "/tmp/t.json"]));
    let v = files::values(&UNLIMITED, &more, crate::target::TARGET_FLAGS, "all").unwrap();
    assert_eq!((v.config, v.replace), (Some("/tmp/t.json"), true));
    for refused in [
        strings(&TARGET_ARGS[2..]),
        strings(&[TARGET_ARGS, &["--host", "192.0.2.11"]].concat()),
        strings(&[TARGET_ARGS, &["--replace", "--replace"]].concat()),
        strings(&[TARGET_ARGS, &["--config"]].concat()),
        strings(&[TARGET_ARGS, &["--port", "22"]].concat()),
        strings(&TARGET_ARGS[..TARGET_ARGS.len() - 1]),
        // An option is never taken for the value before it.
        strings(&[&TARGET_ARGS[..TARGET_ARGS.len() - 1], &["--replace"]].concat()),
        strings(&[TARGET_ARGS, &["--config", "--replace"]].concat()),
    ] {
        assert!(
            files::values(&UNLIMITED, &refused, crate::target::TARGET_FLAGS, "all").is_err(),
            "{refused:?}"
        );
    }
    let host = strings(&[
        "--build-account",
        "alice",
        "--build-home",
        "/home/alice",
        "--public-name",
        "mx.example.org",
    ]);
    let v = files::values(&UNLIMITED, &host, crate::target::HOST_FLAGS, "all").unwrap();
    assert_eq!(v.fields.len(), 3);
    // host_name comes from target.json, never from a flag.
    let named = [&host[..], &strings(&["--host-name", "mx1"])].concat();
    assert!(files::values(&UNLIMITED, &named, crate::target::HOST_FLAGS, "all").is_err());
}

#[test]
fn write_target_creates_keeps_and_replaces_only_on_request() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let scratch = TempDir::new("deploy-write-target").unwrap();
    let home = scratch.path().join("home");
    let args = strings(TARGET_ARGS);
    let v = crate::tests::admitted(|admission| {
        files::values(admission, &args, crate::target::TARGET_FLAGS, "all")
    });
    let (text, target) = Target::render(&UNLIMITED, &v.fields, &home).unwrap();
    let path = crate::target::target_path(&UNLIMITED, None, &home, None).unwrap();
    assert_eq!(path, home.join(".config/td-mta-deploy/target.json"));
    // The default directory is created private; an explicit file's is not.
    let explicit = scratch.path().join("absent/target.json");
    assert!(
        files::store_target(&UNLIMITED, &explicit, &text, &target, &home, false, false).is_err()
    );
    assert!(files::store_target(
        &td_alloc::Alloc::new(0),
        &path,
        &text,
        &target,
        &home,
        false,
        true
    )
    .is_err());
    assert!(!home.exists());
    assert_eq!(
        files::store_target(
            &td_alloc::Alloc::new(1),
            &path,
            &text,
            &target,
            &home,
            false,
            true
        )
        .unwrap(),
        "target-written"
    );
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
    assert_eq!(
        fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o7777,
        0o700
    );
    assert_eq!(
        crate::tests::admitted(|admission| Target::load(admission, &path, &home)),
        target
    );
    assert_eq!(
        crate::tests::admitted(|admission| files::store_target(
            admission, &path, &text, &target, &home, false, true
        )),
        "target-unchanged"
    );
    let other = args
        .iter()
        .map(|a| a.replace("192.0.2.10", "192.0.2.20"))
        .collect::<Vec<_>>();
    let w = files::values(&UNLIMITED, &other, crate::target::TARGET_FLAGS, "all").unwrap();
    let (new_text, new_target) = Target::render(&UNLIMITED, &w.fields, &home).unwrap();
    let refused = files::store_target(
        &UNLIMITED,
        &path,
        &new_text,
        &new_target,
        &home,
        false,
        true,
    );
    assert!(refused.unwrap_err().to_string().contains("--replace"));
    assert_eq!(Target::load(&UNLIMITED, &path, &home).unwrap(), target);
    assert_eq!(
        crate::tests::admitted(|admission| files::store_target(
            admission,
            &path,
            &new_text,
            &new_target,
            &home,
            true,
            true
        )),
        "target-replaced"
    );
    assert_eq!(Target::load(&UNLIMITED, &path, &home).unwrap(), new_target);
    // No staging file is left beside it.
    let names: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["target.json"]);
    // The same values in a file others can read are rewritten private.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        crate::tests::admitted(|admission| files::store_target(
            admission,
            &path,
            &new_text,
            &new_target,
            &home,
            false,
            true
        )),
        "target-repaired"
    );
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
    // An unreadable or invalid file is replaced only on request too.
    fs::write(&path, "{}").unwrap();
    let refused = files::store_target(&UNLIMITED, &path, &text, &target, &home, false, true);
    assert_eq!(refused.unwrap_err().to_string(), files::DIFFERS);
    assert_eq!(fs::read(&path).unwrap(), b"{}");
    // A bare relative --config names a file in the working directory.
    assert_eq!(
        crate::target::target_path(&UNLIMITED, Some(Path::new("t.json")), &home, None).unwrap(),
        Path::new("t.json")
    );
    // The key must be a private regular file.
    let key = scratch.path().join("key");
    assert!(files::private_key(&UNLIMITED, &key).is_err());
    fs::write(&key, "k").unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(files::private_key(&UNLIMITED, &key).is_err());
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    files::private_key(&UNLIMITED, &key).unwrap();
    assert!(files::private_key(&UNLIMITED, scratch.path()).is_err());
}

#[test]
fn host_json_is_written_only_where_absent_wrong_or_replaced_on_request() {
    use files::{host_decision, Existing};
    let state = |same, private| Existing { same, private };
    assert_eq!(
        host_decision(&UNLIMITED, None, false).unwrap(),
        "host-provisioned"
    );
    assert_eq!(
        host_decision(&UNLIMITED, Some(&state(true, true)), false).unwrap(),
        "host-unchanged"
    );
    assert_eq!(
        host_decision(&UNLIMITED, Some(&state(true, true)), true).unwrap(),
        "host-unchanged"
    );
    assert_eq!(
        host_decision(&UNLIMITED, Some(&state(true, false)), false).unwrap(),
        "host-repaired"
    );
    for private in [true, false] {
        let differs = host_decision(&UNLIMITED, Some(&state(false, private)), false);
        assert_eq!(differs.unwrap_err().to_string(), files::DIFFERS);
        assert_eq!(
            host_decision(&UNLIMITED, Some(&state(false, private)), true).unwrap(),
            "host-replaced"
        );
    }
}

#[test]
fn the_outcome_line_is_one_json_object_after_a_fixed_prefix() {
    let line = outcome_line(
        &UNLIMITED,
        &Outcome {
            result: "target-written",
            host_key: Some("host-key-enrolled"),
            error: None,
            details: &[],
            next: Some(Next {
                argv: Words::Parts(
                    &["td-mta/deploy", "--provision-host"],
                    &["--config", "t.json"],
                ),
                needs: &["--build-account"],
            }),
        },
    )
    .unwrap();
    let json = line
        .strip_prefix("td-mta-deploy-outcome ")
        .and_then(|rest| rest.strip_suffix('\n'))
        .unwrap();
    assert!(!json.contains('\n'));
    let json = td_json::parse(json).unwrap();
    assert_eq!(
        json.get("result").and_then(Json::as_str),
        Some("target-written")
    );
    assert!(json.get("error").is_none());
    let next = json.get("next").unwrap();
    assert_eq!(next.get("argv").and_then(Json::as_arr).unwrap().len(), 4);
    let refused = outcome_line(
        &UNLIMITED,
        &Outcome {
            result: "refused-differs",
            host_key: None,
            error: Some(files::DIFFERS),
            details: &[],
            next: None,
        },
    )
    .unwrap();
    let json = td_json::parse(
        refused
            .trim()
            .strip_prefix("td-mta-deploy-outcome ")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        json.get("error").and_then(Json::as_str),
        Some(files::DIFFERS)
    );
    assert!(json.get("next").unwrap().is_null());
}

#[test]
fn a_refused_outcome_leaves_the_sink_untouched() {
    let hostile = "slash\\quote\"\n\u{1}é";
    let nested = Json::Arr(vec![Json::Str(hostile.into())]);
    let saved = vec![hostile.to_string()];
    let details = [
        ("status", Some(Detail::Text(hostile))),
        ("free_space", Some(Detail::Value(&nested))),
        ("not_before", Some(Detail::Number(17))),
        (
            "approve",
            Some(Detail::Command(Next {
                argv: Words::Saved(&saved),
                needs: &[hostile],
            })),
        ),
    ];
    let outcome = Outcome {
        result: "failed",
        host_key: Some(hostile),
        error: Some(hostile),
        details: &details,
        next: Some(Next {
            argv: Words::Parts(&["deploy"], &[hostile]),
            needs: &[],
        }),
    };
    let mut complete = false;
    for limit in 0..32 {
        let mut written = Vec::new();
        let result = write_outcome(&td_alloc::Alloc::new(limit), &mut written, &outcome);
        if let Err(error) = result {
            assert!(matches!(
                error.downcast_ref(),
                Some(td_alloc::FormatError::Allocation)
            ));
            assert!(written.is_empty());
            continue;
        }
        assert_ne!(limit, 0);
        let line = std::str::from_utf8(&written).unwrap();
        assert_eq!(line.lines().count(), 1);
        let json = td_json::parse(line.strip_prefix("td-mta-deploy-outcome ").unwrap()).unwrap();
        assert_eq!(json.get("status").and_then(Json::as_str), Some(hostile));
        assert_eq!(json.get("host_key").and_then(Json::as_str), Some(hostile));
        assert_eq!(json.get("free_space"), Some(&nested));
        assert_eq!(json.get("not_before").and_then(Json::as_u64), Some(17));
        assert_eq!(json.get("error").and_then(Json::as_str), Some(hostile));
        assert_eq!(
            json.get_path(&["next", "argv"])
                .unwrap()
                .index(1)
                .and_then(Json::as_str),
            Some(hostile)
        );
        assert_eq!(
            json.get_path(&["approve", "needs"])
                .unwrap()
                .index(0)
                .and_then(Json::as_str),
            Some(hostile)
        );
        complete = true;
        break;
    }
    assert!(complete);
    for (one, two) in [("next", "status"), ("status", "status")] {
        let details = [
            (one, Some(Detail::Text("one"))),
            (two, Some(Detail::Text("two"))),
        ];
        let invalid = Outcome {
            details: &details,
            next: None,
            ..outcome
        };
        assert!(outcome_line(&UNLIMITED, &invalid).is_err());
    }
}

#[test]
fn the_build_account_is_unprivileged_and_owns_the_build_home() {
    let entry = "alice:x:1000:1000:Alice:/home/alice:/bin/bash";
    files::passwd_home(&UNLIMITED, entry, "/home/alice").unwrap();
    for (entry, home) in [
        (entry, "/home/bob"),
        ("root:x:0:0:root:/home/alice:/bin/sh", "/home/alice"),
        ("alice:x:1000:1000:Alice:/home/alice", "/home/alice"),
        (
            "alice:x:1000:1000:Alice:/home/alice:/bin/sh:x",
            "/home/alice",
        ),
        ("alice:x:u:1000:Alice:/home/alice:/bin/sh", "/home/alice"),
    ] {
        assert!(
            files::passwd_home(&UNLIMITED, entry, home).is_err(),
            "{entry}"
        );
    }
}

#[test]
fn a_host_key_is_enrolled_only_with_the_given_fingerprint() {
    use host_key::{decision, fingerprint, line, scanned, Key, KEY_DIFFERS};
    let good = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU";
    assert_eq!(fingerprint(&UNLIMITED, good).unwrap(), good);
    for refused in [
        "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
        "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuF",
        "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
        "MD5:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
    ] {
        assert!(fingerprint(&UNLIMITED, refused).is_err(), "{refused}");
    }
    let scan =
        "# mx1:22 SSH-2.0-OpenSSH_9.6\nmx1 ssh-ed25519 AAAAC3k\nmx1 ecdsa-sha2-nistp256 AAAAE2v\n";
    let keys = scanned(&UNLIMITED, scan, "mx1").unwrap();
    assert_eq!(
        keys.first(),
        Some(&Key {
            kind: "ssh-ed25519",
            blob: "AAAAC3k"
        })
    );
    assert_eq!(keys.len(), 2);
    assert!(scanned(&UNLIMITED, "other ssh-ed25519 AAAA\n", "mx1").is_err());
    let wanted = line(&UNLIMITED, "mx1", &keys[0]).unwrap();
    assert_eq!(wanted, "mx1 ssh-ed25519 AAAAC3k\n");
    assert_eq!(decision(None, false).unwrap(), "host-key-enrolled");
    assert_eq!(decision(Some(true), false).unwrap(), "host-key-unchanged");
    let refused = decision(Some(false), false).unwrap_err().to_string();
    assert_eq!(refused, KEY_DIFFERS);
    assert_eq!(decision(Some(false), true).unwrap(), "host-key-replaced");
    let args = strings(&["--host-key-sha256", good, "--host-key-sha256", good]);
    assert!(files::values(&UNLIMITED, &args, &[], "x").is_err());
    let args = strings(&["--host-key-sha256", "--replace"]);
    assert!(files::values(&UNLIMITED, &args, &[], "x").is_err());
}

#[test]
fn the_plan_picks_the_offered_key_with_the_fingerprint_before_writing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("host-key-plan").unwrap();
    let target = dir.path().join("target.json");
    let file = host_key::known_hosts(&UNLIMITED, &target).unwrap();
    let (ed, ec) = (
        "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
        "SHA256:ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs",
    );
    let offered =
        "# mx1:22 SSH-2.0-OpenSSH_9.6\nmx1 ssh-ed25519 AAAAC3k\nmx1 ecdsa-sha2-nistp256 AAAAE2v\n";
    let scan = |out: &'static str| {
        move |host: &str| -> R<Vec<u8>> {
            assert_eq!(host, "mx1");
            Ok(out.as_bytes().to_vec())
        }
    };
    // What ssh-keygen -l prints for each line the host offered.
    let print = |line: &str| -> R<Vec<u8>> {
        let printed = match line {
            "mx1 ssh-ed25519 AAAAC3k\n" => format!("256 {ed} mx1 (ED25519)\n"),
            "mx1 ecdsa-sha2-nistp256 AAAAE2v\n" => format!("256 {ec} mx1 (ECDSA)\n"),
            other => return Err(format!("unexpected line {other:?}").into()),
        };
        Ok(printed.into_bytes())
    };
    let plan = |expected, offered, replace| {
        host_key::Enrollment::plan_with(
            &UNLIMITED,
            "mx1",
            expected,
            &target,
            replace,
            scan(offered),
            print,
        )
    };
    let refused = |r: R<host_key::Enrollment>| r.err().map(|e| e.to_string()).unwrap();
    let chosen = crate::tests::admitted(|admission| {
        host_key::Enrollment::plan_with(admission, "mx1", ec, &target, false, scan(offered), print)
            .inspect_err(|_| assert!(!target.exists() && !file.exists()))
    });
    assert_eq!(chosen.line, "mx1 ecdsa-sha2-nistp256 AAAAE2v\n");
    assert_eq!(chosen.result, "host-key-enrolled");
    assert_eq!(chosen.file, file);
    // Planning writes nothing.
    assert!(fs::symlink_metadata(&file).is_err());
    let missing = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let refusal = refused(plan(missing, offered, false));
    assert!(refusal.contains("none of the keys"), "{refusal}");
    let none = refused(plan(ed, "# mx1:22 SSH-2.0-OpenSSH_9.6\n", false));
    assert!(none.contains("offered no SSH key"), "{none}");
    assert!(host_key::Enrollment::plan_with(
        &UNLIMITED,
        "MX1",
        ed,
        &target,
        false,
        scan(offered),
        print
    )
    .is_err());
    // An enrolled file decides unchanged, repaired or, with the other
    // key, refused unless replaced.
    fs::write(&file, "mx1 ssh-ed25519 AAAAC3k\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        plan(ed, offered, false).unwrap().result,
        "host-key-unchanged"
    );
    let unchanged = crate::tests::admitted(|admission| {
        host_key::Enrollment::plan_with(admission, "mx1", ed, &target, false, scan(offered), print)
    });
    assert_eq!(unchanged.result, "host-key-unchanged");
    let differs = refused(plan(ec, offered, false));
    assert_eq!(differs, host_key::KEY_DIFFERS);
    assert_eq!(plan(ec, offered, true).unwrap().result, "host-key-replaced");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        plan(ed, offered, false).unwrap().result,
        "host-key-repaired"
    );
    // A known_hosts path that is no regular file is refused.
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(refused(plan(ed, offered, true)).contains("not a regular file"));
}

#[test]
fn the_enrolled_key_lives_beside_the_target_and_pins_ssh() {
    let dir = TempDir::new("known-hosts").unwrap();
    let target = dir.path().join("target.json");
    let file = host_key::known_hosts(&UNLIMITED, &target).unwrap();
    assert_eq!(file, dir.path().join("target.json.known_hosts"));
    // Nothing enrolled: ssh's own known_hosts, as before.
    assert!(host_key::ssh_options(&UNLIMITED, &target)
        .unwrap()
        .is_empty());
    let enroll = |result| {
        host_key::Enrollment::prepare(
            &UNLIMITED,
            "mx1 ssh-ed25519 AAAAC3k\n".into(),
            file.clone(),
            result,
        )
        .unwrap()
    };
    fs::write(dir.path().join("occupied"), "keep").unwrap();
    assert!(files::publish(
        &dir.path().join("occupied"),
        dir.path(),
        &file,
        "new",
        false
    )
    .is_err());
    assert_eq!(fs::read(dir.path().join("occupied")).unwrap(), b"keep");
    enroll("host-key-enrolled").apply().unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "mx1 ssh-ed25519 AAAAC3k\n"
    );
    let mode = fs::metadata(&file).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );
    let options = crate::tests::admitted(|admission| host_key::ssh_options(admission, &target));
    assert_eq!(
        options,
        [
            format!("-oUserKnownHostsFile={}", file.display()),
            "-oGlobalKnownHostsFile=/dev/null".into(),
            "-oUpdateHostKeys=no".into(),
            "-oCheckHostIP=no".into(),
            "-oVerifyHostKeyDNS=no".into(),
        ]
    );
    // Enrolling where a key is already enrolled needs the replace path.
    assert!(enroll("host-key-enrolled").apply().is_err());
    let replaced = host_key::Enrollment::prepare(
        &UNLIMITED,
        "mx1 ssh-rsa AAAAB3\n".into(),
        file.clone(),
        "host-key-replaced",
    )
    .unwrap();
    replaced.apply().unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "mx1 ssh-rsa AAAAB3\n");
    enroll("host-key-unchanged").apply().unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "mx1 ssh-rsa AAAAB3\n");
    // The right key in a file others can read is rewritten privately.
    let open = std::os::unix::fs::PermissionsExt::from_mode(0o644);
    fs::set_permissions(&file, open).unwrap();
    enroll("host-key-repaired").apply().unwrap();
    let mode = fs::metadata(&file).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );
}

#[test]
fn only_a_private_key_file_at_a_literal_path_pins_ssh() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("known-hosts-checks").unwrap();
    let target = dir.path().join("t.json");
    let file = host_key::known_hosts(&UNLIMITED, &target).unwrap();
    fs::write(&file, "mx1 ssh-ed25519 AAAAC3k\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    // A file the tool did not write, readable by others, is refused.
    assert!(host_key::ssh_options(&UNLIMITED, &target).is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(host_key::ssh_options(&UNLIMITED, &target).unwrap().len(), 5);
    // A link to a private file is not the file the tool wrote.
    let other = dir.path().join("other");
    fs::rename(&file, &other).unwrap();
    std::os::unix::fs::symlink(&other, &file).unwrap();
    assert!(host_key::ssh_options(&UNLIMITED, &target).is_err());
    for bad in [
        "a b/t.json",
        "%h/t.json",
        "$X/t.json",
        "~root/t.json",
        "q\"/t.json",
        "a\\\\b/t.json",
    ] {
        assert!(
            host_key::known_hosts(&UNLIMITED, &dir.path().join(bad)).is_err(),
            "{bad}"
        );
    }
    assert!(
        host_key::known_hosts(&UNLIMITED, Path::new("relative.json"))
            .unwrap()
            .is_absolute()
    );
}

#[test]
fn the_live_drop_in_reads_back_as_the_controller_wrote_it() {
    const OLD: &str = "a1f6m76fp7k1scqd064a892wz5d4aqcq-postgresql-x86-64-17.6";
    let program = format!("/td/store/{OLD}/bin/postgres");
    let written = crate::activate::binaries::dropin_text(
        &crate::tests::UNLIMITED,
        &program,
        &["-D", "/var/lib/td-mta/mail"],
    )
    .unwrap();
    // What the SSH command printed, trimmed, reads back as written.
    let printed = remote_text(&crate::tests::UNLIMITED, written.trim()).unwrap();
    assert_eq!(printed, written);
    assert_eq!(
        crate::activate::binaries::dropin_program(&printed).unwrap(),
        program
    );
    assert_eq!(remote_text(&crate::tests::UNLIMITED, "").unwrap(), "\n");
}

/// A run's arguments and what they parse to.
fn run_of(args: &[&str]) -> (&'static [String], R<Options<'static>>) {
    let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let leaked: &'static [String] = Vec::leak(owned);
    (leaked, parse(&UNLIMITED, leaked))
}

fn options(args: &[&str]) -> R<Options<'static>> {
    run_of(args).1
}

#[test]
fn the_restore_and_the_refresh_are_jobs_of_their_own() {
    let one = |args: &[&str]| options(args).is_ok();
    assert!(options(&["--restore-shared-services"]).unwrap().restore);
    assert!(one(&[
        "--restore-shared-services",
        "--window-seconds",
        "90",
        "--jmap-account",
        "a"
    ]));
    assert!(
        options(&["--refresh-notifications", "--config", "/t.json"])
            .unwrap()
            .refresh
    );
    for args in [
        &["--restore-shared-services", "--rollback"][..],
        &["--restore-shared-services", "--irreversible"],
        &["--restore-shared-services", "--refresh-notifications"],
        &["--refresh-notifications", "--window-seconds", "90"],
        &["--refresh-notifications", "--jmap-account", "a"],
        &["--refresh-notifications", "--recover"],
        &["--restore-shared-services", "--converge-config"],
        &["--refresh-notifications", "--converge-config"],
    ] {
        assert!(!one(args), "{args:?}");
    }
    // An unknown option is named, not answered with the whole help.
    let unknown = options(&["--restore"]).err().unwrap().to_string();
    assert_eq!(
        unknown,
        "unknown option --restore: td-mta/deploy --help lists them"
    );
}

/// `flag` alone, or with --config, is a td-db job; with any other
/// operation or option it is refused.
fn runs_alone(flag: &str, field: fn(&Options<'_>) -> bool) {
    let alone = options(&[flag]).unwrap();
    assert!(field(&alone) && !activation(&alone), "{flag}");
    assert!(field(&options(&[flag, "--config", "/t.json"]).unwrap()));
    for other in [
        &["--skip-tests"][..],
        &["--window-seconds", "90"],
        &["--jmap-account", "a"],
        &["--postgres-binaries"],
        &["--retire-rollback", "--irreversible"],
        &["--recover"],
        &["--rollback"],
        &["--restore-shared-services"],
        &["--refresh-notifications"],
        &["--converge-config"],
        &["--td-db-bench", "--td-db-rehearsal"],
    ] {
        let mut args = vec![flag];
        args.extend_from_slice(other);
        let refused = options(&args).err().map(|e| e.to_string());
        assert!(refused.is_some(), "{args:?}");
        if !matches!(other[0], "--irreversible" | "--retire-rollback") {
            assert_eq!(refused.as_deref(), Some(TDDB_ALONE), "{args:?}");
        }
    }
}

#[test]
fn each_td_db_job_runs_alone_on_the_live_release() {
    runs_alone("--td-db-bench", |o| o.bench);
    runs_alone("--td-db-rehearsal", |o| o.rehearse);
}

#[test]
fn a_refusal_names_the_command_it_asks_for() {
    fn named(error: &str) -> Option<Vec<&str>> {
        super::named(error).map(|(text, count)| text.split_ascii_whitespace().take(count).collect())
    }
    assert_eq!(
        named("unfinished deployment fence: run td-mta/deploy --recover"),
        Some(vec!["--recover"])
    );
    assert_eq!(
        named("too slow: run td-mta/deploy --postgres-binaries --window-seconds 1320"),
        Some(vec!["--postgres-binaries", "--window-seconds", "1320"])
    );
    assert_eq!(
        named("x: run td-mta/deploy --postgres-binaries --to-debian again"),
        Some(vec!["--postgres-binaries", "--to-debian"])
    );
    assert_eq!(named("run td-mta/deploy 5 --x"), None);
    assert_eq!(named("wait, then run td-mta/deploy again"), None);
    assert_eq!(named("production release changed"), None);
    // The controller's refusal reads back, whatever migrates.
    let rev = "ab".repeat(20);
    for (before, target, identities) in [(3, 4, false), (4, 4, true), (4, 4, false)] {
        let refusal =
            crate::activate::migrates(&crate::tests::UNLIMITED, before, target, identities, &rev)
                .unwrap();
        assert!(refusal.starts_with(crate::activate::MIGRATES));
        assert_eq!(named(&refusal), None);
        let target = target.to_string();
        assert_eq!(migration(&refusal), Some((target.as_str(), rev.as_str())));
    }
    let unchanged = crate::activate::migrates(&crate::tests::UNLIMITED, 4, 4, false, &rev).unwrap();
    assert!(unchanged.contains("schema 4 unchanged; grants change"));
    let identity = crate::activate::migrates(&crate::tests::UNLIMITED, 4, 4, true, &rev).unwrap();
    assert!(identity.contains("schema 4 unchanged, isolating the service identities"));
    // Main moved past the authorised revision: rerun without it.
    let moved: Vec<String> = [
        "--irreversible",
        "--schema-target",
        "4",
        "--revision",
        &rev,
        "--config",
        "/t.json",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    assert_eq!(
        refused_next(&UNLIMITED, MOVED, &moved).unwrap().unwrap(),
        ["td-mta/deploy", "--config", "/t.json"]
    );
    assert!(refused_next(&UNLIMITED, "other", &moved).unwrap().is_none());
    // A run that skipped tests is offered again only for approval.
    let skipped: Vec<String> = [
        "--skip-tests",
        "--irreversible",
        "--schema-target",
        "4",
        "--revision",
        &rev,
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    let end = held(
        &UNLIMITED,
        Ended {
            result: "refused",
            error: Some(MOVED.to_string()),
            next: refused_next(&UNLIMITED, MOVED, &skipped).unwrap(),
            approve: None,
            not_before: None,
        },
    );
    assert!(end.next.is_none());
    let (argv, needs) = end.approve.unwrap();
    assert_eq!(argv, ["td-mta/deploy", "--skip-tests"]);
    assert_eq!(needs, ["skip-tests-approval"]);
    // --all is a decision of its own, whatever else the command takes.
    let only_all = held(
        &UNLIMITED,
        Ended {
            result: "refused",
            error: None,
            next: Some(vec!["td-mta/deploy".to_string(), "--all".to_string()]),
            approve: None,
            not_before: None,
        },
    );
    assert!(only_all.next.is_none());
    assert_eq!(only_all.approve.unwrap().1, ["early-retire-approval"]);
    let early: Vec<String> = ["--retire-rollback", "--irreversible", "--all"]
        .iter()
        .map(|a| a.to_string())
        .collect();
    // A refusal before the job that names this run again holds it too.
    let again_early = again(&UNLIMITED, &early, &[]).unwrap();
    let refused = refused_end(&UNLIMITED, "x".to_string(), Some(again_early));
    assert_eq!(refused.result, "refused");
    assert!(refused.next.is_none());
    let (argv, needs) = refused.approve.unwrap();
    assert_eq!(
        argv,
        [
            "td-mta/deploy",
            "--retire-rollback",
            "--irreversible",
            "--all"
        ]
    );
    assert_eq!(needs, ["irreversible-approval", "early-retire-approval"]);
    for broken in [
        "run td-mta/deploy --irreversible --schema-target 4",
        "run td-mta/deploy --irreversible --schema-target 4 --revision abc",
        "run td-mta/deploy --irreversible --schema-target x --revision 0000000000000000000000000000000000000000",
    ] {
        assert_eq!(migration(broken), None, "{broken}");
    }
    // Only the authorisation is dropped, not values that look like it.
    let given: Vec<String> = [
        "--config",
        "--irreversible",
        "--irreversible",
        "--schema-target",
        "3",
        "--revision",
        &rev,
        "--skip-tests",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    assert_eq!(
        unauthorised(&given).collect::<Vec<_>>(),
        ["--config", "--irreversible", "--skip-tests"]
    );
    assert_eq!(
        named("cannot be undone: run td-mta/deploy --retire-rollback --irreversible"),
        None
    );
}

#[test]
fn a_job_outcome_names_what_follows_from_its_end() {
    let (retire_args, retire) =
        run_of(&["--retire-rollback", "--irreversible", "--config", "/t.json"]);
    let retire = retire.unwrap();
    let (deploy_args, deploy) = run_of(&["--skip-tests", "--window-seconds", "90"]);
    let deploy = deploy.unwrap();
    let (recover_args, recover) = run_of(&["--recover"]);
    let recover = recover.unwrap();
    let (restore_args, restore) = run_of(&["--restore-shared-services"]);
    let restore = restore.unwrap();
    let job = |exit: Option<i32>, record: &str, fence: Option<bool>, post: Option<bool>| Job {
        receipt: "/var/lib/td-mta-operator/deploy-abcdefgh/receipt.json".to_string(),
        record: td_json::parse(record).ok(),
        exit,
        fence,
        post,
    };
    let at_deploy = |j: &Job| ended(&UNLIMITED, &deploy, deploy_args, j).unwrap();
    let argv = |end: &Ended| end.next.clone().unwrap_or_default().join(" ");
    // A command that takes a decision is offered only as `approve`.
    let approval = |end: &Ended| {
        assert!(end.next.is_none());
        let (argv, needs) = end.approve.clone().unwrap();
        (argv.join(" "), needs)
    };
    let verified = job(
        Some(0),
        r#"{"status":"verified deployment"}"#,
        Some(false),
        Some(true),
    );
    let done = at_deploy(&verified);
    assert_eq!(done.result, "succeeded");
    assert!(done.next.is_none() && done.error.is_none());
    let mut written = Vec::new();
    write_ended(&UNLIMITED, &mut written, &done, Some(&verified)).unwrap();
    let line = String::from_utf8(written).unwrap();
    let json = line
        .trim()
        .strip_prefix("td-mta-deploy-outcome ")
        .map(td_json::parse)
        .unwrap()
        .unwrap();
    assert_eq!(
        json.get("status").and_then(Json::as_str),
        Some("verified deployment")
    );
    assert_eq!(
        json.get("receipt").and_then(Json::as_str),
        Some(verified.receipt.as_str())
    );
    assert!(json.get("next").unwrap().is_null());
    assert!(json.get("journal_cap").is_none());
    // What the activation did about the journal's bound is reported.
    let capped = job(
        Some(0),
        r#"{"status":"already deployed and healthy","journal_cap":"unchanged"}"#,
        Some(false),
        Some(true),
    );
    let mut written = Vec::new();
    write_ended(&UNLIMITED, &mut written, &at_deploy(&capped), Some(&capped)).unwrap();
    let line = String::from_utf8(written).unwrap();
    assert!(line.contains(r#""journal_cap":"unchanged""#), "{line}");
    // Without a record read, the outcome names no record.
    let silent = job(Some(1), "", Some(false), Some(true));
    let mut written = Vec::new();
    write_ended(&UNLIMITED, &mut written, &at_deploy(&silent), Some(&silent)).unwrap();
    let line = String::from_utf8(written).unwrap();
    assert!(!line.contains("\"receipt\""), "{line}");
    // A failed public check after a finished activation leaves the
    // rollback to the operator; after another job it keeps what follows
    // that job.
    let unchecked = at_deploy(&job(Some(0), "{}", Some(false), Some(false)));
    assert_eq!(unchecked.result, "check-failed");
    assert!(unchecked.next.is_none());
    assert!(unchecked.error.unwrap().contains("--rollback"));
    let restored = ended(
        &UNLIMITED,
        &restore,
        restore_args,
        &job(Some(0), "{}", Some(false), Some(false)),
    )
    .unwrap();
    assert_eq!(restored.result, "check-failed");
    assert!(restored.next.is_none());
    // A held fence and an unknown end are followed by recovery, a
    // recovery's own too.
    let at_recover = |j: &Job| ended(&UNLIMITED, &recover, recover_args, j).unwrap();
    for end in [
        at_deploy(&job(Some(1), r#"{"error":"x"}"#, Some(true), Some(false))),
        at_deploy(&job(Some(255), "{}", Some(false), Some(false))),
        at_deploy(&job(None, "{}", None, None)),
        at_deploy(&job(Some(1), r#"{"error":"x"}"#, None, Some(true))),
        at_recover(&job(Some(255), "{}", None, Some(true))),
        at_recover(&job(
            Some(1),
            r#"{"error":"timed out"}"#,
            Some(true),
            Some(true),
        )),
    ] {
        assert_eq!(argv(&end), "td-mta/deploy --recover");
        assert!(end.error.is_some());
    }
    let unknown = at_deploy(&job(Some(255), "{}", None, None));
    assert_eq!(unknown.result, "unknown");
    // A fence recovery refuses by its kind is not rerun, and a recovery
    // that left no fence does not follow its own refusal.
    let record = format!(r#"{{"error":"{}"}}"#, crate::activate::NO_FENCE);
    let end = at_recover(&job(Some(1), &record, Some(true), Some(true)));
    assert_eq!((end.result, end.next.is_none()), ("failed", true));
    let fenced = r#"{"error":"unfinished deployment fence: run td-mta/deploy --recover"}"#;
    assert!(at_recover(&job(Some(1), fenced, Some(false), Some(true)))
        .next
        .is_none());
    let locked = format!(r#"{{"status":"refused","error":"{}"}}"#, crate::LOCKED);
    let waits = at_recover(&job(Some(1), &locked, Some(true), Some(true)));
    assert_eq!(waits.result, "busy");
    assert_eq!(argv(&waits), "td-mta/deploy --recover");
    assert!(waits.approve.is_none());
    // Another job holding the host: this one is repeated as it was, and
    // skipping its tests again is the operator's decision.
    let busy = at_deploy(&job(Some(1), &locked, Some(true), Some(true)));
    assert_eq!(busy.result, "busy");
    assert_eq!(
        approval(&busy),
        (
            "td-mta/deploy --skip-tests --window-seconds 90".to_string(),
            vec!["skip-tests-approval"]
        )
    );
    // The migration refusal is a decision the next command takes; it
    // keeps the run's own options and authorises exactly that migration,
    // replacing one the run authorised that the release does not make.
    let rev = "c".repeat(40);
    let message = crate::activate::migrates(&crate::tests::UNLIMITED, 3, 4, false, &rev).unwrap();
    let migrates = format!(r#"{{"error":"{message}"}}"#);
    let refused = at_deploy(&job(Some(1), &migrates, Some(false), Some(true)));
    assert_eq!(refused.result, "refused-irreversible");
    let authorised = format!(
        "td-mta/deploy --skip-tests --window-seconds 90 --irreversible --schema-target 4 --revision {rev}"
    );
    let both = vec!["irreversible-approval", "skip-tests-approval"];
    assert_eq!(approval(&refused), (authorised.clone(), both.clone()));
    let receipt = job(Some(1), &migrates, Some(false), Some(true));
    let mut complete = false;
    let mut suppressed = false;
    let mut exhausted = false;
    for limit in 0..=24 {
        let result = ended(&td_alloc::Alloc::new(limit), &deploy, deploy_args, &receipt);
        match result {
            Err(error) => {
                assert!(error.is::<td_alloc::Error>(), "{error}");
                exhausted = true;
            }
            Ok(end) => {
                assert_eq!(end.result, "refused-irreversible");
                assert!(end.next.is_none());
                if end.approve.is_some() {
                    assert_eq!(approval(&end), (authorised.clone(), both.clone()));
                    complete = true;
                    break;
                }
                suppressed = true;
            }
        }
    }
    assert!(exhausted && suppressed && complete);
    let mut written = Vec::new();
    write_ended(
        &UNLIMITED,
        &mut written,
        &refused,
        Some(&job(Some(1), &migrates, Some(false), Some(true))),
    )
    .unwrap();
    let line = String::from_utf8(written).unwrap();
    let json = line
        .trim()
        .strip_prefix("td-mta-deploy-outcome ")
        .map(td_json::parse)
        .unwrap()
        .unwrap();
    assert!(json.get("next").unwrap().is_null());
    let approve = json.get("approve").unwrap();
    assert_eq!(
        approve.get("needs").unwrap().to_string(),
        r#"["irreversible-approval","skip-tests-approval"]"#
    );
    assert_eq!(
        approve
            .get("argv")
            .and_then(Json::as_array)
            .map(<[Json]>::len),
        Some(9)
    );
    let stale_rev = "d".repeat(40);
    let (stale_args, stale) = run_of(&[
        "--irreversible",
        "--schema-target",
        "3",
        "--revision",
        &stale_rev,
        "--skip-tests",
        "--window-seconds",
        "90",
    ]);
    let stale = ended(
        &UNLIMITED,
        &stale.unwrap(),
        stale_args,
        &job(Some(1), &migrates, Some(false), Some(true)),
    )
    .unwrap();
    assert_eq!(stale.result, "refused-irreversible");
    assert_eq!(approval(&stale), (authorised, both));
    // Retirement inside the window, after it with material left, and
    // keeping the Debian tree.
    let window = format!(
        r#"{{"error":"{}","rollback_retire_not_before":1700000000}}"#,
        crate::activate::INSIDE_WINDOW
    );
    let at_retire = |j: &Job| ended(&UNLIMITED, &retire, retire_args, j).unwrap();
    let deferred = at_retire(&job(Some(1), &window, Some(false), Some(true)));
    assert_eq!(deferred.result, "deferred");
    assert_eq!(deferred.not_before, Some(1_700_000_000));
    let retirement = (
        "td-mta/deploy --retire-rollback --irreversible --config /t.json".to_string(),
        vec!["irreversible-approval"],
    );
    assert_eq!(approval(&deferred), retirement);
    let left = r#"{"rollback_retire_not_before":1700000000}"#;
    let partial = at_retire(&job(Some(0), left, Some(false), Some(true)));
    assert_eq!(partial.result, "succeeded");
    assert_eq!(partial.not_before, Some(1_700_000_000));
    assert_eq!(approval(&partial), retirement);
    let checked = at_retire(&job(Some(0), left, Some(false), Some(false)));
    assert_eq!(checked.result, "check-failed");
    assert_eq!(checked.not_before, Some(1_700_000_000));
    assert_eq!(approval(&checked), retirement);
    // Early retirement without a ready backup newer than its material,
    // and after it with the Debian tree kept: --all is never `next`.
    let (early_args, early) = run_of(&[
        "--retire-rollback",
        "--irreversible",
        "--all",
        "--config",
        "/t.json",
    ]);
    let early = early.unwrap();
    let at_early = |j: &Job| ended(&UNLIMITED, &early, early_args, j).unwrap();
    let early_again = (
        "td-mta/deploy --retire-rollback --irreversible --all --config /t.json".to_string(),
        vec!["irreversible-approval", "early-retire-approval"],
    );
    for (record, not_before) in [
        (
            format!(
                r#"{{"error":"{} 1700000000, the newest rollback material's last write: the newest scheduled backup, /b/backup-1-1.dump, was created at 1","rollback_retire_not_before":1700003000}}"#,
                crate::activate::NO_BACKUP
            ),
            Some(1_700_003_000),
        ),
        (
            format!(
                r#"{{"error":"{} the rollback material: the scheduled backup in /b is stale"}}"#,
                crate::activate::NO_BACKUP
            ),
            None,
        ),
    ] {
        let waiting = at_early(&job(Some(1), &record, Some(false), Some(true)));
        assert_eq!(waiting.result, "deferred");
        assert_eq!(waiting.not_before, not_before);
        assert_eq!(approval(&waiting), early_again);
    }
    let unreadable = r#"{"error":"td-mta-maint-backup-status.service does not run install-td-mta --backup-status --destination DIR"}"#;
    let failed = at_early(&job(Some(1), unreadable, Some(false), Some(true)));
    assert_eq!(failed.result, "failed");
    assert!(failed.next.is_none() && failed.approve.is_none());
    let early_done = r#"{"rollback_retire_mode":"all"}"#;
    let done = at_early(&job(Some(0), early_done, Some(false), Some(true)));
    assert_eq!(done.result, "succeeded");
    assert!(done.next.is_none() && done.approve.is_none());
    // A controller that ran the windowed form did not do what was asked.
    for record in ["{}", r#"{"rollback_retire_mode":"window"}"#] {
        let windowed = at_early(&job(Some(0), record, Some(false), Some(true)));
        assert_eq!(windowed.result, "failed");
        assert!(windowed.error.unwrap().contains("rollback_retire_mode"));
        assert!(windowed.next.is_none() && windowed.approve.is_none());
    }
    let busy = at_early(&job(
        Some(1),
        &format!(r#"{{"error":"{}"}}"#, crate::LOCKED),
        Some(false),
        Some(true),
    ));
    assert_eq!(busy.result, "busy");
    assert_eq!(approval(&busy), early_again);
    let tree = r#"{"debian_tree_kept":"why"}"#;
    let tree_early = r#"{"debian_tree_kept":"why","rollback_retire_mode":"all"}"#;
    let kept_early = at_early(&job(Some(0), tree_early, Some(false), Some(true)));
    assert_eq!(
        argv(&kept_early),
        "td-mta/deploy --postgres-binaries --config /t.json"
    );
    let kept = at_retire(&job(Some(0), tree, Some(false), Some(true)));
    assert_eq!(
        argv(&kept),
        "td-mta/deploy --postgres-binaries --config /t.json"
    );
    // A refusal naming a command, whether recorded in the receipt or
    // before it, is followed by that command; any other names none.
    let slow = r#"{"status":"refused","error":"too slow: run td-mta/deploy --postgres-binaries --window-seconds 1320"}"#;
    let (args, options) = run_of(&["--config", "/t.json", "--jmap-account", "user@example.org"]);
    let options = options.unwrap();
    let receipt = job(Some(1), slow, Some(false), Some(true));
    for limit in 0..=14 {
        let end = ended(&td_alloc::Alloc::new(limit), &options, args, &receipt);
        // One copy of the error, one argv vector and eight argument strings.
        if limit < 10 {
            assert!(end.err().unwrap().is::<td_alloc::Error>());
        } else {
            assert_eq!(argv(&end.unwrap()), "td-mta/deploy --postgres-binaries --window-seconds 1320 --config /t.json --jmap-account user@example.org");
        }
    }
    let named = at_deploy(&job(Some(1), slow, Some(false), Some(true)));
    assert_eq!(named.result, "failed");
    assert_eq!(
        argv(&named),
        "td-mta/deploy --postgres-binaries --window-seconds 1320"
    );
    // A journal drop-in someone else wrote is theirs to settle: no command
    // follows its refusal.
    let mut record = Json::Obj(Vec::new());
    set_in(
        &UNLIMITED,
        &mut record,
        "error",
        Json::Str(crate::journald::FOREIGN.into()),
    )
    .unwrap();
    let foreign = at_deploy(&job(Some(1), &record.to_string(), Some(false), Some(true)));
    assert_eq!(foreign.result, "failed");
    assert!(foreign.next.is_none() && foreign.approve.is_none());
    for text in [
        "",
        "# /etc/systemd/journald.conf.d/td-mta.conf\n[Journal]\nSystemMaxUse=1G\n",
    ] {
        let error = crate::journald::effective(&UNLIMITED, text)
            .unwrap_err()
            .to_string();
        assert!(super::named(&error).is_none(), "{error}");
    }
    // A short filesystem is the operator's to free: no command follows,
    // and the outcome carries what was measured.
    let sizes = crate::space::Sizes {
        data: 1 << 30,
        ..crate::space::Sizes::default()
    };
    let writes = crate::space::writes(
        &td_alloc::Alloc::new(usize::MAX),
        crate::space::Job::Migration,
        &sizes,
    )
    .unwrap();
    let verdicts = crate::space::assess(&td_alloc::Alloc::new(usize::MAX), &writes, |_| {
        Ok(crate::space::Volume {
            device: 1,
            mount: "/".into(),
            available: 1 << 30,
        })
    })
    .unwrap();
    let message = crate::space::refusal(
        &td_alloc::Alloc::new(usize::MAX),
        crate::space::Job::Migration,
        &verdicts,
    )
    .unwrap()
    .unwrap();
    let mut record = Json::Obj(Vec::new());
    set_in(&UNLIMITED, &mut record, "error", Json::Str(message.clone())).unwrap();
    set_in(
        &UNLIMITED,
        &mut record,
        "free_space",
        crate::space::json(&td_alloc::Alloc::new(usize::MAX), &verdicts).unwrap(),
    )
    .unwrap();
    let short = job(Some(1), &record.to_string(), Some(false), Some(true));
    let full = at_deploy(&short);
    assert_eq!(full.result, "failed");
    assert!(full.next.is_none() && full.approve.is_none());
    let mut written = Vec::new();
    write_ended(&UNLIMITED, &mut written, &full, Some(&short)).unwrap();
    let line = String::from_utf8(written).unwrap();
    assert!(
        line.contains(r#""free_space":[{"mount":"/","needed":"#),
        "{line}"
    );
    // Refused by the launcher before any job, it names none either.
    let next = refused_next(&UNLIMITED, &message, deploy_args).unwrap();
    let refused = refused_end(&UNLIMITED, message, next);
    assert_eq!(refused.result, "refused");
    assert!(refused.next.is_none() && refused.approve.is_none());
    let changed = r#"{"error":"production release changed"}"#;
    let other = at_deploy(&job(Some(1), changed, Some(false), Some(true)));
    assert_eq!(other.result, "failed");
    assert!(other.next.is_none());
    let silent = at_deploy(&job(Some(1), "", Some(false), Some(true)));
    assert!(silent.error.unwrap().contains("journal"));
}

#[test]
fn an_upload_refused_by_the_launcher_never_starts_ssh() -> R<()> {
    let dir = TempDir::new("mail-upload-space")?;
    let nar = dir.path().join("fixture.nar");
    fs::write(&nar, b"test")?;
    let local = Local {
        host: &Host::new(td_alloc::Alloc::new(0)),
        root: dir.path().into(),
        key: PathBuf::new(),
        destination: String::new(),
        ssh_options: Vec::new(),
    };
    let built = closure::Built {
        basename: "closure".into(),
        nar,
        sha256: String::new(),
    };
    assert!(
        matches!(local.upload_space(&[built]), Err(e) if matches!(e.downcast_ref::<td_alloc::FormatError>(), Some(td_alloc::FormatError::Allocation)))
    );
    assert!(
        matches!(local.free_space(crate::space::Job::Upload, Default::default()), Err(e) if e.is::<td_alloc::Error>())
    );
    Ok(())
}

#[test]
fn refused_launcher_emits_one_outcome_and_preserves_the_allocation_error() {
    for flags in [
        vec!["--invalid".into()],
        vec!["--converge-config".into(), "--invalid".into()],
    ] {
        let host = Host::new(td_alloc::Alloc::new(0));
        let mut out = Vec::new();
        let error = run_job(&host, &flags, &mut out).unwrap_err();
        assert!(crate::common::allocation_error(&*error));
        let line = std::str::from_utf8(&out).unwrap();
        assert_eq!(line.lines().count(), 1);
        let value = td_json::parse(line.strip_prefix("td-mta-deploy-outcome ").unwrap()).unwrap();
        assert_eq!(value.get("result").and_then(Json::as_str), Some("refused"));
        assert_eq!(
            value.get("error").and_then(Json::as_str),
            Some(error.to_string().as_str())
        );
    }
}

#[test]
fn file_outcomes_survive_an_exhausted_forward_allowance() {
    for result in [Ok("host-provisioned"), Err(td_alloc::Error.into())] {
        let refused = result.is_err();
        let host = Host::new(td_alloc::Alloc::new(0));
        let mut out = Vec::new();
        let result = files::reported(&host, &mut out, result, None, None);
        if refused {
            assert!(crate::common::allocation_error(&*result.unwrap_err()));
        } else {
            result.unwrap();
        }
        let line = std::str::from_utf8(&out).unwrap();
        assert_eq!(line.lines().count(), 1);
        let json = td_json::parse(line.strip_prefix("td-mta-deploy-outcome ").unwrap()).unwrap();
        assert_eq!(
            json.get("result").and_then(Json::as_str),
            Some(if refused {
                "refused"
            } else {
                "host-provisioned"
            })
        );
    }
}

#[test]
fn settled_and_unknown_job_outcomes_retain_their_recovery_advice() {
    let host = Host::new(td_alloc::Alloc::new(0));
    let end = Ended {
        result: "succeeded",
        error: None,
        next: None,
        approve: None,
        not_before: None,
    };
    let mut out = Vec::new();
    finish_with(&host, |a| write_ended(a, &mut out, &end, None)).unwrap();
    let decode = |data: &[u8]| {
        td_json::parse(
            std::str::from_utf8(data)
                .unwrap()
                .strip_prefix("td-mta-deploy-outcome ")
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        decode(&out).get("result").and_then(Json::as_str),
        Some("succeeded")
    );
    let args = [
        "--skip-tests",
        "--config",
        "/target.json",
        "--irreversible",
        "--jmap-account",
        "test",
    ]
    .map(String::from);
    out.clear();
    write_unknown(host.admission(), &mut out, None, "read failed", &args).unwrap();
    let result = decode(&out);
    assert_eq!(result.get("result").and_then(Json::as_str), Some("unknown"));
    assert!(result.get("receipt").is_none());
    assert!(result.get("unit").is_none());
    assert_eq!(result.get("next"), Some(&td_json::parse(r#"{"argv":["td-mta/deploy","--recover","--config","/target.json","--jmap-account","test"],"needs":[]}"#).unwrap()));
    out.clear();
    write_unknown(
        host.admission(),
        &mut out,
        Some("/job/refusal.json"),
        "classification failed",
        &args,
    )
    .unwrap();
    assert_eq!(
        decode(&out).get("receipt").and_then(Json::as_str),
        Some("/job/refusal.json")
    );
}
