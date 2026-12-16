//! Opt-in wall clock comparison with the installed Git. See DESIGN.md.
use super::{git, git_run, packs, Database, TempDir, SERVER};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "../../src/workers.rs"]
mod workers;
use td_git::pack::{Error, Workers};

struct Trial {
    limit: Option<usize>,
    jobs: std::cell::Cell<usize>,
}

impl Workers for Trial {
    fn parallelism(&self, bytes: usize) -> usize {
        self.limit
            .unwrap_or_else(|| workers::Threads.parallelism(bytes))
    }

    fn run<T: Send>(&self, jobs: &mut [T], work: impl Fn(&mut T) + Sync) -> Result<(), Error> {
        self.jobs.set(jobs.len());
        workers::Threads.run(jobs, work)
    }
}

const BASE: &str = "refs/heads/base";
const TOPIC: &str = "refs/heads/work/topic";

fn hash(format: td_git::Format, data: &[u8]) -> td_git::pack::Id {
    use td_git::{pack::Id, Format};
    use td_primitives::sha::{sha1, Digest, Sha256};
    match format {
        Format::Sha1 => Id::Sha1(sha1(data)),
        Format::Sha256 => Id::Sha256(Sha256::digest(data)),
    }
}

pub(super) fn compare_threaded_index(tip: td_git::Tip<'_>, input: &[u8]) {
    let trial = Trial {
        limit: Some(2),
        jobs: std::cell::Cell::new(1),
    };
    let a = td_alloc::Alloc::UNLIMITED;
    let checked = tip.verify_with(&a, input, hash, &trial).unwrap();
    assert_eq!(trial.jobs.get(), 2);
    assert!(checked.objects().iter().any(|o| o.depth > 0));
    assert_eq!(
        checked.encode_index(&a).unwrap(),
        tip.index_pack(&a, input, hash).unwrap()
    );
}

struct Peak {
    wall: Duration,
    round: usize,
    stages: BTreeMap<String, Duration>,
}

