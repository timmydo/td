//! What the writer sends, against scripted answers. The load test drives
//! it against a server.
use crate::write::{Attempt, Failure, Role, Writer};
use td_alloc::Budget;
use td_db_client::client::{Error, Resolved};
use td_db_client::schema::Schema;
use td_db_client::wire::{
    split, AbortReason, Answer, CallIn, Limits, Ready, Request, BLOB_MAX, SNAPSHOT_AGE_MAX_MS,
};
use td_db_client::{Client, Transport, TransportError};

fn budget() -> Budget {
    Budget::new(64 << 20).unwrap()
}
fn parsed(budget: &Budget) -> Schema<'static> {
    Schema::parse(crate::SCHEMA.as_bytes(), budget).unwrap()
}

#[derive(Default)]
struct Script {
    sent: Vec<Vec<u8>>,
    fail_send: Option<usize>,
    input: std::collections::VecDeque<u8>,
}
impl Transport for Script {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if self.fail_send == Some(self.sent.len()) {
            return Err(TransportError::Closed);
        }
        self.sent.push(bytes.to_vec());
        Ok(())
    }
    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), TransportError> {
        for b in out {
            *b = self.input.pop_front().ok_or(TransportError::Closed)?;
        }
        Ok(())
    }
}

type TestWriter<'s> = Writer<'s, Script>;

fn connect<'s>(s: &'s Schema<'s>, role: Role, store: u8, replies: &[Answer<'_>]) -> TestWriter<'s> {
    scripted(s, role, store, replies, [7; 16], None)
}

fn scripted<'s>(
    s: &'s Schema<'s>,
    role: Role,
    store: u8,
    replies: &[Answer<'_>],
    seed: [u8; 16],
    fail_send: Option<usize>,
) -> TestWriter<'s> {
    let mut script = Script {
        fail_send,
        ..Script::default()
    };
    let ready = Answer::Ready(Ready {
        store_id: [store; 16],
        store_epoch: [2; 16],
        schema_version: 1,
        commit_seq: 7,
        limits: Limits {
            blob_max: BLOB_MAX,
            snapshot_age_max_ms: SNAPSHOT_AGE_MAX_MS,
            statement_deadline_ms: 5000,
            txn_deadline_max_ms: 10_000,
            idle_ms: 60_000,
            txn_pages: 4096,
        },
    });
    for a in std::iter::once(&ready).chain(replies) {
        let mut frame = [0; 256];
        let len = a.encode(&mut frame).unwrap();
        script.input.extend(&frame[..len]);
    }
    let c = Client::new(script, s, &budget()).unwrap();
    Writer::hello(c, role, &[1; 32], "test", seed).unwrap().0
}

fn calls(w: &TestWriter<'_>) -> [CallIn<'static>; 1] {
    [CallIn {
        statement: w.statement("log_sweep").unwrap(),
        args: &[],
    }]
}

fn request<'a>(s: &'a Schema<'_>, frame: &'a [u8]) -> Request<'a> {
    let (h, b) = split(frame).unwrap();
    Request::decode(h, b, s).unwrap()
}

const COLD: Answer<'static> = Answer::Aborted {
    reason: AbortReason::ReadBudget,
    call: 0,
};

#[test]
fn lost_answer_keeps_the_last_identity_and_only_that_role_can_resolve() {
    let s = parsed(&budget());
    let mut w = connect(
        &s,
        Role::Owner,
        1,
        &[
            Answer::Time(45),
            Answer::Busy("writer"),
            COLD,
            Answer::Time(5678),
            Answer::Busy("writer"),
        ],
    );
    let mut permits = vec![];
    let outcome = w.publish(
        &calls(&w),
        |turn| {
            permits.push(turn);
            30_000
        },
        |_, _| (),
    );
    let Err(Failure::Unknown {
        pending,
        cause: Error::Receive(TransportError::Closed),
    }) = outcome
    else {
        panic!("{outcome:?}");
    };
    use Attempt::*;
    assert_eq!(permits, [Start, Send, Busy, Cold, Send, Busy]);
    let sent = w.client.into_transport().sent;
    assert_eq!(sent.len(), 7);
    assert_eq!(sent[2], sent[3]);
    assert_eq!(sent[5], sent[6]);
    let Request::Txn { head: a, .. } = request(&s, &sent[2]) else {
        panic!()
    };
    let Request::Txn { head: b, .. } = request(&s, &sent[5]) else {
        panic!()
    };
    assert_eq!(a.expires_ms, 180_045);
    assert_eq!(b.expires_ms, 185_678);
    assert_ne!(a.op_id, b.op_id);
    assert_ne!(a.op_id, [0; 16]);
    assert_eq!(b.deadline_ms, 10_000);
    for (role, store) in [(Role::Owner, 2), (Role::Receive, 1)] {
        let mut other = connect(&s, role, store, &[]);
        assert!(other.resolve(&pending).is_none());
        assert_eq!(other.client.into_transport().sent.len(), 1);
    }
    let mut again = connect(
        &s,
        Role::Owner,
        1,
        &[Answer::Busy("writer"), Answer::Absent],
    );
    assert!(matches!(
        again.resolve(&pending),
        Some(Resolved::Refused(_))
    ));
    assert!(matches!(again.resolve(&pending), Some(Resolved::Absent)));
    let sent = again.client.into_transport().sent;
    assert_eq!(sent[1], sent[2]);
    let Request::Resolve(r) = request(&s, &sent[1]) else {
        panic!()
    };
    assert_eq!(r, pending.receipt);
    assert_eq!(pending.role(), Role::Owner);
    assert_eq!(pending.store, [1; 16]);
    assert_eq!(r.op_id, b.op_id);
    assert_eq!(r.epoch, [2; 16]);
    assert_eq!(r.expires_ms, b.expires_ms);
}

