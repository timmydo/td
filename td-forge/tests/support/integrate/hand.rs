//! A worker that a test plays itself, one job at a time, and checks that only
//! the store was told of.
use super::*;
use standing::{id32, order::Peer};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use td_db_types::Value::{Bytes, Text, Uint};

const NAME: &str = "hand";
/// Where `Fixture::claim` leaves the bundle that came with the job.
pub(super) const BUNDLE: &str = "hand.bundle";

/// The jobs that `Fixture::claim` holds, by ID.
#[derive(Default)]
pub(in crate::inbox) struct Hands {
    enrolled: AtomicBool,
    jobs: Mutex<BTreeMap<String, Peer>>,
}

fn first(line: &str) -> &str {
    line.split_ascii_whitespace().next().unwrap()
}

impl Fixture {
    /// Prepare what is due: the key of the full check of PIN.
    pub(in crate::inbox) fn prepared(&self, topic: &str, pin: &str) -> String {
        self.run(&["prepare-queue", "repo", "Scheduler <s@example.test>"]);
        schedule::latest_on(self, topic, pin).context
    }

    /// The line of the next check, whose worker then holds it, or nothing
    /// where none is due.
    pub(in crate::inbox) fn claim(&self) -> String {
        if !self.hands.enrolled.swap(true, Ordering::Relaxed) {
            self.run(&["set-builder", "repo", NAME, "0", "1", "16"]);
        }
        let mut peer = Peer::waiting(self, "serve-builder", NAME, 2, "0");
        // The endpoint sends a heartbeat after a look that found nothing, and
        // one ahead of a job.
        let Some(line) = peer.job(2) else {
            return String::new();
        };
        fs::write(self.scratch.join(BUNDLE), peer.bundle()).unwrap();
        let id = first(&line).to_owned();
        self.hands.jobs.lock().unwrap().insert(id, peer);
        line
    }

    /// End a running job.
    pub(in crate::inbox) fn end(&self, job: &str, verdict: &str, evidence: &str) {
        assert!(self.report(job, verdict, evidence), "not kept: {job}");
    }

    /// End the attempt of KEY that runs.
    pub(in crate::inbox) fn finish(
        &self,
        topic: &str,
        pin: &str,
        key: &str,
        attempt: u64,
        verdict: &str,
        evidence: &str,
    ) {
        let log = self.run(&["job-log", "repo", topic, pin, key]);
        let row = log.lines().find(|l| first(l) == attempt.to_string());
        self.end(row.unwrap().split(' ').nth(1).unwrap(), verdict, evidence);
    }

    /// The same of one that had ended, whose verdict the forge keeps no more.
    pub(in crate::inbox) fn late(&self, job: &str, verdict: &str, evidence: &str) {
        assert!(!self.report(job, verdict, evidence), "kept: {job}");
    }

    fn report(&self, job: &str, verdict: &str, evidence: &str) -> bool {
        let held = self.hands.jobs.lock().unwrap().remove(job);
        if let Some(mut peer) = held {
            let line = format!("{job} {verdict} {evidence}\n");
            return peer.answer(&line) == line;
        }
        let args = [
            Bytes(&id32(job)),
            Bytes(&self.epoch()),
            Text(verdict),
            Bytes(&id32(evidence)),
            Uint(1),
        ];
        let calls: &[(&str, &[_])] = &[("complete_check", &args)];
        self.db.txn_as(support::SCHEMA, calls).1
    }

    fn epoch(&self) -> [u8; 16] {
        // Refused or not, it says which store it is.
        let calls: &[(&str, &[_])] = &[("guard_generation", &[Uint(0)])];
        self.db.txn_as(support::SCHEMA, calls).0.store_epoch
    }

    /// Start the check of KEY after the attempt `previous`, whatever is due
    /// next and with no worker: its job.
    pub(in crate::inbox) fn begin(
        &self,
        topic: &str,
        pin: &str,
        key: &str,
        previous: u64,
    ) -> String {
        let log = self.run(&["candidate-log", "repo", topic, pin]);
        let row: Vec<_> = log.lines().last().unwrap().split_whitespace().collect();
        let [_, ticket, .., suite, context]: [&str; 12] = row.try_into().unwrap();
        // A result check goes on the full one.
        let full = match key == ticket {
            true => self.run(&["check-status", "repo", topic, pin, context]),
            false => String::new(),
        };
        let mut full = full.split_whitespace();
        let (stage, attempt, evidence) = match (full.next(), full.nth(1)) {
            (Some(n), Some(evidence)) => ("record", n.parse().unwrap(), id32(evidence)),
            _ => ("full", 0, [0; 32]),
        };
        let field = |command: &str| {
            let log = self.run(&[command, "repo", topic, pin, key]);
            let row = log.lines().find(|l| first(l) == previous.to_string());
            row.and_then(|l| l.split(' ').nth(1).map(str::to_owned))
        };
        let state = field("check-log").unwrap_or_default();
        let prior = field("job-log").map_or([0; 32], |id| id32(&id));
        let mut id = [0; 32];
        td_primitives::random::fill(&mut id).unwrap();
        let args = [
            Bytes(&id),
            Bytes(&id32(ticket)),
            Bytes(&self.epoch()),
            Bytes(&id32(suite)),
            Text(stage),
            Bytes(&id32(key)),
            Uint(attempt),
            Bytes(&evidence),
            Uint(previous),
            Bytes(&prior),
            Text(&state),
            Bytes(&[0; 32]),
        ];
        self.db.call_as(support::SCHEMA, "claim_check", &args);
        id.iter().map(|b| format!("{b:02x}")).collect()
    }
}
