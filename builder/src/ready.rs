//! ready — `td-builder ready`: the gate an agent runs before pushing a
//! branch. Readiness lives in the branch rather than in a flag somebody sets
//! (AGENTS.md), so this reads it back out of the branch: the record every
//! commit not yet on the base has to carry and, without `--record-only`,
//! the bounded checks over the committed diff, which the
//! forge runs too. Landing replays those commits one at a time, so the record
//! is per commit — a branch-wide claim would say nothing about an earlier
//! commit that lands as the tip of its own branch. For the same reason each
//! commit answers for AGENTS.md's word budget.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::affected;

#[path = "../../td-review/src/reviewer.rs"]
mod reviewer;

const HELP: &str = "\
usage: td-builder ready [options]

  Gate a branch before pushing it: verify that the tree is clean and
  every commit not yet on the base carries its record (DEVELOPMENT.md,
  `Commit messages`), and refuse a branch that grows AGENTS.md past its word
  budget. Without --record-only, also run the bounded checks over the
  committed diff here, as the forge does.
  First remove the build folders of idle worktrees whose work landed
  (BUILD-CACHE.md, `Build folders of landed worktrees`).

options:
  --base <ref>    base to land on (default: origin/main, falling back to main)
  --record-only   scan the record only; do not run the checks. This is
                  the normal step before a push: the forge runs the
                  checks (DEVELOPMENT.md, `Ready`)
  --all           run every check, as if each tracked file had changed
  --forge         a forge guest's run (needs TD_CHECK_FORGE=1): answer
                  no check from a writable journal, memo or tool slot, and
                  write the per-check manifest to the pipe on standard
                  input (CHECKS.md, `Forge mode`)
  -h, --help      this text
";

/// AGENTS.md is loaded on every task, and each landing that appends a
/// qualifier to it makes every later task read it. A branch that leaves it
/// past this many words, and longer than it found it, moves detail to the
/// document that owns it.
const AGENTS_WORD_BUDGET: usize = 2300;

/// Whether a branch that took AGENTS.md from `fork` words to `head` breaks
/// the budget. Only growth counts: a file two replays carried over budget
/// blocks no branch that leaves it alone, trims it or fixes a typo in it.
fn grows_over_budget(head: usize, fork: usize) -> bool {
    head > AGENTS_WORD_BUDGET && head > fork
}

/// AGENTS.md's words at `rev`, 0 where it has none, or why they cannot be
/// counted. A symlink's blob is its target's name, a word or so whatever the
/// file it names holds, so it is refused rather than counted.
fn agents_words(root: &Path, rev: &str) -> Result<usize, &'static str> {
    let listing =
        git_try(root, &["ls-tree", rev, "--", "AGENTS.md"]).ok_or("git could not list it")?;
    let mut fields = listing.split_whitespace();
    let (Some(mode), Some(_), Some(oid)) = (fields.next(), fields.next(), fields.next()) else {
        // Absent is an empty listing; anything else is a line not understood.
        return if listing.trim().is_empty() {
            Ok(0)
        } else {
            Err("git listed it in a form not understood")
        };
    };
    if mode != "100644" && mode != "100755" {
        return Err("it is not a regular file, so its words cannot be counted");
    }
    let text = git_try(root, &["cat-file", "blob", oid]).ok_or("git could not read it")?;
    Ok(text.split_whitespace().count())
}

/// Whether any of `commits` breaks AGENTS.md's budget against where the
/// branch forked from `base`, saying which and why. Each commit answers, not
/// only HEAD: an earlier commit may land as the tip of its own branch, so a
/// later trim does not cover an earlier growth. What git cannot report fails: a gate
/// may not take silence for a pass.
fn agents_budget_fails(root: &Path, base: &str, commits: &[&str]) -> bool {
    let Some(fork) = git_try(root, &["merge-base", base, "HEAD"]) else {
        println!("  AGENTS.md: no merge base with {base} to measure its budget from");
        return true;
    };
    let start = match agents_words(root, fork.trim()) {
        Ok(words) => words,
        Err(why) => {
            println!("  AGENTS.md at the merge base: {why}");
            return true;
        }
    };
    let mut fails = false;
    for oid in commits {
        let short = oid.get(..8).unwrap_or(oid);
        match agents_words(root, oid) {
            Ok(words) if grows_over_budget(words, start) => {
                println!(
                    "  {short}: AGENTS.md grows from {start} to {words} words, over its budget \
                     of {AGENTS_WORD_BUDGET} — move detail to the document that owns it \
                     (AGENTS.md, opening)"
                );
                fails = true;
            }
            Ok(_) => {}
            Err(why) => {
                println!("  {short}: AGENTS.md: {why}");
                fails = true;
            }
        }
    }
    fails
}

