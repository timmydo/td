//! A cleanup plan pins each fetched branch tip to the remote that advertised it.
use std::collections::HashMap;
use std::io;

use crate::git::{parse_head_claim, split_remote, Git, HeadClaim, NO_PUSH};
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
    fn warn(
        &mut self,
        admission: &impl td_alloc::Reservations,
        message: std::fmt::Arguments<'_>,
    ) -> io::Result<()> {
        let text =
            td_alloc::format_in(admission, message).map_err(|_| io::ErrorKind::OutOfMemory)?;
        td_alloc::push_in(admission, &mut self.warnings, text)
            .map_err(|_| io::ErrorKind::OutOfMemory.into())
    }

    fn check_endpoints(
        &mut self,
        admission: &impl td_alloc::Reservations,
        git: &Git,
        remote: &str,
    ) -> io::Result<()> {
        if !self.candidates.iter().any(|c| c.target.remote == remote) {
            return Ok(());
        }
        let mut ambiguous = false;
        let urls = match git.push_urls(remote) {
            Ok(urls) => urls,
            Err(_) => {
                self.candidates.retain(|c| c.target.remote != remote);
                return self.warn(
                    admission,
                    format_args!("Skipped {remote}: could not read its push URLs."),
                );
            }
        };
        if urls.iter().any(|url| url == NO_PUSH) {
            self.candidates.retain(|c| c.target.remote != remote);
            return Ok(());
        }
        for url in urls {
            let run = git.run_raw(&[
                "ls-remote",
                "--symref",
                "--end-of-options",
                &url,
                "HEAD",
                "refs/heads/*",
            ])?;
            if !run.ok {
                self.candidates.retain(|c| c.target.remote != remote);
                return self.warn(
                    admission,
                    format_args!("Skipped {remote}: could not query its push endpoint."),
                );
            }
            // Compare exact refnames: a lossy decode can alias another branch.
            let lines = || {
                run.stdout
                    .split(|b| *b == b'\n')
                    .filter_map(|line| std::str::from_utf8(line).ok())
            };
            let mut tips = HashMap::new();
            for line in lines() {
                if let Some((oid, name)) = line.split_once("\trefs/heads/") {
                    if !oid.starts_with("ref: ") {
                        td_alloc_std::hash_map::insert(admission, &mut tips, name, oid)
                            .map_err(|_| io::ErrorKind::OutOfMemory)?;
                    }
                }
            }
            for c in self.candidates.extract_if(.., |c| {
                c.target.remote == remote
                    && tips.get(c.short.as_str()).copied() != Some(c.target.oid.as_str())
            }) {
                let reason = if tips.contains_key(c.short.as_str()) {
                    "tip changed since fetch"
                } else {
                    "branch is no longer advertised"
                };
                let message = td_alloc::format_in(
                    admission,
                    format_args!("Skipped {remote}/{} ({reason}).", c.short),
                )
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
                td_alloc::push_in(admission, &mut self.warnings, message)
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
            }
            self.candidates.retain(|c| {
                if c.target.remote != remote {
                    return true;
                }
                match parse_head_claim(lines(), &c.short) {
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
            self.warn(
                admission,
                format_args!("Kept branches on {remote} whose default-branch status is unknown."),
            )?;
        }
        Ok(())
    }
}

pub fn plan(
    admission: &impl td_alloc::Reservations,
    git: &Git,
    base: &str,
    now: i64,
) -> io::Result<Plan> {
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
        if short == base || short == "HEAD" || PROTECTED.contains(&short) {
            continue;
        }
        let owned =
            |s: &str| td_alloc::string_in(admission, s).map_err(|_| io::ErrorKind::OutOfMemory);
        let candidate = Candidate {
            short: owned(short)?,
            target: DeleteTarget {
                remote: owned(remote)?,
                oid: owned(oid)?,
            },
        };
        td_alloc::push_in(admission, &mut plan.candidates, candidate)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    if unreadable > 0 {
        plan.warn(
            admission,
            format_args!("Skipped {unreadable} remote-tracking ref(s) with non-UTF-8 names."),
        )?;
    }
    for name in &remotes {
        plan.check_endpoints(admission, git, name)?;
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_warnings_leave_the_plan_unchanged() {
        let mut plan = Plan::default();
        for attempts in 0..16 {
            let admission = td_alloc::Alloc::new(attempts);
            let result = td_alloc::with_reservation_limit(0, || {
                plan.warn(&admission, format_args!("Skipped remote {}.", "origin"))
            });
            match result {
                Ok(()) => {
                    assert!(attempts > 0);
                    assert_eq!(plan.warnings, ["Skipped remote origin."]);
                    return;
                }
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
                    assert!(plan.warnings.is_empty());
                }
            }
        }
        assert!(!plan.warnings.is_empty(), "warning never admitted");
    }

    #[test]
    fn cutoff_is_strict_to_the_second() {
        let now = WEEK * 2;
        assert!(older_than_week(now - WEEK - 1, now));
        assert!(!older_than_week(now - WEEK, now));
        assert!(!older_than_week(now - WEEK + 1, now));
        assert!(!older_than_week(now + 1, now));
    }
}
