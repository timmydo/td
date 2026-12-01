//! `verify` (DESIGN.md §17): the physical checks of a held checkpoint,
//! the receipt digest, and the schema's checks with the state digest,
//! reported a line at a time. The admin's `Verify` runs it on a hold of
//! the serving store; `td-db-server verify` on a store no process
//! serves; `restore` on the store it wrote.

use crate::exec::{empty_state, Executor};
use std::fmt;
use td_alloc::Budget;
use td_db::db::Snapshot;
use td_db::digest;
use td_db::error::Error;
use td_db::io::{Clock, Storage};
use td_db::superblock::Superblock;
use td_db::verify::{self, Note, REPORTED};

/// What a verify found, in sum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Verified {
    pub findings: u64,
    pub commit_seq: u64,
    pub state: [u8; 32],
    pub receipts: [u8; 32],
}

/// Why a verify did not finish.
#[derive(Debug)]
pub enum VerifyError {
    Store(Error),
    Exec(crate::exec::ExecError),
    /// The hold passed its limit while it ran: what it read may be
    /// another state's.
    Expired,
    /// The writer revoked the hold for the space it kept (DESIGN.md
    /// §17).
    Revoked,
    /// `alive` said stop: the server is stopping.
    Stopped,
    /// The report's reader went away.
    Gone,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VerifyError::Store(e) => write!(f, "the store: {e}"),
            VerifyError::Exec(e) => write!(f, "the schema's checks: {e:?}"),
            VerifyError::Expired => f.write_str("the hold passed backup-max-ms"),
            VerifyError::Revoked => f.write_str("the hold was revoked: space"),
            VerifyError::Stopped => f.write_str("the server is stopping"),
            VerifyError::Gone => f.write_str("the report's reader went away"),
        }
    }
}

/// Hex of a digest.
pub struct Hex<'a>(pub &'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// The physical pass alone over the checkpoint `sb` of `storage`, read
/// directly and nothing written: each tree, each finding and the sum as
/// `line`s. `alive` returning false stops it before its next read.
pub fn physical(
    storage: &dyn Storage,
    sb: &Superblock,
    budget: &Budget,
    alive: &dyn Fn() -> bool,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<verify::Report, VerifyError> {
    let mut gone = false;
    let mut say = |a: fmt::Arguments<'_>, gone: &mut bool| {
        if !*gone && !line(a) {
            *gone = true;
        }
    };
    let physical = verify::store(storage, sb, budget, alive, &mut |n| {
        match n {
            Note::Finding(f) => say(format_args!("{f}"), &mut gone),
            Note::Tree {
                tree,
                kind,
                rows,
                pages,
                bytes,
            } => say(
                format_args!("tree {tree} kind {kind}: {rows} rows, {pages} pages, {bytes} bytes"),
                &mut gone,
            ),
        }
        !gone
    });
    if gone {
        return Err(VerifyError::Gone);
    }
    let physical = physical.map_err(|e| match alive() {
        true => VerifyError::Store(e),
        false => VerifyError::Stopped,
    })?;
    if physical.findings > REPORTED {
        say(
            format_args!("{} findings past these", physical.findings - REPORTED),
            &mut gone,
        );
    }
    say(
        format_args!(
            "physical: {} trees, {} pages, {} rows, {} blobs of {} bytes, {} receipts, \
             {} blocks reached, {} findings",
            physical.trees,
            physical.pages,
            physical.rows,
            physical.blobs,
            physical.blob_bytes,
            physical.receipts,
            physical.reached,
            physical.findings
        ),
        &mut gone,
    );
    if gone {
        return Err(VerifyError::Gone);
    }
    Ok(physical)
}

/// Why a run ended early, other than its reader: `alive` said stop, or
/// the hold is no longer valid.
fn ended<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    alive: &dyn Fn() -> bool,
) -> Option<VerifyError> {
    if !alive() {
        Some(VerifyError::Stopped)
    } else if snap.revoked_for_space() {
        Some(VerifyError::Revoked)
    } else if !snap.valid() {
        Some(VerifyError::Expired)
    } else {
        None
    }
}