#[derive(Default)]
struct Samples {
    wall: BTreeMap<&'static str, Vec<Duration>>,
    peaks: BTreeMap<&'static str, Peak>,
    stages: BTreeMap<(&'static str, String), Vec<Duration>>,
}

fn check_push(op: &str, output: &std::process::Output) {
    super::print_timings(&output.stderr);
    assert!(
        output.status.success(),
        "{op}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

impl Samples {
    fn push(&mut self, op: &'static str, send: impl FnOnce() -> std::process::Output) {
        let output = self.measure(op, send);
        check_push(op, &output);
        let mut stages = BTreeMap::new();
        for line in String::from_utf8_lossy(&output.stderr).lines() {
            let Some(rest) = line.strip_prefix("td-forge-stage ") else {
                continue;
            };
            let (name, time) = rest.strip_suffix(" us").unwrap().split_once(' ').unwrap();
            *stages.entry(name.to_owned()).or_insert(Duration::ZERO) +=
                Duration::from_micros(time.parse().unwrap());
        }
        self.record(op, stages);
    }

    fn record(&mut self, op: &'static str, stages: BTreeMap<String, Duration>) {
        for (name, elapsed) in &stages {
            self.stages
                .entry((op, name.clone()))
                .or_default()
                .push(*elapsed);
        }
        let samples = self.wall.get(op).unwrap();
        let wall = *samples.last().unwrap();
        if self.peaks.get(op).is_none_or(|peak| wall > peak.wall) {
            self.peaks.insert(
                op,
                Peak {
                    wall,
                    round: samples.len(),
                    stages,
                },
            );
        }
    }

    fn measure<T>(&mut self, op: &'static str, run: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let value = run();
        let elapsed = start.elapsed();
        self.wall.entry(op).or_default().push(elapsed);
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
    baseline: Option<&Path>,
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
        let mut cmd = Command::new(SERVER);
        cmd.env_clear();
        if !matches!(
            args.first().copied(),
            Some("init-public" | "verify-public" | "public-tree" | "public-file")
        ) {
            cmd.env("TD_FORGE_RUN", run);
        }
        let publishing = matches!(args.first().copied(), Some("publish" | "publish-queue"));
        if publishing || std::env::var_os("TD_FORGE_TIMINGS").is_some() {
            cmd.env("TD_FORGE_TIMINGS", "1");
        }
        let output = cmd
            .current_dir(root)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if publishing {
            assert!(String::from_utf8_lossy(&output.stderr)
                .lines()
                .any(|s| s.starts_with("td-forge-stage verify-suffix ")));
        }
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
        super::git_output(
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
        )
    };
    times.push("initial-push", || push(base, BASE));
    let stored = || {
        packs(root)
            .iter()
            .map(|p| p.metadata().unwrap().len())
            .sum::<u64>()
    };
    let initial = native.then(stored);
    if native && baseline.is_some() {
        let parts = packs(root);
        assert_eq!(parts.len(), 1);
        let mut bundle = File::create(root.join("main.bundle")).unwrap();
        writeln!(
            bundle,
            "# v3 git bundle\n@object-format={format}\n{base} {MAIN}\n"
        )
        .unwrap();
        std::io::copy(
            &mut File::open(parts.first().unwrap()).unwrap(),
            &mut bundle,
        )
        .unwrap();
    }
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
    times.push("first-push", || push(first, TOPIC));
    let after_first = native.then(stored);
    let report_storage = || {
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
    };
    let refs = times.measure("show-ref", || {
        if native {
            forge(&["show-ref", "repo"])
        } else {
            git(&repo, &["show-ref", "--heads"]).into_bytes()
        }
    });
    assert_eq!(refs, format!("{base} {BASE}\n{first} {TOPIC}\n").as_bytes());
    let Some(baseline) = baseline else {
        times.push("next-push", || push(last, TOPIC));
        report_storage();
        times.push("up-to-date-push", || push(last, TOPIC));
        let refs = if native {
            forge(&["fsck", "repo", TOPIC, last]);
            forge(&["show-ref", "repo"])
        } else {
            git(&repo, &["fsck", "--strict"]);
            git(&repo, &["show-ref", "--heads"]).into_bytes()
        };
        assert_eq!(refs, format!("{base} {BASE}\n{last} {TOPIC}\n").as_bytes());
        return;
    };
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
    times.push("next-push", || push(last, TOPIC));
    report_storage();
    times.push("up-to-date-push", || push(last, TOPIC));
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
    let range = format!("{base}..{last}");
    let linear = git(source, &["rev-list", "--merges", "-1", &range]).is_empty();
    let pin = if native && linear {
        let inbox = String::from_utf8(forge(&["inbox", "repo"])).unwrap();
        let row = inbox
            .lines()
            .find(|line| line.split_whitespace().nth(1) == Some(TOPIC))
            .unwrap();
        format!("{}:{last}", row.split_whitespace().next().unwrap())
    } else {
        String::new()
    };
    if linear {
        let common = times.measure("review-base", || {
            if native {
                forge(&["review-base", "repo", TOPIC, last, BASE, base])
            } else {
                git(&repo, &["merge-base", last, base]).into_bytes()
            }
        });
        assert_eq!(common, format!("{base}\n").as_bytes());
        let commits = times.measure("series", || {
            if native {
                forge(&["series", "repo", TOPIC, last, base])
            } else {
                super::git_series(&repo, base, last)
            }
        });
        assert_eq!(commits, super::git_series(source, base, last));
        const CANDIDATE: &str = "refs/heads/candidate";
        let candidate = times.measure("landing-series-ff", || {
            if native {
                forge(&["landing-series", "repo", TOPIC, &pin, BASE, base, last, WHO])
            } else {
                super::git_series(&repo, base, last)
            }
        });
        assert_eq!(candidate, commits);
        // Git names the advertised tip by a ref. Create it outside
        // the timing and remove it before the target advance.
        if !native {
            git(&repo, &["update-ref", CANDIDATE, last]);
        }
        let bundle = times.measure("landing-bundle-ff", || {
            if native {
                forge(&[
                    "landing-bundle",
                    "repo",
                    TOPIC,
                    &pin,
                    BASE,
                    base,
                    last,
                    WHO,
                    last,
                ])
            } else {
                super::git_bytes(
                    &repo,
                    &[
                        "bundle",
                        "create",
                        "--version=3",
                        "-",
                        &format!("^{base}"),
                        CANDIDATE,
                    ],
                )
            }
        });
        if !native {
            git(&repo, &["update-ref", "-d", CANDIDATE, last]);
        }
        println!("  candidate bundle bytes: {}", bundle.len());
        let path = root.join("candidate.bundle");
        fs::write(&path, &bundle).unwrap();
        let path = path.to_str().unwrap();
        git(
            root,
            &[
                "clone",
                "--bare",
                "--shared",
                "--no-tags",
                baseline.to_str().unwrap(),
                "worker",
            ],
        );
        let worker = root.join("worker");
        assert!(
            !super::git_output(&worker, &["cat-file", "-e", first], Path::new(""))
                .status
                .success()
        );
        git(&worker, &["bundle", "verify", path]);
        assert_eq!(
            git(&worker, &["bundle", "list-heads", path]),
            format!("{last} {CANDIDATE}\n")
        );
        let end = bundle.windows(2).position(|b| b == b"\n\n").unwrap();
        // A prerequisite subject can contain non-UTF-8 bytes.
        let header = bundle.get(..end).unwrap();
        let mut required = header
            .split(|&b| b == b'\n')
            .filter_map(|line| line.strip_prefix(b"-"));
        assert_eq!(
            required
                .next()
                .unwrap()
                .split(u8::is_ascii_whitespace)
                .next(),
            Some(base.as_bytes())
        );
        assert!(required.next().is_none());
        git(
            &worker,
            &[
                "fetch",
                "--no-auto-maintenance",
                "--no-tags",
                path,
                &format!("{CANDIDATE}:{CANDIDATE}"),
            ],
        );
        assert_eq!(git(&worker, &["rev-parse", CANDIDATE]).trim(), last);
        git(&worker, &["fsck", "--strict"]);
        let files = times.measure("diff-commit", || {
            if native {
                forge(&["diff-commit", "repo", TOPIC, last, first])
            } else {
                super::raw_commit(&repo, first)
            }
        });
        assert_eq!(files, super::raw_commit(source, first));
        let batch = times.measure("diff-series", || {
            if native {
                forge(&["diff-series", "repo", TOPIC, last, base])
            } else {
                super::git_diff_series(&repo, base, last)
            }
        });
        assert_eq!(batch, super::git_diff_series(source, base, last));
    }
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
    // Advance the target independently after the storage and fetch checks.
    // The temporary source borrows objects but owns the new commit.
    if linear {
        assert!(git(source, &["ls-tree", base, "--", SENTINEL]).is_empty());
        let blob = git_input(source, &["hash-object", "-w", "--stdin"], last.as_bytes());
        let tree = with_sentinel(source, first, blob.trim());
        let final_tree = with_sentinel(source, last, blob.trim());
        let target = git(
            source,
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                base,
                "-m",
                &format!("overlap fixture for {last}"),
            ],
        );
        let target = target.trim();
        check_push("advance target", &push(target, BASE));
        let common = times.measure("review-overlap", || {
            if native {
                forge(&["review-overlap", "repo", TOPIC, last, BASE, target])
            } else {
                git_overlap(&repo, last, target)
            }
        });
        assert_eq!(common, git_overlap(source, last, target));
        // The first step is already present. The second step must
        // carry the target-only sentinel into the resulting tree.
        let merge = |old: &str, new: &str| {
            git(
                &repo,
                &[
                    "merge-tree",
                    "--write-tree",
                    &format!("--merge-base={old}"),
                    target,
                    new,
                ],
            )
        };
        if !native {
            // Give each timed Git invocation the same warm object store.
            assert_eq!(merge(base, first), tree);
            assert_eq!(merge(first, last), final_tree);
        }
        let expected = format!("{first} {tree}{last} {final_tree}");
        let trees = times.measure("landing-trees", || {
            if native {
                forge(&["landing-trees", "repo", TOPIC, &pin, BASE, target, last])
            } else {
                format!(
                    "{first} {a}{last} {b}",
                    a = merge(base, first),
                    b = merge(first, last)
                )
                .into_bytes()
            }
        });
        assert_eq!(trees, expected.as_bytes());
        let changes = super::raw_diff(source, target, final_tree.trim());
        for op in ["landing-diff", "landing-diff-series"] {
            let per_step = op == "landing-diff-series";
            let diff = times.measure(op, || {
                if native {
                    return forge(&[op, "repo", TOPIC, &pin, BASE, target, last]);
                }
                let a = merge(base, first);
                let b = merge(first, last);
                if !per_step {
                    return super::raw_diff(&repo, target, b.trim());
                }
                let mut out = format!("{first}\0").into_bytes();
                out.extend(super::raw_diff(&repo, target, a.trim()));
                out.extend(format!("{last}\0").into_bytes());
                out.extend(super::raw_diff(&repo, a.trim(), b.trim()));
                out
            });
            if per_step {
                let mut expected = format!("{first}\0{last}\0").into_bytes();
                expected.extend_from_slice(&changes);
                assert_eq!(diff, expected);
            } else {
                assert_eq!(diff, changes);
            }
        }
        integration_trial(
            root,
            &repo,
            baseline,
            [base, last],
            native.then_some(pin.as_str()),
            &forge,
            times,
        );
    }
}

const WHO: &str = "Integrator <i@example.test> 1760000000 +0230";
const MAIN: &str = "refs/heads/main";

fn integration_trial(
    root: &Path,
    repo: &Path,
    baseline: &Path,
    [base, last]: [&str; 2],
    pin: Option<&str>,
    forge: &impl Fn(&[&str]) -> Vec<u8>,
    times: &mut Samples,
) {
    let destination = |name: &str| {
        let remote = root.join(name);
        let dest = remote.to_str().unwrap();
        git(
            root,
            &[
                "clone",
                "--bare",
                "--local",
                baseline.to_str().unwrap(),
                dest,
            ],
        );
        git(&remote, &["update-ref", MAIN, base]);
        git(&remote, &["symbolic-ref", "HEAD", MAIN]);
        git(&remote, &["update-ref", "-d", BASE, base]);
        assert!(
            !super::git_output(&remote, &["cat-file", "-e", last], Path::new(""))
                .status
                .success()
        );
        remote
    };
    let verify = |remote: &Path| {
        assert_eq!(git(remote, &["show-ref"]), format!("{last} {MAIN}\n"));
        git(remote, &["fsck", "--strict"]);
    };
    const DIRECT: &str = "peer";
    const TRIALS: &[(&str, &str, bool)] = &[
        ("publish-ff", DIRECT, false),
        ("publish-queue-ff", "queue", true),
    ];
    let Some(pin) = pin else {
        git(repo, &["update-ref", MAIN, base]);
        times.measure("land-ff", || git(repo, &["update-ref", MAIN, last, base]));
        assert_eq!(git(repo, &["rev-parse", MAIN]).trim(), last);
        for &(op, name, _) in TRIALS {
            let remote = destination(name);
            let dest = remote.to_str().unwrap();
            times.measure(op, || {
                git(
                    repo,
                    &[
                        "-c",
                        "protocol.version=0",
                        "push",
                        "--thin",
                        dest,
                        &format!("{MAIN}:{MAIN}"),
                    ],
                );
                assert_eq!(
                    git(repo, &["-c", "protocol.version=0", "ls-remote", dest, MAIN]),
                    format!("{last}\t{MAIN}\n")
                );
            });
            verify(&remote);
        }
        let remote = root.join(DIRECT);
        public_trial(root, baseline, &remote, last, None, forge, times);
        return;
    };
    let bundle = root.join("main.bundle");
    forge(&["update-refs", "repo", MAIN, "-", bundle.to_str().unwrap()]);
    let suite = "a".repeat(64);
    let evidence = "b".repeat(64);
    forge(&["protect-main", "repo", base, "0", "topic", &suite]);
    let prepared = String::from_utf8(forge(&[
        "prepare", "repo", TOPIC, pin, base, last, WHO, "0",
    ]))
    .unwrap();
    let fields: Vec<_> = prepared.split_whitespace().collect();
    let [_, ticket, from, through, against, result, _, _, _, _, _, context]: &[&str; 12] =
        fields.as_slice().try_into().unwrap();
    assert_eq!(
        [*from, *through, *against, *result],
        [base, last, base, last]
    );
    forge(&["start-check", "repo", TOPIC, pin, context, "0"]);
    forge(&[
        "finish-check",
        "repo",
        TOPIC,
        pin,
        context,
        "1",
        "pass",
        &evidence,
    ]);
    forge(&["approve", "repo", ticket, last, "1", &evidence]);
    let count = packs(root).len();
    times.measure("land-ff", || forge(&["land", "repo", ticket, last]));
    assert!(String::from_utf8(forge(&["show-ref", "repo"]))
        .unwrap()
        .lines()
        .any(|l| l == format!("{last} {MAIN}")));
    assert_eq!(count, packs(root).len());
    forge(&["fsck", "repo", MAIN, last]);
    let recv = super::receiver();
    for &(op, name, queued) in TRIALS {
        let remote = destination(name);
        let dest = remote.to_str().unwrap();
        forge(&[
            "add-mirror",
            "repo",
            name,
            ticket,
            last,
            base,
            "--",
            &recv,
            dest,
        ]);
        times.measure(op, || {
            if queued {
                return forge(&["publish-queue", "repo", name, "--", &recv, dest]);
            }
            forge(&[
                "publish", "repo", name, ticket, last, "0", "--", &recv, dest,
            ])
        });
        let status = String::from_utf8(forge(&["mirror-status", "repo", name])).unwrap();
        assert!(status.starts_with(&format!("{name} current ")));
        assert!(status.contains(&format!(" {last} 0 - - 1 ")));
        verify(&remote);
    }
    let remote = root.join(DIRECT);
    public_trial(root, baseline, &remote, last, Some(ticket), forge, times);
}

// Use the same clients, baseline objects and refspec on both sides.
// Keep preparation and verification outside the measured interval.
fn parallel_reads(
    root: &Path,
    baseline: &Path,
    url: &str,
    upload: &str,
    last: &str,
    times: &mut Samples,
) {
    let Some(raw) = std::env::var_os("TD_FORGE_BENCH_CLIENTS") else {
        return;
    };
    let clients = raw.to_str().unwrap().parse::<usize>().unwrap();
    assert!((1..=16).contains(&clients));
    let fetch = format!("+{MAIN}:{MAIN}");
    let version = "protocol.version=0";
    println!("  public readers={clients} protocol=0");
    for (op, clone) in [("clone-batch", true), ("fetch-batch", false)] {
        let readers: Vec<_> = (0..clients)
            .map(|i| root.join(format!("{op}-{i}")))
            .collect();
        if !clone {
            for reader in &readers {
                git(
                    root,
                    &[
                        "clone",
                        "--bare",
                        "--local",
                        baseline.to_str().unwrap(),
                        reader.to_str().unwrap(),
                    ],
                );
                git(reader, &["branch", "-m", "main"]);
            }
        }
        let barrier = std::sync::RwLock::new(());
        let latency = std::thread::scope(|scope| {
            let run = |reader: &std::path::PathBuf| {
                drop(barrier.read().unwrap());
                let start = Instant::now();
                if clone {
                    git(
                        root,
                        &[
                            "-c",
                            version,
                            "clone",
                            "--bare",
                            "--no-local",
                            "--single-branch",
                            upload,
                            url,
                            reader.to_str().unwrap(),
                        ],
                    );
                } else {
                    git(
                        reader,
                        &[
                            "-c",
                            version,
                            "fetch",
                            "--no-auto-maintenance",
                            "--no-tags",
                            upload,
                            url,
                            &fetch,
                        ],
                    );
                }
                start.elapsed()
            };
            times.measure(op, || {
                let hold = barrier.write().unwrap();
                let tasks: Vec<_> = readers
                    .iter()
                    .map(|reader| scope.spawn(move || run(reader)))
                    .collect();
                drop(hold);
                tasks
                    .into_iter()
                    .map(|t| t.join().unwrap())
                    .collect::<Vec<_>>()
            })
        });
        let slowest = latency.iter().max().unwrap();
        let elapsed = times.wall.get(op).unwrap().last().unwrap().as_secs_f64();
        println!(
            "    {:.1} ops/s, slowest client {:.3} ms",
            clients as f64 / elapsed,
            slowest.as_secs_f64() * 1000.0
        );
        for reader in readers {
            assert_eq!(git(&reader, &["show-ref"]), format!("{last} {MAIN}\n"));
            assert_eq!(git(&reader, &["symbolic-ref", "HEAD"]), format!("{MAIN}\n"));
            git(&reader, &["fsck", "--strict"]);
        }
    }
}

fn public_trial(
    root: &Path,
    baseline: &Path,
    remote: &Path,
    last: &str,
    ticket: Option<&str>,
    forge: &impl Fn(&[&str]) -> Vec<u8>,
    times: &mut Samples,
) {
    let site = root.join("site");
    let (dest, upload) = if let Some(ticket) = ticket {
        forge(&["init-public", "site"]);
        times.measure("public-install", || {
            forge(&["publish-public", "repo", ticket, last, "-", "site"])
        });
        forge(&["verify-public", "site", last]);
        (
            site.as_path(),
            r#"--upload-pack="$TD_FORGE_TEST" upload-public"#,
        )
    } else {
        (remote, "--upload-pack=git-upload-pack")
    };
    let url = format!("file://{}", dest.display());
    parallel_reads(root, baseline, &url, upload, last, times);
    times.measure("public-clone", || {
        git(
            root,
            &[
                "-c",
                "protocol.version=0",
                "clone",
                "--bare",
                "--no-local",
                "--single-branch",
                upload,
                &url,
                "reader.git",
            ],
        )
    });
    let reader = root.join("reader.git");
    assert_eq!(git(&reader, &["show-ref"]), format!("{last} {MAIN}\n"));
    assert_eq!(git(&reader, &["symbolic-ref", "HEAD"]), format!("{MAIN}\n"));
    git(&reader, &["fsck", "--strict"]);
    let tree = times.measure("public-tree", || {
        if ticket.is_some() {
            forge(&["public-tree", "site", last])
        } else {
            super::git_bytes(remote, &["ls-tree", "-z", last])
        }
    });
    assert_eq!(tree, super::git_bytes(&reader, &["ls-tree", "-z", last]));
    if let Ok(path) = std::env::var("TD_FORGE_BENCH_PATH") {
        let spec = format!("{last}:{path}");
        let file = times.measure("public-file", || {
            if ticket.is_some() {
                forge(&["public-file", "site", last, &path])
            } else {
                super::git_bytes(remote, &["cat-file", "blob", &spec])
            }
        });
        assert_eq!(
            file,
            super::git_bytes(&reader, &["cat-file", "blob", &spec])
        );
    }
}

const SENTINEL: &str = ".td-forge-landing-benchmark";

fn with_sentinel(source: &Path, rev: &str, blob: &str) -> String {
    assert!(git(source, &["ls-tree", rev, "--", SENTINEL]).is_empty());
    let mut entries = super::git_bytes(source, &["ls-tree", "-z", rev]);
    entries.extend_from_slice(format!("100644 blob {blob}\t{SENTINEL}\0").as_bytes());
    git_input(source, &["mktree", "-z"], &entries)
}

fn git_input(source: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = super::git_command(source, Path::new(""))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

fn git_overlap(repo: &Path, topic: &str, target: &str) -> Vec<u8> {
    use std::collections::BTreeSet;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let base = git(repo, &["merge-base", topic, target]);
    let changed = |tip| {
        super::git_bytes(
            repo,
            &[
                "diff-tree",
                "--name-only",
                "--no-commit-id",
                "--no-renames",
                "-r",
                "-z",
                base.trim(),
                tip,
            ],
        )
    };
    let bytes = changed(target);
    let mut names = BTreeSet::new();
    let mut directories = BTreeSet::new();
    for name in bytes.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let path = Path::new(OsStr::from_bytes(name));
        names.insert(path);
        directories.extend(path.ancestors().skip(1));
    }
    let mut result = Vec::new();
    for name in changed(topic).split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let path = Path::new(OsStr::from_bytes(name));
        if directories.contains(path) || path.ancestors().any(|p| names.contains(p)) {
            result.extend_from_slice(name);
            result.push(0);
        }
    }
    result
}

fn with_source(run: impl FnOnce(&Path, &str, [&str; 3], usize)) {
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
    run(&source, format.trim(), tips, rounds);
}

// Keep key exchange and network latency out of both sides.
#[test]
#[ignore = "set TD_FORGE_BENCH_REPO to compare forced Git commands"]
fn compare_ssh() {
    with_source(|source, format, [base, first, last], rounds| {
        let seed = TempDir::new("forge-ssh-input").unwrap();
        let bundle = seed.join("main.bundle");
        let main = "refs/heads/main";
        git(source, &["update-ref", main, base]);
        git(
            source,
            &["bundle", "create", bundle.to_str().unwrap(), main],
        );
        let mut stock = Samples::default();
        let mut forge = Samples::default();
        for round in 0..rounds {
            for native in [round % 2 != 0, round % 2 == 0] {
                let samples = if native { &mut forge } else { &mut stock };
                let scratch = TempDir::new("forge-ssh").unwrap();
                let repo = scratch.join("repo");
                let db = native.then(Database::start);
                let run = db.as_ref().map_or(Path::new(""), Database::run);
                let mut grant = String::new();
                let url = if native {
                    let operator = |args: &[&str]| {
                        let result = Command::new(SERVER)
                            .current_dir(scratch.path())
                            .env("TD_FORGE_RUN", run)
                            .args(args)
                            .output()
                            .unwrap();
                        assert!(
                            result.status.success(),
                            "{args:?} {}",
                            String::from_utf8_lossy(&result.stderr)
                        );
                        result.stdout
                    };
                    operator(&["init", "repo", format]);
                    operator(&["update-refs", "repo", main, "-", bundle.to_str().unwrap()]);
                    operator(&[
                        "protect-main",
                        "repo",
                        base,
                        "0",
                        "candidate",
                        &"a".repeat(64),
                    ]);
                    operator(&[
                        "set-agent",
                        "repo",
                        "alpha",
                        "0",
                        TOPIC,
                        if format == "sha1" {
                            "trusted-sha1"
                        } else {
                            "write"
                        },
                    ]);
                    let agents = operator(&["agents", "repo"]);
                    grant = std::str::from_utf8(&agents)
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_owned();
                    "host:td.git".to_owned()
                } else {
                    git(
                        scratch.path(),
                        &["clone", "--bare", bundle.to_str().unwrap(), "repo"],
                    );
                    git(&repo, &["symbolic-ref", "HEAD", main]);
                    format!("file://{}", repo.display())
                };
                let remote = |args: &[&str]| {
                    let output = super::channel(source, run, &repo, &grant)
                        .args(["-c", "protocol.version=0"])
                        .args(args)
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "{args:?} {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    output.stdout
                };
                let clone = scratch.join("clone");
                samples.measure("clone-main", || {
                    remote(&["clone", "--no-checkout", &url, clone.to_str().unwrap()])
                });
                assert_eq!(git(&clone, &["rev-parse", "HEAD"]).trim(), base);
                for (op, tip) in [("create", first), ("advance", last), ("up-to-date", last)] {
                    samples.measure(op, || remote(&["push", &url, &format!("{tip}:{TOPIC}")]));
                }
                let url = if native { format!("{url}/topic") } else { url };
                samples.measure("fetch-topic", || {
                    remote(&["-C", clone.to_str().unwrap(), "fetch", &url, TOPIC])
                });
                assert_eq!(git(&clone, &["rev-parse", "FETCH_HEAD"]).trim(), last);
                git(&clone, &["fsck", "--strict"]);
            }
        }
        println!("operation git_ms forge_ms forge/git (median of {rounds})");
        for (op, samples) in &mut stock.wall {
            let git = median(samples, rounds);
            let td = median(forge.wall.get_mut(op).unwrap(), rounds);
            println!("{op} {git:.3} {td:.3} {:.2}x", td / git);
        }
    })
}

fn milliseconds(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

fn p95(sorted: &[Duration]) -> f64 {
    milliseconds(*sorted.get((95 * sorted.len()).div_ceil(100) - 1).unwrap())
}

#[test]
fn slowest_push_keeps_its_own_stage_breakdown() {
    let mut samples = Samples::default();
    for (wall, sync) in [(3, 2), (8, 1), (5, 4)] {
        samples
            .wall
            .entry("push")
            .or_default()
            .push(Duration::from_millis(wall));
        samples.record(
            "push",
            BTreeMap::from([("sync".to_owned(), Duration::from_millis(sync))]),
        );
    }
    let peak = samples.peaks.get("push").unwrap();
    assert_eq!(peak.round, 2);
    assert_eq!(peak.wall, Duration::from_millis(8));
    assert_eq!(peak.stages.get("sync"), Some(&Duration::from_millis(1)));
    let series: Vec<_> = (1..=21).map(Duration::from_millis).collect();
    assert_eq!(p95(&series), 20.0);
}

fn median(v: &mut [Duration], rounds: usize) -> f64 {
    assert_eq!(v.len(), rounds);
    v.sort_unstable();
    v.get(rounds / 2).unwrap().as_secs_f64() * 1000.0
}

#[test]
#[ignore = "set TD_FORGE_BENCH_REPO to compare release binaries"]
fn compare_git() {
    compare(true);
}

#[test]
#[ignore = "set TD_FORGE_BENCH_REPO to compare topic pushes"]
fn compare_push() {
    compare(false);
}

fn compare(full: bool) {
    with_source(|source, format, tips, rounds| {
        let seed = full.then(|| TempDir::new("forge-baseline").unwrap());
        let baseline = seed.as_ref().map(TempDir::path);
        let [base, _, _] = tips;
        if let Some(baseline) = baseline {
            git(
                baseline,
                &[
                    "init",
                    "--bare",
                    "-b",
                    "base",
                    &format!("--object-format={format}"),
                ],
            );
            git(
                source,
                &[
                    "push",
                    baseline.to_str().unwrap(),
                    &format!("{base}:{BASE}"),
                ],
            );
        }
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
                    source,
                    baseline,
                    format,
                    tips,
                    native,
                    if native { &mut forge } else { &mut stock },
                );
            }
        }
        println!("operation git_ms forge_ms forge/git (median of {rounds})");
        for (op, samples) in &mut stock.wall {
            let git = median(samples, rounds);
            let td = median(forge.wall.get_mut(op).unwrap(), rounds);
            println!("{op} {git:.3} {td:.3} {:.2}x", td / git);
        }
        for (op, peak) in &forge.peaks {
            let git = stock.peaks.get(op).unwrap();
            println!(
                "slowest {op} git {:.3} ms round {} forge {:.3} ms round {}",
                milliseconds(git.wall),
                git.round,
                milliseconds(peak.wall),
                peak.round
            );
            // These wall samples were sorted by median above.
            if rounds >= 21 {
                println!(
                    "p95 {op} git {:.3} ms forge {:.3} ms",
                    p95(stock.wall.get(op).unwrap()),
                    p95(forge.wall.get(op).unwrap())
                );
            }
            for (name, d) in &peak.stages {
                println!("slowest-stage {op} {name} {:.3} ms", milliseconds(*d));
            }
        }
        for ((op, name), samples) in &mut forge.stages {
            if samples.len() == rounds {
                println!("stage {op} {name} {:.3} ms", median(samples, rounds));
            }
        }
        if let Some(samples) = forge.wall.get_mut("public-install") {
            let install = median(samples, rounds);
            println!("public installation median {install:.3} ms");
        }
    });
}

