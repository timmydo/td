//! A cleanup plan pins each fetched branch tip to the remote that advertised it.
use std::io;

use crate::git::{is_rolling, parse_head_claim, split_remote, Git, HeadClaim, NO_PUSH};
use crate::land::{delete_branch, DeleteTarget, Pushed, PROTECTED};

pub struct Candidate {
    pub short: String,
    pub target: DeleteTarget,
}

impl Candidate {
    pub fn delete(&self, git: &Git, base: &str) -> io::Result<Pushed> {
        delete_branch(git, base, &self.short, std::slice::from_ref(&self.target))
    }
}

const WEEK: i64 = 7 * 24 * 60 * 60;

fn older_than_week(committed: i64, now: i64) -> bool {
    committed < now.saturating_sub(WEEK)
}

#[derive(Default)]
pub struct Plan {
    pub candidates: Vec<Candidate>,
    pub warnings: Vec<String>,
}

impl Plan {
    fn warn(&mut self, message: std::fmt::Arguments<'_>) -> io::Result<()> {
        let text = td_alloc::format(message).map_err(|_| io::ErrorKind::OutOfMemory)?;
        td_alloc::push(&mut self.warnings, text).map_err(|_| io::ErrorKind::OutOfMemory.into())
    }

    fn protect_defaults(&mut self, git: &Git, remote: &str) -> io::Result<()> {
        if !self.candidates.iter().any(|c| c.target.remote == remote) {
            return Ok(());
        }
        let mut ambiguous = false;
        let urls = match git.push_urls(remote) {
            Ok(urls) => urls,
            Err(_) => {
                self.candidates.retain(|c| c.target.remote != remote);
                return self.warn(format_args!(
                    "Skipped {remote}: could not read its push URLs."
                ));
            }
        };
        if urls.iter().any(|url| url == NO_PUSH) {
            self.candidates.retain(|c| c.target.remote != remote);
            return Ok(());
        }
        for url in urls {
            let run = git.run(&[
                "ls-remote",
                "--symref",
                "--end-of-options",
                &url,
                "HEAD",
                "refs/heads/*",
            ])?;
            if !run.ok {
                self.candidates.retain(|c| c.target.remote != remote);
                return self.warn(format_args!(
                    "Skipped {remote}: could not query its push endpoint."
                ));
            }
            self.candidates.retain(|c| {
                if c.target.remote != remote {
                    return true;
                }
                match parse_head_claim(&run.stdout, &c.short) {
                    HeadClaim::NotDefault => true,
                    HeadClaim::Default => false,
                    HeadClaim::Unnamed => {
                        ambiguous = true;
                        false
                    }
                }
            });
        }
        if ambiguous {
            self.warn(format_args!(
                "Kept branches on {remote} whose default-branch status is unknown."
            ))?;
        }
        Ok(())
    }
}

pub fn plan(git: &Git, base: &str, now: i64) -> io::Result<Plan> {
    let remotes = git.remote_names()?;
    // Read the immutable tip and its date together. Only structural fields
    // belong in a deletion plan, and a lossy refname could name another ref.
    let refs = git.run_raw(&[
        "--no-replace-objects",
        "for-each-ref",
        "--format=%(refname) %(objectname) %(committerdate:unix) %(symref)",
        "refs/remotes",
    ])?;
    if !refs.ok {
        return Err(io::Error::other("could not enumerate remote-tracking refs"));
    }
    let mut plan = Plan::default();
    let mut unreadable = 0usize;
    for record in refs.stdout.split(|b| *b == b'\n') {
        let Ok(line) = std::str::from_utf8(record) else {
            unreadable += 1;
            continue;
        };
        let mut fields = line.split(' ');
        let (Some(name), Some(oid), Some(date), Some("")) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Some(name) = name.strip_prefix("refs/remotes/") else {
            continue;
        };
        if !date.parse().is_ok_and(|t| older_than_week(t, now)) {
            continue;
        }
        let (Some(remote), short) = split_remote(name, &remotes) else {
            continue;
        };
        if short == base || short == "HEAD" || PROTECTED.contains(&short) || is_rolling(short) {
            continue;
        }
        let owned = |s: &str| td_alloc::string(s).map_err(|_| io::ErrorKind::OutOfMemory);
        let candidate = Candidate {
            short: owned(short)?,
            target: DeleteTarget {
                remote: owned(remote)?,
                oid: owned(oid)?,
            },
        };
        td_alloc::push(&mut plan.candidates, candidate).map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    if unreadable > 0 {
        plan.warn(format_args!(
            "Skipped {unreadable} remote-tracking ref(s) with non-UTF-8 names."
        ))?;
    }
    for name in &remotes {
        plan.protect_defaults(git, name)?;
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutoff_is_strict_to_the_second() {
        let now = WEEK * 2;
        assert!(older_than_week(now - WEEK - 1, now));
        assert!(!older_than_week(now - WEEK, now));
        assert!(!older_than_week(now - WEEK + 1, now));
        assert!(!older_than_week(now + 1, now));
    }
}
