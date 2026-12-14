//! Opt-in wall clock comparison with the installed Git. See DESIGN.md.
use super::{git, git_run, packs, Database, TempDir, SERVER};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BASE: &str = "refs/heads/base";
const TOPIC: &str = "refs/heads/work/topic";

#[derive(Default)]
struct Samples(BTreeMap<&'static str, Vec<Duration>>);

impl Samples {
    fn measure<T>(&mut self, op: &'static str, run: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let value = run();
        let elapsed = start.elapsed();
        self.0.entry(op).or_default().push(elapsed);
        println!("  {op} {:.3} ms", elapsed.as_secs_f64() * 1000.0);
        value
    }
}

fn fork(repo: &Path, base: &str) {
    let mut cmd = Command::new("git")
        .current_dir(repo)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        cmd.stdin.take().unwrap(),
        "verify {BASE} {base}\ncreate {TOPIC} {base}"
    )
    .unwrap();
    assert!(cmd.wait().unwrap().success());
}

fn trial(
    source: &Path,
    format: &str,
    [base, first, last]: [&str; 3],
    native: bool,
    times: &mut Samples,
) {
    let scratch = TempDir::new("forge-compare").unwrap();
    let root = scratch.path();
    let repo = root.join("repo");
    let url = format!("file://{}", repo.display());
    let db = native.then(Database::start);
    let run = db.as_ref().map_or(Path::new(""), Database::run);
    let forge = |args: &[&str]| {
        let output = Command::new(SERVER)
            .current_dir(root)
            .env("TD_FORGE_RUN", run)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        super::print_timings(&output.stderr);
        output.stdout
    };
    if native {
        forge(&["init", "repo", format]);
    } else {
        git(
            root,
            &[
                "init",
                "--bare",
                "-b",
                "base",
                &format!("--object-format={format}"),
                "repo",
            ],
        );
    }
    let push = |id: &str, name: &str| {
        let server = if native {
            format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {name}"#)
        } else {
            "--receive-pack=git-receive-pack".to_owned()
        };
        git_run(
            source,
            &[
                "-c",
                "protocol.version=0",
                "push",
                "--thin",
                &server,
                &url,
                &format!("{id}:{name}"),
            ],
            run,
        );
    };
    times.measure("initial-push", || push(base, BASE));
    let stored = || {
        packs(root)
            .iter()
            .map(|p| p.metadata().unwrap().len())
            .sum::<u64>()
    };
    let initial = native.then(stored);
    times.measure("fork-ref", || {
        if native {
            forge(&["fork-ref", "repo", BASE, base, TOPIC]);
        } else {
            fork(&repo, base);
        }
    });
    if let Some(n) = initial {
        assert_eq!(stored(), n);
    }
    times.measure("first-push", || push(first, TOPIC));
    let after_first = native.then(stored);
    let refs = times.measure("show-ref", || {
        if native {
            forge(&["show-ref", "repo"])
        } else {
            git(&repo, &["show-ref", "--heads"]).into_bytes()
        }
    });
    assert_eq!(refs, format!("{base} {BASE}\n{first} {TOPIC}\n").as_bytes());
    let upload = if native {
        super::UPLOAD_TOPIC
    } else {
        "--upload-pack=git-upload-pack"
    };
    let advertised = times.measure("ls-remote", || {
        git_run(
            root,
            &["-c", "protocol.version=0", "ls-remote", upload, &url, TOPIC],
            run,
        )
    });
    assert_eq!(advertised, format!("{first}\t{TOPIC}\n").as_bytes());
    times.measure("clone", || {
        git_run(
            root,
            &[
                "-c",
                "protocol.version=0",
                "clone",
                "--no-local",
                "--bare",
                "--single-branch",
                "--no-tags",
                "--branch",
                "work/topic",
                upload,
                &url,
                "clone",
            ],
            run,
        );
    });
    let clone = root.join("clone");
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]).trim(), first);
    times.measure("next-push", || push(last, TOPIC));
    if let (Some(n), Some(m)) = (initial, after_first) {
        println!(
            "  received pack bytes: initial {n}, first {}, next {}",
            m - n,
            stored() - m
        );
        let cache = |prefix| super::repo_entry(root, prefix).metadata().unwrap().len();
        println!(
            "  retained index bytes: root {}, topic {}",
            cache("verified-root-"),
            cache("verified-ref-")
        );
    }
    times.measure("up-to-date-push", || push(last, TOPIC));
    times.measure("fetch", || {
        git_run(
            &clone,
            &[
                "-c",
                "protocol.version=0",
                "fetch",
                "--no-auto-maintenance",
                "--no-tags",
                upload,
                &url,
                &format!("{TOPIC}:{TOPIC}"),
            ],
            run,
        );
    });
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]).trim(), last);
    git(&clone, &["fsck", "--strict"]);
    let changes = times.measure("diff-paths", || {
        if native {
            forge(&["diff-paths", "repo", TOPIC, last, base])
        } else {
            super::raw_diff(&repo, base, last)
        }
    });
    assert_eq!(changes, super::raw_diff(source, base, last));
    if let Ok(path) = std::env::var("TD_FORGE_BENCH_PATH") {
        let spec = format!("{last}:{path}");
        let data = times.measure("cat-path", || {
            if native {
                forge(&["cat-path", "repo", TOPIC, last, &path])
            } else {
                super::git_bytes(&repo, &["cat-file", "blob", &spec])
            }
        });
        assert_eq!(data, super::git_bytes(source, &["cat-file", "blob", &spec]));
    }
    let listing = super::git_bytes(source, &["ls-tree", "-rlz", last]);
    let mut batch = vec!["cat-paths", "repo", TOPIC, last];
    let mut blobs = vec!["cat-blobs", "repo", TOPIC, last];
    let mut requests = Vec::new();
    let mut ids = Vec::new();
    for row in listing.split(|&b| b == 0) {
        let Some((meta, name)) = std::str::from_utf8(row)
            .ok()
            .and_then(|s| s.split_once('\t'))
        else {
            continue;
        };
        let size = meta
            .split_ascii_whitespace()
            .nth(3)
            .and_then(|s| s.parse::<usize>().ok());
        if !matches!(size, Some(0..=131072))
            || name.contains(['\r', '\n'])
            || td_git::pack::RepoPath::new(name.as_bytes()).is_err()
        {
            continue;
        }
        batch.push(name);
        writeln!(requests, "{last}:{name}").unwrap();
        let id = meta.split_ascii_whitespace().nth(2).unwrap();
        blobs.push(id);
        writeln!(ids, "{id}").unwrap();
        if batch.len() == 36 {
            break;
        }
    }
    if !requests.is_empty() {
        let input = root.join("requests");
        std::fs::write(&input, requests).unwrap();
        let read = |dir: &Path| {
            let out = Command::new("git")
                .current_dir(dir)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["cat-file", "--batch"])
                .stdin(std::fs::File::open(&input).unwrap())
                .output()
                .unwrap();
            assert!(out.status.success());
            out.stdout
        };
        println!("  batch paths: {}", batch.len() - 4);
        let data = times.measure("cat-paths", || {
            if native {
                forge(&batch)
            } else {
                read(&repo)
            }
        });
        assert_eq!(data, read(source));
        std::fs::write(&input, ids).unwrap();
        let by_id = times.measure("cat-blobs", || {
            if native {
                forge(&blobs)
            } else {
                read(&repo)
            }
        });
        assert_eq!(by_id, data);
    }
    if let (Some(db), Some(before)) = (db.as_ref(), after_first) {
        let suffix = super::fetch_since(super::hold_fetch(db, root, TOPIC), last, first);
        assert_eq!(suffix.len() as u64, stored() - before);
        println!(
            "  negotiated fetch pack bytes (separate replay): {}",
            suffix.len()
        );
    }
}

