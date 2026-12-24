//! The per-commit record (DEVELOPMENT.md, "Commit messages"), read back out of
//! a commit message. `td-builder ready` gates an agent's branch on this; here
//! it is what the integrator sees per branch before opening one, because a
//! landing replays commits individually and a commit that does not say what was
//! checked must not be one of them.
//!
//! The builder includes the same verifier. Both entry points exercise
//! `tests/review-record.cases`.

#[path = "reviewer.rs"]
mod reviewer;

use reviewer::problem;

/// One commit's identity and the message the record is read from.
pub struct Commit {
    pub oid: String,
    pub message: String,
    /// Parent count. A landing REPLAYS commits, and `land.rs` refuses a merge —
    /// so a merge is not landable however good its record is.
    pub parents: usize,
}

/// A branch's record status, as the list column shows it.
#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    /// Every commit carries its record.
    Ready,
    /// This many of `total` do not.
    Missing { missing: usize, total: usize },
    /// Nothing to land.
    Empty,
    /// The commits could not be read (git failed) — never rendered as ready.
    Unknown,
}

impl Readiness {
    pub fn label(&self) -> String {
        match self {
            Readiness::Ready => "ok".to_string(),
            Readiness::Missing { missing, total } => format!("{missing}/{total}!"),
            Readiness::Empty => "-".to_string(),
            Readiness::Unknown => "?".to_string(),
        }
    }
}

/// Everything wrong with one commit, record and shape both.
pub fn commit_problems(c: &Commit) -> impl Iterator<Item = &'static str> {
    let merge = (c.parents > 1).then_some("merge commit — a replay landing cannot take it");
    problem(&c.message).into_iter().chain(merge)
}

/// Roll a branch's commits up into the one word the list column shows.
pub fn readiness(commits: &[Commit]) -> Readiness {
    if commits.is_empty() {
        return Readiness::Empty;
    }
    let missing = commits
        .iter()
        .filter(|c| commit_problems(c).next().is_some())
        .count();
    if missing == 0 {
        Readiness::Ready
    } else {
        Readiness::Missing {
            missing,
            total: commits.len(),
        }
    }
}

/// The same, for records read on behalf of `expected` commits counted another
/// way. A disagreement is UNKNOWN and never ready: the batch can only be
/// trusted when it accounts for every commit a landing would replay.
pub fn readiness_for(expected: usize, records: &[Commit]) -> Readiness {
    if records.len() != expected {
        return Readiness::Unknown;
    }
    readiness(records)
}