#[test]
fn stop_before_send_and_on_permanent_aborts() {
    let s = parsed(&budget());
    for reason in [
        AbortReason::Budget,
        AbortReason::Footprint,
        AbortReason::Space,
        AbortReason::Constraint(9),
        AbortReason::Expired,
        AbortReason::Deadline,
    ] {
        let mut w = connect(
            &s,
            Role::Owner,
            1,
            &[Answer::Time(1), Answer::Aborted { reason, call: 0 }],
        );
        assert_eq!(
            w.publish(&calls(&w), |_| 800, |_, _| ()),
            Err(Failure::Aborted { reason, call: 0 })
        );
        assert_eq!(w.client.into_transport().sent.len(), 3);
    }
    let mut w = connect(&s, Role::Owner, 1, &[Answer::Time(1)]);
    assert_eq!(
        w.publish(
            &calls(&w),
            |turn| if turn == Attempt::Start { 500 } else { 0 },
            |_, _| ()
        ),
        Err(Failure::Stopped)
    );
    assert_eq!(w.client.into_transport().sent.len(), 2);
    let mut w = connect(&s, Role::Owner, 1, &[Answer::Time(u64::MAX)]);
    assert_eq!(
        w.publish(&calls(&w), |_| 800, |_, _| ()),
        Err(Failure::Exhausted)
    );
    assert_eq!(w.client.into_transport().sent.len(), 2);
}

#[test]
fn cold_retries_end_even_if_busy_intervenes() {
    let s = parsed(&budget());
    let answers: Vec<_> = (0..=16)
        .flat_map(|_| [Answer::Time(10), Answer::Busy("writer"), COLD])
        .collect();
    let mut w = connect(&s, Role::Owner, 1, &answers);
    assert_eq!(
        w.publish(&calls(&w), |_| 800, |_, _| ()),
        Err(Failure::Aborted {
            reason: AbortReason::ReadBudget,
            call: 0
        })
    );
    assert_eq!(w.client.into_transport().sent.len(), 1 + answers.len());
}

#[test]
fn permits_cover_clock_contention_and_known_commits_are_final() {
    let s = parsed(&budget());
    let mut w = connect(
        &s,
        Role::Owner,
        1,
        &[
            Answer::Busy("clock"),
            Answer::Time(1),
            Answer::Busy("writer"),
            Answer::Committed {
                commit_seq: 8,
                withheld: false,
                result: &[],
            },
        ],
    );
    let mut left = [500, 300, 200, 100].into_iter();
    let result = w.publish(&calls(&w), |_| left.next().unwrap(), |seq, _| seq);
    assert_eq!(result, Ok(8));
    let sent = w.client.into_transport().sent;
    assert_eq!(sent.len(), 5);
    let Request::Txn { head, .. } = request(&s, &sent[4]) else {
        panic!()
    };
    assert_eq!(head.deadline_ms, 100);

    let mut w = connect(&s, Role::Owner, 1, &[Answer::Time(1), Answer::Deadline]);
    assert!(matches!(
        w.publish(&calls(&w), |_| 10, |_, _| ()),
        Err(Failure::Unknown { .. })
    ));
    assert_eq!(w.client.into_transport().sent.len(), 3);
}

#[test]
fn a_busy_store_is_asked_until_the_callers_time_is_over() {
    let s = parsed(&budget());
    let answers: Vec<_> = (0..50_000).map(|_| Answer::Busy("clock")).collect();
    let mut w = connect(&s, Role::Owner, 1, &answers);
    let mut left = 50_000;
    let permit = |attempt| {
        left -= u32::from(attempt == Attempt::Busy);
        left
    };
    assert_eq!(
        w.publish(&calls(&w), permit, |_, _| ()),
        Err(Failure::Stopped)
    );
    assert_eq!(w.client.into_transport().sent.len(), answers.len() + 1);
}

#[test]
fn operation_boundaries_and_partial_sends() {
    let s = parsed(&budget());
    let mut w = scripted(
        &s,
        Role::Owner,
        1,
        &[Answer::Time(1), Answer::Busy("writer")],
        [0; 16],
        Some(3),
    );
    assert_eq!(
        w.publish(&calls(&w), |_| 10, |_, _| ()),
        Err(Failure::Client(Error::Send(TransportError::Closed)))
    );
    let sent = w.client.into_transport().sent;
    let Request::Txn { head, .. } = request(&s, &sent[2]) else {
        panic!()
    };
    assert_eq!(head.op_id, 1u128.to_be_bytes());
    let mut w = scripted(&s, Role::Owner, 1, &[Answer::Time(1)], [255; 16], None);
    assert_eq!(
        w.publish(&calls(&w), |_| 10, |_, _| ()),
        Err(Failure::Exhausted)
    );
    assert_eq!(w.client.into_transport().sent.len(), 2);
}

#[test]
fn every_role_exists_and_an_expired_snapshot_says_so() {
    let s = parsed(&budget());
    for role in [Role::Frontend, Role::Receive, Role::Relay, Role::Owner] {
        assert!(s.role(role.name()).is_some());
    }
    let mut w = connect(
        &s,
        Role::Owner,
        1,
        &[
            Answer::Snapshot {
                commit_seq: 7,
                now_ms: 1,
            },
            Answer::Busy("snapshot expired"),
        ],
    );
    w.begin(1000).unwrap();
    let st = w.statement("runtime_admission").unwrap();
    let mut cont = td_db_client::client::Continuation::new();
    assert!(w.query(st, &[], &mut cont, &mut |_| panic!()).is_err());
    assert_eq!(w.message(), "snapshot expired");
}
mod snapshot;