/// The file with the paths that need the owner's own approval
/// (td-forge/DESIGN.md, "Approval by the policy").
const LANDING_POLICY: &str = "auto-land.policy";

/// Whether the branch removes or renames what `auto-land.policy` keeps for
/// the owner and leaves its old name in the list: the forge would then no
/// longer ask the owner about the new one. As it reads the list, a name that
/// is gone does no harm, so this is said of the branch that does it only.
fn kept_paths_fail(root: &Path, base: &str) -> bool {
    let list = |rev: &str| git_try(root, &["ls-tree", "-r", "-z", "--format=%(path)", rev]);
    let fork = git_try(root, &["merge-base", base, "HEAD"]);
    let (Some(old), Some(new)) = (fork.and_then(|fork| list(fork.trim())), list("HEAD")) else {
        println!("  {LANDING_POLICY}: git could not list what the branch changes");
        return true;
    };
    if !new.split('\0').any(|path| path == LANDING_POLICY) {
        return false;
    }
    let Some(policy) = git_try(root, &["cat-file", "blob", "HEAD:auto-land.policy"]) else {
        println!("  {LANDING_POLICY}: git could not read it");
        return true;
    };
    let mut fails = false;
    for entry in policy.lines().filter_map(|line| line.strip_prefix("keep ")) {
        let has = |paths: &str| {
            paths.split('\0').any(|path| match entry.strip_suffix('/') {
                Some(_) => path.starts_with(entry),
                None => path == entry,
            })
        };
        if has(&old) && !has(&new) {
            println!(
                "  {LANDING_POLICY} keeps {entry} for the owner, and this branch removes or \
                 renames it — put its new name there, or take it out"
            );
            fails = true;
        }
    }
    fails
}

use reviewer::problem;

/// git's stdout, or `None` if it failed. A gate may not read a failed query as
/// an empty answer: that is how "rev-list broke" becomes "nothing to land".
fn git_try(root: &Path, args: &[&str]) -> Option<String> {
    match Command::new("git").args(args).current_dir(root).output() {
        Ok(o) if o.status.success() => Some(String::from_utf8_lossy(&o.stdout).to_string()),
        _ => None,
    }
}

fn git_out(root: &Path, args: &[&str]) -> String {
    git_try(root, args).unwrap_or_default()
}