/// Parse `git log --format=%x1e%H%x1f%P%x1f%B` output into commits.
/// Record-separated rather than line-parsed, because a message body is free text
/// and nothing line-based can delimit it.
///
/// `None` when any chunk does not parse, and the whole batch fails with it: a
/// body may itself contain the record separator, which splits the record it
/// belongs to and would otherwise DROP that commit — silently turning a commit
/// with no record into a branch that reads as ready. Fail closed instead; the
/// caller shows "unknown". Every record must open with a full object id, so a
/// forged separator has to be followed by 40 hex digits to get that far.
pub fn parse_commits(out: &str) -> Option<Vec<Commit>> {
    let mut chunks = out.split('\x1e');
    // git's own output opens with the separator, so nothing precedes the first.
    if !chunks.next().unwrap_or_default().trim().is_empty() {
        return None;
    }
    let mut commits = Vec::new();
    for chunk in chunks {
        let (oid, rest) = chunk.split_once('\x1f')?;
        let oid = oid.trim();
        if oid.len() != 40 || !oid.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let (parents, message) = rest.split_once('\x1f')?;
        commits.push(Commit {
            oid: oid.to_string(),
            parents: parents.split_whitespace().count(),
            message: message.to_string(),
        });
    }
    Some(commits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn commit(message: &str, parents: usize) -> Commit {
        Commit {
            oid: A.into(),
            message: message.into(),
            parents,
        }
    }

    #[test]
    fn readiness_counts_the_commits_missing_one() {
        let good = commit("s\n\nChecks: green\n", 1);
        let bad = commit("t\n\nWhy.\n", 1);
        assert_eq!(readiness(&[]), Readiness::Empty);
        assert_eq!(readiness(std::slice::from_ref(&good)), Readiness::Ready);
        assert_eq!(
            readiness(&[good, bad]),
            Readiness::Missing {
                missing: 1,
                total: 2
            }
        );
    }

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn commits_parse_out_of_the_record_separated_log() {
        let out = format!(
            "\x1e{A}\x1f{A}\x1fsubject one\n\nbody\n\n\x1e{B}\x1f{A} {B}\x1fsubject two\n\n"
        );
        let commits = parse_commits(&out).expect("parses");
        let read: Vec<_> = commits
            .iter()
            .map(|c| (c.oid.as_str(), c.parents, c.message.trim_end()))
            .collect();
        assert_eq!(read, [(A, 1, "subject one\n\nbody"), (B, 2, "subject two")]);
    }

    /// A body carrying the FIELD separator keeps what follows it: the record
    /// before it could look complete while the prose after disqualifies it.
    #[test]
    fn a_body_cannot_truncate_its_own_message() {
        let out = format!("\x1e{A}\x1f{A}\x1fsubject\n\nChecks: green\n\x1fand more prose\n\n");
        let commits = parse_commits(&out).expect("parses");
        assert_eq!(
            readiness(&commits),
            Readiness::Missing {
                missing: 1,
                total: 1
            }
        );
    }

    /// A merge cannot be replayed, so the column must not read `ok` for a
    /// branch carrying one, however complete its record is. `td-builder ready`
    /// refuses the same shape.
    #[test]
    fn a_merge_commit_is_not_ready_however_good_its_record() {
        let merge = commit("m\n\nChecks: green\n", 2);
        assert_eq!(problem(&merge.message), None);
        assert!(commit_problems(&merge).any(|p| p.contains("replay landing cannot take it")));
        assert_eq!(
            readiness(std::slice::from_ref(&merge)),
            Readiness::Missing {
                missing: 1,
                total: 1
            }
        );
    }

    #[test]
    fn a_malformed_batch_is_rejected_whole() {
        // No field separator after the oid.
        assert!(parse_commits(&format!("\x1e{A}\x1esubject\n\x1f\n")).is_none());
        // An id that is not an object id.
        assert!(parse_commits("\x1eaaa\x1faaa\x1fsubject\n\n").is_none());
        // Output that does not open with the record separator.
        assert!(parse_commits(&format!("noise\x1e{A}\x1f{A}\x1fs\n\n")).is_none());
        // No commits at all is not malformed.
        assert_eq!(parse_commits("").map(|c| c.len()), Some(0));
    }

    /// A body may contain the separators, which splits the record it belongs to.
    /// The commit must not vanish from the scan: a dropped commit is one whose
    /// missing record nobody counts, so the batch fails closed instead.
    #[test]
    fn a_body_cannot_drop_or_forge_a_record() {
        let out = format!("\x1e{A}\x1f{A}\x1fsubject\n\nbody with \x1e and \x1f in it\n\n");
        assert!(parse_commits(&out).is_none());
    }

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    /// The fixture `td-builder ready` also reads.
    #[test]
    fn shared_fixture_cases() {
        let path = repo_root().join("tests/review-record.cases");
        let text = std::fs::read_to_string(&path).expect("tests/review-record.cases");
        let cases = parse_cases(&text);
        assert!(cases.len() >= 25, "fixture shrank: {} cases", cases.len());
        for (name, expect_ready, message) in cases {
            let found = problem(&message);
            assert_eq!(found.is_none(), expect_ready, "case {name}: {found:?}");
        }
    }

    /// `case <name> <ready|not-ready>`, then the message until the next case.
    /// Mirrored in builder's `ready.rs`.
    fn parse_cases(text: &str) -> Vec<(String, bool, String)> {
        let mut out: Vec<(String, bool, String)> = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("case ") {
                // A malformed case line panics rather than quietly meaning
                // not-ready: this fixture is the only thing keeping the two
                // implementations honest.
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