#[test]
#[ignore = "set TD_FORGE_BENCH_REPO to compare release binaries"]
fn compare_git() {
    let Some(path) = std::env::var_os("TD_FORGE_BENCH_REPO") else {
        return;
    };
    let rounds = std::env::var_os("TD_FORGE_BENCH_ROUNDS")
        .map_or(3, |n| n.to_str().unwrap().parse::<usize>().unwrap());
    assert!((1..=31).contains(&rounds) && rounds % 2 == 1);
    let scratch = TempDir::new("forge-input").unwrap();
    let source = scratch.join("source");
    let path = Path::new(&path);
    assert!(path.is_absolute(), "TD_FORGE_BENCH_REPO must be absolute");
    let path = path.canonicalize().unwrap();
    let tip = git(&path, &["rev-parse", "--verify", "HEAD^{commit}"]);
    git(
        scratch.path(),
        &[
            "clone",
            "--bare",
            "--shared",
            "--no-tags",
            "--",
            path.to_str().unwrap(),
            "source",
        ],
    );
    let format = git(&source, &["rev-parse", "--show-object-format"]);
    let ids = ["~2", "~1", ""].map(|suffix| {
        git(
            &source,
            &["rev-parse", "--verify", &format!("{}{suffix}", tip.trim())],
        )
    });
    let tips = ids.each_ref().map(|s| s.trim());
    println!(
        "{} profile={} format={} tips={tips:?}",
        git(&source, &["--version"]).trim(),
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        format.trim()
    );
    let mut stock = Samples::default();
    let mut forge = Samples::default();
    for round in 0..rounds {
        for native in [round % 2 != 0, round % 2 == 0] {
            println!(
                "round {} {}",
                round + 1,
                if native { "td-forge" } else { "git" }
            );
            trial(
                &source,
                format.trim(),
                tips,
                native,
                if native { &mut forge } else { &mut stock },
            );
        }
    }
    let median = |v: &mut Vec<Duration>| {
        assert_eq!(v.len(), rounds);
        v.sort_unstable();
        v.get(rounds / 2).unwrap().as_secs_f64() * 1000.0
    };
    println!("operation git_ms forge_ms forge/git (median of {rounds})");
    for (op, samples) in &mut stock.0 {
        let git = median(samples);
        let td = median(forge.0.get_mut(op).unwrap());
        println!("{op} {git:.3} {td:.3} {:.2}x", td / git);
    }
}