fn current_branch(root: &Path) -> String {
    let b = git_out(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .trim()
        .to_string();
    if b.is_empty() {
        "HEAD".to_string()
    } else {
        b
    }
}

pub fn main(
    args: &[String],
    hosted: bool,
    forward: impl FnOnce(&[String]) -> ExitCode,
) -> ExitCode {
    // A check host's client has done it, and a forge guest has one checkout.
    let elsewhere = ["-h", "--help", "--forge"];
    if !hosted && !args.iter().any(|arg| elsewhere.contains(&arg.as_str())) {
        affected::automatic_landed_gc(&affected::resolve_root());
    }
    run_at(affected::resolve_root(), args, hosted, |request| {
        affected::automatic_cache_gc(&affected::resolve_root());
        forward(request)
    })
}

fn run_at(
    root: PathBuf,
    args: &[String],
    hosted: bool,
    forward: impl FnOnce(&[String]) -> ExitCode,
) -> ExitCode {
    let mut base = "origin/main".to_string();
    let mut record_only = false;
    let mut forge = false;

    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--base" => {
                i += 1;
                match args.get(i) {
                    Some(v) => base = v.clone(),
                    None => {
                        eprintln!("ready: --base needs a ref");
                        return ExitCode::from(2);
                    }
                }
            }
            "--record-only" => record_only = true,
            // The gate reads it.
            "--all" => {}
            "--forge" => forge = true,
            "-h" | "--help" => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("ready: unknown arg '{other}'");
                eprint!("{HELP}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    // The fallback affected-checks makes, for the same reason: a clone without
    // an `origin` still has a main to measure against.
    if !affected::git_ok(
        &root,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    ) {
        if base == "origin/main"
            && affected::git_ok(&root, &["rev-parse", "--verify", "main^{commit}"])
        {
            base = "main".to_string();
        } else {
            eprintln!("ready: base ref '{base}' is not available");
            return ExitCode::from(2);
        }
    }

    if let Some(refusal) = affected::forge_refuse_flag(forge) {
        eprintln!("{refusal}");
        return ExitCode::from(2);
    }
    if !forge || hosted {
        return gate(&root, args, hosted, forward, base, record_only, forge);
    }
    let Some(against) = affected::forge_against(&root, &base) else {
        eprintln!("ready: --forge: git cannot name the commit {base} is");
        return ExitCode::from(2);
    };
    affected::forge_run(&root, &against, || {
        gate(&root, args, hosted, forward, base, record_only, forge)
    })
}

/// The branch gate proper, once the base resolves.
fn gate(
    root: &Path,
    args: &[String],
    hosted: bool,
    forward: impl FnOnce(&[String]) -> ExitCode,
    base: String,
    record_only: bool,
    forge: bool,
) -> ExitCode {
    // The tree is read BEFORE the commit count: an empty branch with edits in
    // it is the "forgot to commit" case, and "nothing to land" is the one
    // answer that helps nobody.
    // `--untracked-files=all` because `status.showUntrackedFiles=no` in anyone's
    // config would otherwise hide the very files this is here to catch, and it
    // expands directories the default collapses to one entry. `-z` because
    // porcelain v1 QUOTES a path with a space in it, and a quoted path is not
    // the path `blocking_untracked` would be asked about.
    let Some(status) = git_try(
        &root,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    ) else {
        eprintln!("ready: git status failed — refusing to guess at a clean tree");
        return ExitCode::from(2);
    };
    // `-z` entries are `XY <path>`. A rename adds a bare second path with no
    // status prefix; this drops it as the continuation it is, except for the
    // rare source path whose third byte is a space, which counts as one more
    // dirty entry — an over-count, which fails closed.
    let entries: Vec<&str> = status
        .split('\0')
        .filter(|e| e.len() > 3 && e.get(2..3) == Some(" "))
        .collect();
    let dirty = entries.iter().filter(|l| !l.starts_with("??")).count();
    // Untracked files are not in any commit and `--committed-only` cannot see
    // them, but a compile CAN: a module the branch references and nobody staged
    // makes the checks pass on a tree that will never exist anywhere else. Only
    // the ones that route to a check block; scratch files are a note.
    let untracked: Vec<&str> = entries
        .iter()
        .filter_map(|l| l.strip_prefix("?? "))
        .collect();
    let blocking: Vec<&str> = affected::blocking_untracked(&root, &untracked);

    let Some(rev_list) = git_try(&root, &["rev-list", "--reverse", &format!("{base}..HEAD")])
    else {
        eprintln!("ready: git rev-list {base}..HEAD failed");
        return ExitCode::from(2);
    };
    let commits: Vec<&str> = rev_list.lines().collect();

    // Only reported: landing replays onto the base. Nothing here fetches —
    // that is the agent's call.
    let behind = git_try(&root, &["rev-list", "--count", &format!("HEAD..{base}")])
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let all = args.iter().any(|arg| arg == "--all");
    if commits.is_empty() && dirty == 0 && blocking.is_empty() && !all {
        println!("ready: no commits over {base} — nothing to land");
        return ExitCode::SUCCESS;
    }

    let branch = current_branch(&root);
    println!("ready: {} commit(s) over {base} on {branch}", commits.len());

    // The forge asks for every check only of main, which has landed as it is.
    let landed = forge && all;
    let mut unready = 0usize;
    for oid in commits.iter().filter(|_| !landed) {
        let short = oid.get(..8).unwrap_or(oid);
        // Parents and message in one query, NUL-separated: a body cannot contain
        // a NUL, so nothing a committer writes can move the boundary.
        // The encoding is pinned for the reason td-review pins it: the record
        // is read out of the bytes the commit carries, not out of whatever
        // `i18n.logOutputEncoding` asks for.
        let raw = git_try(
            &root,
            &[
                "-c",
                "i18n.logOutputEncoding=UTF-8",
                "show",
                "-s",
                "--format=%P%x00%B",
                oid,
            ],
        );
        let Some((parents, message)) = raw.as_deref().and_then(|r| r.split_once('\0')) else {
            unready += 1;
            println!("  {short}  (could not be read)");
            continue;
        };
        let subject = message.lines().next().unwrap_or_default();
        let mut probs: Vec<&str> = problem(message).into_iter().collect();
        if parents.split_whitespace().count() > 1 {
            // Landing replays commits onto the base; the forge lands no merge.
            probs.push("merge commit — a replay landing cannot take it");
        }
        println!("  {short}  {subject}");
        if !probs.is_empty() {
            unready += 1;
            for p in &probs {
                println!("            - {p}");
            }
        }
    }

    // Measured against the fork point, not the base tip: a branch answers
    // only for what its own commits did to the file.
    let over_budget = !landed && agents_budget_fails(&root, &base, &commits);
    let unkept = !landed && kept_paths_fail(&root, &base);
    if dirty > 0 {
        println!("  {dirty} uncommitted change(s) to tracked files — in no commit's record");
    }
    for p in &blocking {
        println!("  untracked, and it routes to a check: {p}");
    }
    let scratch = untracked.len().saturating_sub(blocking.len());
    if scratch > 0 {
        println!("  note: {scratch} other untracked path(s), ignored here");
    }
    if behind > 0 {
        // Landing rebases onto the current main, so a branch behind it is
        // pushed as it is.
        println!("  note: {base} is {behind} commit(s) ahead; landing rebases onto it");
    }
    if !branch.ends_with("-rolling") && branch != "HEAD" {
        // A note, not a failure: the suffix governs what worktree GC
        // keeps, not whether this work is landable.
        println!(
            "  note: '{branch}' is not a -rolling branch (DEVELOPMENT.md, Choose the branch \
             lifetime)"
        );
    }

    let clean = dirty == 0 && blocking.is_empty();
    // No check can make a refused branch ready, so a forge guest, which may
    // hold up several PRs, stops here instead of running for hours.
    let refused = forge && !record_only && (unready > 0 || over_budget || unkept || !clean);
    let checks = if record_only || refused {
        0
    } else {
        println!();
        let mut request = vec!["ready".to_string()];
        request.extend_from_slice(args);
        let select = [
            "--all",
            "--committed-only",
            "--run",
            "--base",
            base.as_str(),
        ]
        .map(str::to_string);
        let select = select.get(usize::from(!all)..).unwrap_or(&select);
        match affected::run_selected(&root, select, !hosted) {
            affected::RunOutcome::Complete(code) => code,
            affected::RunOutcome::NeedsHost => {
                println!(
                    "ready: waiting for the shared check host; validation repeats there before checks"
                );
                return forward(&request);
            }
        }
    };

    println!();
    if unready == 0 && clean && checks == 0 && !over_budget && !unkept {
        if record_only {
            // A different WORD, not a different exit status — `--record-only`
            // did what it was asked, so it exits 0 and a `&&` chain cannot tell
            // the two apart. The word is for the human reading the output.
            println!(
                "RECORD OK: {} commit(s) over {base} — checks NOT run",
                commits.len()
            );
        } else {
            println!("READY: {} commit(s) over {base}", commits.len());
        }
        return ExitCode::SUCCESS;
    }
    if unready > 0 {
        // Not "missing their record": a merge commit or one that could not be
        // read is counted here too, and neither is a missing record.
        println!("NOT READY: {unready} commit(s) not ready — see above");
    }
    if over_budget {
        println!("NOT READY: AGENTS.md word budget — see above");
    }
    if unkept {
        println!("NOT READY: {LANDING_POLICY} names what is gone — see above");
    }
    if dirty > 0 {
        println!("NOT READY: {dirty} uncommitted change(s)");
    }
    if !blocking.is_empty() {
        println!(
            "NOT READY: {} untracked path(s) that route to a check",
            blocking.len()
        );
    }
    if refused {
        println!("NOT READY: checks not run, the branch is refused without them");
    } else if checks != 0 {
        println!("NOT READY: checks exited {checks}");
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn local_ready(root: PathBuf, args: &[String]) -> ExitCode {
        run_at(root, args, false, |request| {
            panic!("unexpected host handoff: {request:?}")
        })
    }

    /// A scratch directory for a fixture repository, owned by its guard.
    fn fixture_root(tag: &str) -> (crate::test_temp::TempDir, PathBuf) {
        let cleanup = crate::test_temp::TempDir::new(&format!(
            "{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
        .unwrap();
        let root = cleanup.join("fixture");
        std::fs::create_dir_all(&root).unwrap();
        (cleanup, root)
    }

    /// git in a fixture repository, away from the user's configuration.
    fn fixture_git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    #[test]
    fn empty_selection_still_checks_the_real_branch() {
        let (_root_cleanup, root) = fixture_root("td-ready-empty");
        let git = |args: &[&str]| fixture_git(&root, args);
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("code.rs"), "fn main() {}\n").unwrap();
        git(&["add", "code.rs"]);
        git(&["commit", "-qm", "seed"]);
        git(&["switch", "-qc", "docs"]);
        std::fs::write(root.join("notes.md"), "Notes\n").unwrap();
        git(&["add", "notes.md"]);
        git(&["commit", "-qm", "missing record"]);
        assert_eq!(local_ready(root.clone(), &[]), ExitCode::FAILURE);
        git(&[
            "commit",
            "--amend",
            "-qm",
            "docs: notes\n\nChecks: prose checked\n",
        ]);
        // No origin: both ready and selection must use the main fallback.
        assert_eq!(local_ready(root.clone(), &[]), ExitCode::SUCCESS);
        let custom = vec!["--base".to_string(), "main".to_string()];
        assert_eq!(local_ready(root.clone(), &custom), ExitCode::SUCCESS);
        // Nothing to check in a document, but every file has its checks.
        let all = vec!["--all".to_string()];
        assert_eq!(
            run_at(root.clone(), &all, false, |request| {
                assert_eq!(request, ["ready", "--all"]);
                ExitCode::from(24)
            }),
            ExitCode::from(24)
        );
        assert_eq!(
            local_ready(root.clone(), &["--base".into(), "missing".into()]),
            ExitCode::from(2)
        );
        assert_eq!(
            local_ready(root.clone(), &["--base".into()]),
            ExitCode::from(2)
        );
        std::fs::write(root.join("notes.md"), "Dirty\n").unwrap();
        assert_eq!(local_ready(root.clone(), &[]), ExitCode::FAILURE);
        git(&["checkout", "--", "notes.md"]);
        std::fs::create_dir_all(root.join("builder/src")).unwrap();
        std::fs::write(root.join("builder/src/untracked.rs"), "fn f() {}\n").unwrap();
        assert_eq!(local_ready(root.clone(), &[]), ExitCode::FAILURE);
        std::fs::remove_file(root.join("builder/src/untracked.rs")).unwrap();

        // The same committed selection must defer a rename's source deletion,
        // though its destination is Markdown. The waiver an older commit may
        // carry is not judged.
        git(&["mv", "code.rs", "code.md"]);
        git(&[
            "commit",
            "-qm",
            "move\n\nReview-waiver: docs-only\nChecks: prose\n",
        ]);
        assert_eq!(
            affected::run_selected(
                &root,
                &[
                    "--base".into(),
                    "main".into(),
                    "--committed-only".into(),
                    "--run".into()
                ],
                true
            ),
            affected::RunOutcome::NeedsHost
        );
        assert_eq!(
            local_ready(root.clone(), &["--record-only".into()]),
            ExitCode::SUCCESS
        );
        // Exercise the actual ready handoff with a bounded fake. A mapping
        // regression above can only fail this test, never submit real work.
        let forwarded = std::cell::Cell::new(false);
        assert_eq!(
            run_at(root.clone(), &custom, false, |request| {
                assert_eq!(request, ["ready", "--base", "main"]);
                forwarded.set(true);
                ExitCode::from(23)
            }),
            ExitCode::from(23)
        );
        assert!(forwarded.get());
        // Main itself has nothing to land, and still its every check.
        git(&["switch", "-q", "main"]);
        assert_eq!(local_ready(root.clone(), &[]), ExitCode::SUCCESS);
        assert_eq!(
            run_at(root.clone(), &all, false, |_| ExitCode::from(25)),
            ExitCode::from(25)
        );
    }

    /// A missing trailer costs a forge guest seconds, not a full check.
    #[test]
    fn a_forge_run_checks_nothing_on_a_refused_branch() {
        let (_root_cleanup, root) = fixture_root("td-ready-forge");
        let git = |args: &[&str]| fixture_git(&root, args);
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("code.rs"), "fn main() {}\n").unwrap();
        git(&["add", "code.rs"]);
        git(&["commit", "-qm", "seed"]);
        git(&["switch", "-qc", "work"]);
        std::fs::write(root.join("code.rs"), "fn main() { }\n").unwrap();
        let record = "work\n\nReviewed-by: agy/gemini-4-neon-high\nReview-effort: high\n";
        let ran = |forge| {
            let ran = std::cell::Cell::new(false);
            let forward = |_: &[String]| {
                ran.set(true);
                ExitCode::SUCCESS
            };
            let code = gate(&root, &[], false, forward, "main".into(), false, forge);
            (ran.get(), code)
        };
        git(&["commit", "-qam", record]);
        assert_eq!(ran(true), (false, ExitCode::FAILURE));
        assert_eq!(ran(false), (true, ExitCode::SUCCESS));
        git(&[
            "commit",
            "-q",
            "--amend",
            "-m",
            &format!("{record}Checks: none\n"),
        ]);
        assert_eq!(ran(true), (true, ExitCode::SUCCESS));
        std::fs::write(root.join("code.rs"), "fn main() {  }\n").unwrap();
        assert_eq!(ran(true), (false, ExitCode::FAILURE));
    }

    /// What landed is checked as it is: only a branch answers for its record,
    /// for a merge and for AGENTS.md's budget.
    #[test]
    fn a_forge_run_of_every_check_judges_no_commit() {
        let (_root_cleanup, root) = fixture_root("td-ready-landed");
        let git = |args: &[&str]| fixture_git(&root, args);
        let every = ["--all".to_string()];
        let ran = |args: &[String]| {
            let ran = std::cell::Cell::new(false);
            let forward = |_: &[String]| {
                ran.set(true);
                ExitCode::SUCCESS
            };
            let code = gate(&root, args, false, forward, "HEAD^".into(), false, true);
            (ran.get(), code)
        };
        let (checked, refused) = ((true, ExitCode::SUCCESS), (false, ExitCode::FAILURE));
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("code.rs"), "fn main() {}\n").unwrap();
        git(&["add", "code.rs"]);
        git(&["commit", "-qm", "seed"]);
        std::fs::write(root.join("code.rs"), "fn main() { }\n").unwrap();
        git(&["commit", "-qam", "no record"]);
        assert_eq!((ran(&[]), ran(&every)), (refused, checked));
        let words = "w ".repeat(AGENTS_WORD_BUDGET + 1);
        std::fs::write(root.join("AGENTS.md"), words).unwrap();
        git(&["add", "AGENTS.md"]);
        git(&["commit", "-qm", "words\n\nChecks: prose\n"]);
        assert_eq!((ran(&[]), ran(&every)), (refused, checked));
        git(&["switch", "-qc", "side", "HEAD^"]);
        std::fs::write(root.join("side.rs"), "fn side() {}\n").unwrap();
        git(&["add", "side.rs"]);
        git(&["commit", "-qm", "side\n\nChecks: none\n"]);
        git(&["switch", "-q", "main"]);
        git(&["merge", "-q", "side", "-m", "merge\n\nChecks: none\n"]);
        assert_eq!((ran(&[]), ran(&every)), (refused, checked));
        // The checkout is still to be the commit.
        std::fs::write(root.join("code.rs"), "fn main() {  }\n").unwrap();
        assert_eq!(ran(&every), refused);
    }

    #[test]
    fn only_growth_past_the_budget_breaks_it() {
        let b = AGENTS_WORD_BUDGET;
        assert!(!grows_over_budget(b, b - 1));
        assert!(grows_over_budget(b + 1, b));
        assert!(grows_over_budget(b + 1, 0));
        // Already over at the fork: unchanged or trimmed is not this branch's.
        assert!(!grows_over_budget(b + 5, b + 5));
        assert!(!grows_over_budget(b + 4, b + 5));
    }

    /// A branch answers only for what its own commits did to AGENTS.md: one
    /// over budget at the fork blocks no branch that leaves it alone, trims it
    /// or deletes it. Each commit answers, so a later trim does not cover an
    /// earlier growth, and a symlink, whose words cannot be counted, fails.
    #[test]
    fn a_branch_answers_for_growing_agents_md_past_its_budget() {
        let (_root_cleanup, root) = fixture_root("td-ready-budget");
        let git = |args: &[&str]| fixture_git(&root, args);
        let docs = "\n\nChecks: prose\n";
        let over = "w ".repeat(AGENTS_WORD_BUDGET + 1);
        let record_only = ["--record-only".to_string()];
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("AGENTS.md"), &over).unwrap();
        git(&["add", "AGENTS.md"]);
        git(&["commit", "-qm", "seed"]);
        assert_eq!(agents_words(&root, "HEAD"), Ok(AGENTS_WORD_BUDGET + 1));

        git(&["switch", "-qc", "other"]);
        std::fs::write(root.join("notes.md"), "Notes\n").unwrap();
        git(&["add", "notes.md"]);
        git(&["commit", "-qm", &format!("notes{docs}")]);
        assert_eq!(local_ready(root.clone(), &record_only), ExitCode::SUCCESS);

        git(&["switch", "-qc", "grow", "main"]);
        std::fs::write(root.join("AGENTS.md"), format!("{over}w\n")).unwrap();
        git(&["commit", "-qam", &format!("grow{docs}")]);
        assert!(agents_budget_fails(&root, "main", &["HEAD"]));
        assert_eq!(local_ready(root.clone(), &record_only), ExitCode::FAILURE);
        std::fs::write(root.join("AGENTS.md"), "w ".repeat(AGENTS_WORD_BUDGET)).unwrap();
        git(&["commit", "-qam", &format!("trim{docs}")]);
        assert!(!agents_budget_fails(&root, "main", &["HEAD"]));
        assert_eq!(local_ready(root.clone(), &record_only), ExitCode::FAILURE);
        git(&["reset", "-q", "--soft", "main"]);
        git(&["commit", "-qm", &format!("trimmed{docs}")]);
        assert_eq!(local_ready(root.clone(), &record_only), ExitCode::SUCCESS);

        git(&["switch", "-qc", "delete", "main"]);
        git(&["rm", "-q", "AGENTS.md"]);
        git(&["commit", "-qm", &format!("delete{docs}")]);
        assert_eq!(agents_words(&root, "HEAD"), Ok(0));
        assert_eq!(local_ready(root.clone(), &record_only), ExitCode::SUCCESS);

        git(&["switch", "-qc", "link", "main"]);
        git(&["rm", "-q", "AGENTS.md"]);
        std::os::unix::fs::symlink("notes.md", root.join("AGENTS.md")).unwrap();
        git(&["add", "AGENTS.md"]);
        git(&["commit", "-qm", &format!("link{docs}")]);
        assert!(agents_words(&root, "HEAD").is_err());
        assert_eq!(local_ready(root.clone(), &record_only), ExitCode::FAILURE);

        // A base git cannot resolve fails closed.
        assert!(agents_budget_fails(&root, "no-such-ref", &["HEAD"]));
    }

    /// A path that the policy keeps for the owner does not lose that with its
    /// name, and a name in the list that is long gone blocks nobody.
    #[test]
    fn a_branch_that_renames_a_kept_path_edits_the_list() {
        let (_root_cleanup, root) = fixture_root("td-ready-kept");
        let git = |args: &[&str]| fixture_git(&root, args);
        let record_only = ["--record-only".to_string()];
        let policy = |keeps: &str| {
            let text = format!("auto-land 1\napprove-agents\n{keeps}");
            std::fs::write(root.join(LANDING_POLICY), text).unwrap();
        };
        let commit = |name: &str| {
            git(&["add", "-A"]);
            git(&["commit", "-qm", &format!("{name}\n\nChecks: prose\n")]);
            let fails = kept_paths_fail(&root, "main");
            let ready = local_ready(root.clone(), &record_only);
            assert_eq!(fails, ready == ExitCode::FAILURE, "{name}");
            git(&["switch", "-qC", "work", "main"]);
            fails
        };
        git(&["init", "-q", "-b", "main"]);
        for dir in ["kept", "kept-not"] {
            std::fs::create_dir(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("a.md"), dir).unwrap();
        }
        std::fs::write(root.join("one.md"), "one\n").unwrap();
        std::fs::write(root.join("free.md"), "free\n").unwrap();
        policy("keep kept/\nkeep one.md\nkeep long/gone\n");
        git(&["add", "-A"]);
        git(&["commit", "-qm", "seed\n\nChecks: prose\n"]);
        git(&["switch", "-qc", "work"]);

        git(&["mv", "free.md", "kept/free.md"]);
        assert!(!commit("into it"));
        git(&["mv", "one.md", "two.md"]);
        assert!(commit("a file"));
        git(&["mv", "one.md", "two.md"]);
        policy("keep kept/\nkeep two.md\n");
        assert!(!commit("a file and the list"));
        git(&["mv", "kept", "other"]);
        assert!(commit("a directory"));
        git(&["rm", "-q", "kept/a.md"]);
        assert!(commit("all of a directory"));
        git(&["rm", "-q", "kept/a.md"]);
        std::fs::create_dir_all(root.join("kept")).unwrap();
        std::fs::write(root.join("kept/b.md"), "b\n").unwrap();
        assert!(!commit("another file in it"));
        git(&["rm", "-q", "one.md", LANDING_POLICY]);
        assert!(!commit("the list too"));

        assert!(kept_paths_fail(&root, "no-such-ref"));
    }

    /// Which fault it is tells an unattended agent what to fix.
    #[test]
    fn each_fault_of_a_checks_line_is_named() {
        for (message, words) in [
            ("s\n\nWhy.\n", "no Checks line"),
            ("checks: s\n\nWhy.\n", "no Checks line"),
            ("s\n\nWhy.\nChecks: g\n", "no blank line"),
            ("s\n\nChecks:\n", "is empty"),
            ("s\n\nChecks: g\n\nNext: finish\nthe parser\n", "not close"),
        ] {
            let found = problem(message);
            assert!(found.is_some_and(|p| p.contains(words)), "{found:?}");
        }
    }

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    /// The fixture two crates share: `td-builder ready` gates on the record and
    /// td-review displays it, using the same parser and policy. The fixture pins both entry points.
    #[test]
    fn shared_fixture_cases() {
        let root = repo_root();
        // Only the crate ships to the td-builder package build, so the repo
        // fixture is absent there — as affected.rs's self-test also allows. The
        // skip is gated on a repo marker so a MISTYPED path is red instead.
        if !root.join("AGENTS.md").is_file() {
            return;
        }
        let text = std::fs::read_to_string(root.join("tests/review-record.cases"))
            .expect("tests/review-record.cases");
        let cases = parse_cases(&text);
        assert!(cases.len() >= 25, "fixture shrank: {} cases", cases.len());
        for (name, expect_ready, message) in cases {
            let found = problem(&message);
            assert_eq!(found.is_none(), expect_ready, "case {name}: {found:?}");
        }
    }

    /// `case <name> <ready|not-ready>`, then the message until the next case.
    /// Mirrored in td-review's `record.rs`. A malformed case line is a panic,
    /// not a silent "not-ready": this fixture is the only thing keeping the
    /// two implementations honest, so it may not quietly assert the opposite
    /// of what was written.
    fn parse_cases(text: &str) -> Vec<(String, bool, String)> {
        let mut out: Vec<(String, bool, String)> = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("case ") {
                let (name, ready) = match rest.split_once(' ') {
                    Some((name, "ready")) => (name, true),
                    Some((name, "not-ready")) => (name, false),
                    _ => panic!("case {rest}: want NAME ready|not-ready"),
                };
                out.push((name.to_string(), ready, String::new()));
            } else if let Some((_, _, message)) = out.last_mut() {
                message.push_str(line);
                message.push('\n');
            }
        }
        out
    }
}