#[test]
#[ignore = "set TD_FORGE_BENCH_REPO to compare pack indexing"]
fn compare_index() {
    with_source(|source, format, [base, _, _], rounds| {
        print!("{}", git(source, &["--version", "--build-options"]));
        let root = TempDir::new("forge-index").unwrap();
        git(
            root.path(),
            &["init", "--bare", &format!("--object-format={format}")],
        );
        let input = root.join("input.pack");
        let mut packer = super::git_command(source, Path::new(""))
            .args([
                "pack-objects",
                "-q",
                "--stdout",
                "--revs",
                "--delta-base-offset",
            ])
            .stdin(Stdio::piped())
            .stdout(File::create_new(&input).unwrap())
            .spawn()
            .unwrap();
        writeln!(packer.stdin.take().unwrap(), "{base}").unwrap();
        assert!(packer.wait().unwrap().success());
        let bytes = input.metadata().unwrap().len();
        assert!(bytes <= td_git::pack::MAX_PACK as u64, "pack too large");
        println!("input pack bytes: {bytes}");
        index_trials(root.path(), format, base, rounds);
    });
}

fn index_trials(root: &Path, format: &str, base: &str, rounds: usize) {
    use td_git::{Format, Tip};

    let format = [Format::Sha1, Format::Sha256]
        .into_iter()
        .find(|f| f.name() == format)
        .unwrap();
    let tip = Tip::from_ref(format, base, BASE).unwrap();
    let a = td_alloc::Alloc::UNLIMITED;
    let mut times = Samples::default();
    let mut order = vec![
        ("git", None),
        ("td-git", None),
        ("git-single", Some(1)),
        ("td-git-single", Some(1)),
    ];
    if std::env::var_os("TD_FORGE_BENCH_SCALE").as_deref() == Some(std::ffi::OsStr::new("1")) {
        order.extend([
            ("git-2", Some(2)),
            ("td-git-2", Some(2)),
            ("git-4", Some(4)),
            ("td-git-4", Some(4)),
            ("git-8", Some(8)),
            ("td-git-8", Some(8)),
        ]);
    }
    let mut jobs = BTreeMap::new();
    let output = root.join("result.idx");
    let mut expected = None;
    for round in 0..rounds {
        println!("round {}", round + 1);
        for &(op, limit) in &order {
            let trial = Trial {
                limit,
                jobs: std::cell::Cell::new(1),
            };
            times.measure(op, || {
                if op.starts_with("td-git") {
                    let pack = fs::read(root.join("input.pack")).unwrap();
                    let index = if limit == Some(1) {
                        tip.index_pack(&a, &pack, hash).unwrap()
                    } else {
                        tip.verify_with(&a, &pack, hash, &trial)
                            .unwrap()
                            .encode_index(&a)
                            .unwrap()
                    };
                    let mut file = File::create_new(&output).unwrap();
                    file.write_all(&index).unwrap();
                    file.sync_all().unwrap();
                } else {
                    let mut args = vec![
                        "index-pack",
                        "--strict",
                        "--no-rev-index",
                        "--index-version=2",
                    ];
                    let flag;
                    if let Some(n) = limit {
                        flag = format!("--threads={n}");
                        args.push(&flag);
                    }
                    args.extend(["-o", "result.idx", "input.pack"]);
                    git(root, &args);
                }
            });
            if op.starts_with("td-git") {
                let n = trial.jobs.get();
                let (low, high) = jobs.entry(op).or_insert((n, n));
                *low = (*low).min(n);
                *high = (*high).max(n);
            }
            let index = fs::read(&output).unwrap();
            if let Some(want) = &expected {
                assert!(want == &index, "{op} index differs from Git");
            } else {
                expected = Some(index);
            }
            fs::remove_file(&output).unwrap();
        }
        order.rotate_left(2);
        for pair in order.as_chunks_mut::<2>().0 {
            pair.reverse();
        }
    }
    println!("index-pack median of {rounds} in ms");
    println!("mode git_ms td_git_ms td/git td_jobs");
    for (mode, op, native) in [
        ("default", "git", "td-git"),
        ("single", "git-single", "td-git-single"),
        ("2", "git-2", "td-git-2"),
        ("4", "git-4", "td-git-4"),
        ("8", "git-8", "td-git-8"),
    ] {
        if let Some(samples) = times.wall.get_mut(op) {
            let git = median(samples, rounds);
            let td = median(times.wall.get_mut(native).unwrap(), rounds);
            let (low, high) = jobs.get(native).unwrap();
            println!("{mode} {git:.3} {td:.3} {:.2} {low}-{high}", td / git);
        }
    }
}