/// Verify the checkpoint `sb` of `storage`, held by `snap`, which is
/// its state: each finding and the sums as `line`s, a line each. A
/// `line` returning false stops it, as `alive` returning false, or the
/// hold found no longer valid, does before any page, blob chunk or row
/// is read. `exec` is the store's schema's, if it has one. The
/// physical pass reads `storage` directly; the hold keeps every block
/// it reads, and is checked valid at the end.
pub fn run<S: Storage, C: Clock>(
    storage: &dyn Storage,
    snap: &Snapshot<'_, S, C>,
    sb: &Superblock,
    exec: Option<&mut Executor<'_>>,
    budget: &Budget,
    alive: &dyn Fn() -> bool,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Verified, VerifyError> {
    if snap.commit_seq() != sb.commit_seq {
        return Err(VerifyError::Store(Error::Invalid(
            "a hold of another state",
        )));
    }
    let live = || alive() && snap.valid();
    // Stopped by `live`: by the server, or by the hold ending.
    let physical = physical(storage, sb, budget, &live, line).map_err(|e| match e {
        VerifyError::Store(_) | VerifyError::Stopped => ended(snap, alive).unwrap_or(e),
        e => e,
    })?;
    schema(snap, sb, exec, budget, alive, line, physical.findings)
}

/// The schema's half of a verify of the checkpoint `sb`, whose state
/// `snap` holds, after a physical pass that found `before` findings:
/// the receipt digest, the schema's checks with the state digest, and
/// the sums, as `run` reports them.
pub fn schema<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    sb: &Superblock,
    exec: Option<&mut Executor<'_>>,
    budget: &Budget,
    alive: &dyn Fn() -> bool,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
    before: u64,
) -> Result<Verified, VerifyError> {
    if snap.commit_seq() != sb.commit_seq {
        return Err(VerifyError::Store(Error::Invalid(
            "a hold of another state",
        )));
    }
    let live = || alive() && snap.valid();
    let mut gone = false;
    let mut say = |a: fmt::Arguments<'_>, gone: &mut bool| {
        if !*gone && !line(a) {
            *gone = true;
        }
    };
    let receipts =
        digest::receipts(snap).map_err(|e| ended(snap, alive).unwrap_or(VerifyError::Store(e)))?;
    let mut problems = 0u64;
    let state = match exec {
        Some(ex) => {
            let a = ex
                .audit(snap, budget, true, &live, &mut |p| {
                    problems += 1;
                    if problems <= REPORTED {
                        say(format_args!("{p}"), &mut gone);
                    }
                })
                .map_err(|e| match ended(snap, alive) {
                    Some(why) => why,
                    None if e == crate::exec::STOPPED => VerifyError::Gone,
                    None => VerifyError::Exec(e),
                })?;
            if problems > REPORTED {
                say(
                    format_args!("{} problems past these", problems - REPORTED),
                    &mut gone,
                );
            }
            say(
                format_args!(
                    "schema: {} rows, {} blobs, {} problems",
                    a.rows, a.blobs, a.problems
                ),
                &mut gone,
            );
            a.state
        }
        None => {
            say(format_args!("schema: none"), &mut gone);
            empty_state()
        }
    };
    if let Some(why) = ended(snap, alive) {
        return Err(why);
    }
    let v = Verified {
        findings: before + problems,
        commit_seq: sb.commit_seq,
        state,
        receipts,
    };
    say(format_args!("commit {}", v.commit_seq), &mut gone);
    say(format_args!("state {}", Hex(&v.state)), &mut gone);
    say(format_args!("receipts {}", Hex(&v.receipts)), &mut gone);
    say(format_args!("findings {}", v.findings), &mut gone);
    if gone {
        return Err(VerifyError::Gone);
    }
    Ok(v)
}
