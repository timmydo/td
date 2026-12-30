//! The client against a scripted server: each request's frame as the
//! codec reads it, each answer checked against its request, the
//! outcome classification of DESIGN.md §12, the bounds a hostile
//! server meets, and no allocation once the client is made.

use super::*;
use crate::wire::tests::{budget, row, schema, Rng};
use crate::wire::{split, Limits, Request, BLOB_MAX, CALLS_MAX, SNAPSHOT_AGE_MAX_MS};
use td_db_types::Value;

/// A server that answers from a script and records what it was sent.
#[derive(Default)]
struct Script {
    answers: Vec<u8>,
    at: usize,
    sent: Vec<u8>,
    /// Fail the write that would begin at this many bytes sent.
    fail_write_at: Option<usize>,
    /// Fail reads from this many bytes of answers on.
    fail_read_at: Option<usize>,
    reads: usize,
}

impl Script {
    fn new() -> Self {
        Self {
            answers: vec![],
            sent: vec![],
            ..Self::default()
        }
    }

    fn woken(&mut self, counters: &[u64]) -> &mut Self {
        let mut buf = vec![0u8; BUF];
        let n = crate::wire::encode_woken(&mut buf, counters).unwrap();
        self.answers.extend_from_slice(&buf[..n]);
        self
    }

    fn answer(&mut self, a: Answer<'_>) -> &mut Self {
        let mut buf = vec![0u8; BUF];
        let n = a.encode(&mut buf).unwrap();
        self.answers.extend_from_slice(&buf[..n]);
        self
    }

    /// The frames sent, in order.
    fn frames(&self) -> Vec<Vec<u8>> {
        let mut out = vec![];
        let mut at = 0;
        while at < self.sent.len() {
            let n = u32::from_le_bytes(self.sent[at..at + 4].try_into().unwrap()) as usize + 4;
            out.push(self.sent[at..at + n].to_vec());
            at += n;
        }
        out
    }
}

impl Transport for &mut Script {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if let Some(at) = self.fail_write_at {
            if self.sent.len() >= at {
                // Part of the frame left before the failure.
                self.sent.extend_from_slice(&bytes[..bytes.len() / 2]);
                return Err(TransportError::Failed(32));
            }
        }
        self.sent.extend_from_slice(bytes);
        Ok(())
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
        self.reads += 1;
        if self.fail_read_at.is_some_and(|f| self.at >= f) {
            return Err(TransportError::TimedOut);
        }
        let end = self.at + buf.len();
        let Some(src) = self.answers.get(self.at..end) else {
            return Err(TransportError::Closed);
        };
        buf.copy_from_slice(src);
        self.at = end;
        Ok(())
    }
}

const DIGEST: [u8; 32] = [0x5A; 32];

fn ready() -> Answer<'static> {
    Answer::Ready(Ready {
        store_id: [1; 16],
        store_epoch: [2; 16],
        schema_version: 1,
        commit_seq: 7,
        limits: Limits {
            blob_max: BLOB_MAX,
            snapshot_age_max_ms: SNAPSHOT_AGE_MAX_MS,
            statement_deadline_ms: 5_000,
            txn_deadline_max_ms: 10_000,
            idle_ms: 60_000,
            txn_pages: 4_096,
        },
    })
}

#[test]
fn hello_presents_the_digest_and_reads_its_answer() {
    let s = schema();
    let mut sc = Script::new();
    sc.answer(ready())
        .answer(Answer::SchemaChanged)
        .answer(Answer::Barrier)
        .answer(Answer::Busy("slots"));
    let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
    let Answer::Ready(want) = ready() else {
        panic!()
    };
    assert_eq!(c.hello(&DIGEST, "mta"), Ok(want));
    assert_eq!(
        c.hello(&DIGEST, "mta"),
        Err(Error::Refused(Refusal::SchemaChanged))
    );
    assert_eq!(
        c.hello(&DIGEST, "mta"),
        Err(Error::Refused(Refusal::Barrier))
    );
    assert_eq!(c.hello(&DIGEST, "mta"), Err(Error::Refused(Refusal::Busy)));
    assert_eq!(c.message(), "slots");
    assert_eq!(
        c.hello(&DIGEST, &"x".repeat(65)),
        Err(Error::Request(WireError::Range("name")))
    );
    drop(c);
    let frames = sc.frames();
    assert_eq!(frames.len(), 4);
    let (h, body) = split(&frames[0]).unwrap();
    let Request::Hello {
        protocol,
        digest,
        name,
    } = Request::decode(h, body, &s).unwrap()
    else {
        panic!()
    };
    assert_eq!((protocol, *digest, name), (PROTOCOL, DIGEST, "mta"));
}

#[test]
fn hello_takes_only_a_whole_refusal_of_what_it_could_not_send() {
    let s = schema();
    for whole in [true, false] {
        let mut sc = Script::new();
        sc.answer(Answer::Busy("connections"));
        if !whole {
            // Its text is no UTF-8.
            *sc.answers.last_mut().unwrap() = 0xff;
        }
        sc.fail_write_at = Some(0);
        let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
        let want = if whole {
            Error::Refused(Refusal::Busy)
        } else {
            Error::Send(TransportError::Failed(32))
        };
        assert_eq!(c.hello(&DIGEST, "mta"), Err(want));
        assert_eq!(c.message(), if whole { "connections" } else { "" });
        assert_eq!(c.hello(&DIGEST, "mta"), Err(Error::Closed));
    }
}

#[test]
fn an_answer_not_the_requests_leaves_the_client_closed() {
    let s = schema();
    let cases: Vec<(Vec<u8>, Error)> = vec![
        (
            {
                let mut sc = Script::new();
                sc.answer(Answer::Time(1));
                sc.answers
            },
            Error::Protocol(WireError::Unexpected(Kind::Time)),
        ),
        (
            // SchemaChanged is Hello's, Query's and Txn's alone.
            {
                let mut sc = Script::new();
                sc.answer(Answer::Barrier);
                sc.answers
            },
            Error::Protocol(WireError::Unexpected(Kind::Barrier)),
        ),
        (
            {
                let mut f = 3u32.to_le_bytes().to_vec();
                f.extend([0x40, 0, 0, 0]);
                f
            },
            Error::Protocol(WireError::Length(3)),
        ),
        (
            {
                let mut sc = Script::new();
                sc.answer(Answer::Time(1));
                sc.answers[4] = Kind::Now as u8;
                sc.answers
            },
            Error::Protocol(WireError::Unexpected(Kind::Now)),
        ),
        (
            {
                let mut sc = Script::new();
                sc.answer(Answer::Time(1));
                sc.answers.truncate(10);
                sc.answers
            },
            Error::Receive(TransportError::Closed),
        ),
    ];
    for (answers, want) in cases {
        let mut sc = Script::new();
        sc.answers = answers;
        let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
        assert_eq!(c.begin(1_000), Err(want));
        assert_eq!(c.now(), Err(Error::Closed));
        let o = c.txn(&head(), &[]);
        assert_eq!(o, Outcome::NotSent(Error::Closed));
    }
}

fn head() -> TxnHead {
    TxnHead {
        op_id: [9; 16],
        epoch: [2; 16],
        expires_ms: 1_000,
        deadline_ms: 5_000,
    }
}

#[test]
fn queries_page_and_carry_their_continuation_verbatim() {
    let s = schema();
    let many = s.statement("many").unwrap();
    let shape = Shape::query(&s, many).unwrap();
    let r = |id: u64, t: Option<&str>| {
        row(
            &shape,
            &[Value::Uint(id), t.map_or(Value::Null, Value::Text)],
        )
    };
    let mut two = r(1, Some("a"));
    two.extend(r(2, None));
    let three = r(3, Some("é"));
    let four = r(4, None);
    let token = [0xC5u8; 300];
    let mut sc = Script::new();
    sc.answer(Answer::Rows(&two))
        .answer(Answer::Rows(&three))
        .answer(Answer::Done {
            partial: true,
            rows: 3,
            work: 11,
            continuation: &token,
        })
        .answer(Answer::Rows(&four))
        .answer(Answer::Aborted {
            reason: AbortReason::Handles,
            call: 0,
        })
        .answer(Answer::Rows(&four))
        .answer(Answer::Done {
            partial: false,
            rows: 1,
            work: 2,
            continuation: &[],
        })
        .answer(Answer::Aborted {
            reason: AbortReason::Constraint(0),
            call: 0,
        })
        .answer(Answer::SchemaChanged);
    let ids = [Value::Uint(1), Value::Uint(2)];
    let args = [Arg::Array(&ids)];
    let mut cont = Continuation::new();
    let mut got: Vec<Vec<u8>> = vec![];
    {
        let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
        let mut sink = |row: Row<'_>| got.push(row.bytes().to_vec());
        let d = c.query(many, &args, &mut cont, &mut sink).unwrap();
        assert_eq!(
            d,
            Done {
                partial: true,
                rows: 3,
                work: 11
            }
        );
        assert_eq!(cont.as_bytes(), token);
        assert_eq!(
            c.query(many, &args, &mut cont, &mut sink),
            Err(Error::Aborted(AbortReason::Handles))
        );
        assert_eq!(cont.as_bytes(), token);
        let d = c.query(many, &args, &mut cont, &mut sink).unwrap();
        assert!(!d.partial && d.rows == 1);
        assert!(cont.is_empty());
        assert_eq!(
            c.query(many, &args, &mut cont, &mut sink),
            Err(Error::Aborted(AbortReason::Constraint(0)))
        );
        assert_eq!(
            c.query(many, &args, &mut cont, &mut sink),
            Err(Error::Refused(Refusal::SchemaChanged))
        );
        // A command is not a query; nothing is sent.
        assert_eq!(
            c.query(s.statement("put").unwrap(), &[], &mut cont, &mut sink),
            Err(Error::Request(WireError::Statement))
        );
    }
    assert_eq!(
        got,
        [r(1, Some("a")), r(2, None), three, four.clone(), four]
    );
    let frames = sc.frames();
    assert_eq!(frames.len(), 5);
    let (h, body) = split(&frames[2]).unwrap();
    let Request::Query { continuation, .. } = Request::decode(h, body, &s).unwrap() else {
        panic!()
    };
    assert_eq!(continuation, Some(&token[..]));
    let (h, body) = split(&frames[0]).unwrap();
    let Request::Query { continuation, .. } = Request::decode(h, body, &s).unwrap() else {
        panic!()
    };
    assert_eq!(continuation, None);
}

#[test]
fn a_page_the_server_miscounts_or_mistypes_is_refused() {
    let s = schema();
    let many = s.statement("many").unwrap();
    let counted = s.statement("counted").unwrap();
    let shape = Shape::query(&s, many).unwrap();
    let one = row(&shape, &[Value::Uint(1), Value::Null]);
    let mut bad = one.clone();
    bad[0] = 0b11; // `id` is not nullable
    let c4 = 4u32.to_le_bytes();
    let done = |rows| Answer::Done {
        partial: false,
        rows,
        work: 0,
        continuation: &[],
    };
    let cases: Vec<(u16, Vec<Answer<'_>>, WireError)> = vec![
        (
            many,
            vec![Answer::Rows(&one), done(2)],
            WireError::Range("rows"),
        ),
        (
            many,
            vec![Answer::Rows(&bad)],
            WireError::Value("null in a non-null item"),
        ),
        (
            counted,
            vec![Answer::Rows(&c4), Answer::Rows(&c4)],
            WireError::Range("rows"),
        ),
        (
            many,
            vec![Answer::Aborted {
                reason: AbortReason::Constraint(0),
                call: 1,
            }],
            WireError::Unexpected(Kind::Aborted),
        ),
        (
            many,
            vec![Answer::Aborted {
                reason: AbortReason::ReadBudget,
                call: 0,
            }],
            WireError::Unexpected(Kind::Aborted),
        ),
        (
            many,
            vec![Answer::Aborted {
                reason: AbortReason::Expired,
                call: 0,
            }],
            WireError::Unexpected(Kind::Aborted),
        ),
        (
            many,
            vec![Answer::Ended],
            WireError::Unexpected(Kind::Ended),
        ),
    ];
    let ids = [Value::Uint(1)];
    for (st, answers, want) in cases {
        let mut sc = Script::new();
        for a in answers {
            sc.answer(a);
        }
        let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
        let args: &[Arg<'_>] = if st == many {
            &[Arg::Array(&ids)]
        } else {
            &[Arg::Value(Value::Uint(1))]
        };
        let r = c.query(st, args, &mut Continuation::new(), &mut |_| {});
        assert_eq!(r, Err(Error::Protocol(want)));
        assert_eq!(c.now(), Err(Error::Closed));
    }
}

#[test]
fn a_server_streaming_rows_without_end_meets_the_page_bound() {
    let s = schema();
    let many = s.statement("many").unwrap();
    let shape = Shape::query(&s, many).unwrap();
    let one = row(&shape, &[Value::Uint(1), Value::Null]);
    let per = BODY_MAX / one.len();
    let body: Vec<u8> = one.iter().copied().cycle().take(per * one.len()).collect();
    let mut sc = Script::new();
    for _ in 0..4 {
        sc.answer(Answer::Rows(&body));
    }
    let mut n = 0u64;
    {
        let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
        let ids = [Value::Uint(1)];
        let r = c.query(
            many,
            &[Arg::Array(&ids)],
            &mut Continuation::new(),
            &mut |_| n += 1,
        );
        assert_eq!(r, Err(Error::Protocol(WireError::Range("rows"))));
    }
    // The frames up to the bound, each a head and a body read.
    let frames = ROWS_MAX as usize / per + 1;
    assert!(per * (frames - 1) <= ROWS_MAX as usize && per * frames > ROWS_MAX as usize);
    assert_eq!(sc.reads, frames * 2);
    assert!(n <= u64::from(ROWS_MAX));
}

fn calls(s: &Schema<'_>) -> (u16, u16) {
    (s.statement("one").unwrap(), s.statement("nothing").unwrap())
}

#[test]
fn transactions_classify_as_designed() {
    let s = schema();
    let (one, nothing) = calls(&s);
    let shape = match crate::wire::Returns::of(&s, one).unwrap() {
        crate::wire::Returns::Row(sh) => sh,
        r => panic!("{r:?}"),
    };
    let result = row(&shape, &[Value::Uint(5), Value::Text("x")]);
    let mut wrong = result.clone();
    wrong.push(0);
    let msg = Answer::Busy;
    use Class::*;
    // An answer; the outcome's kind; its class on a first send and on a
    // resend.
    type Case<'a> = (Answer<'a>, &'static str, Class, Class);
    let cases: Vec<Case<'_>> = vec![
        (
            Answer::Committed {
                commit_seq: 4,
                withheld: false,
                result: &result,
            },
            "Committed",
            Committed,
            Committed,
        ),
        (
            Answer::Committed {
                commit_seq: 4,
                withheld: false,
                result: &wrong,
            },
            "Unknown",
            Resolve,
            Resolve,
        ),
        (
            Answer::Committed {
                commit_seq: 4,
                withheld: true,
                result: &[],
            },
            "Unknown",
            Resolve,
            Resolve,
        ),
        (
            Answer::Aborted {
                reason: AbortReason::Constraint(3),
                call: 1,
            },
            "Aborted",
            NotApplied,
            Resolve,
        ),
        (
            Answer::Aborted {
                reason: AbortReason::Constraint(3),
                call: 2,
            },
            "Unknown",
            Resolve,
            Resolve,
        ),
        (
            Answer::Aborted {
                reason: AbortReason::ReadBudget,
                call: 1,
            },
            "Aborted",
            NotApplied,
            Resolve,
        ),
        (
            Answer::Aborted {
                reason: AbortReason::ReadBudget,
                call: 2,
            },
            "Unknown",
            Resolve,
            Resolve,
        ),
        (
            Answer::Aborted {
                reason: AbortReason::Abandoned,
                call: 0,
            },
            "Aborted",
            NotApplied,
            NotApplied,
        ),
        (
            Answer::Aborted {
                reason: AbortReason::Expired,
                call: 0,
            },
            "Aborted",
            NotApplied,
            Resolve,
        ),
        (
            Answer::Aborted {
                reason: AbortReason::EpochChanged,
                call: 0,
            },
            "Aborted",
            NotApplied,
            Resolve,
        ),
        (
            Answer::Aborted {
                reason: AbortReason::Handles,
                call: 0,
            },
            "Unknown",
            Resolve,
            Resolve,
        ),
        (msg("queue"), "Refused", Retry, Resolve),
        (Answer::Denied("grant"), "Refused", NotApplied, Resolve),
        (Answer::TooLarge, "Refused", NotApplied, Resolve),
        (Answer::SchemaChanged, "Refused", NotApplied, Resolve),
        (Answer::Deadline, "Unknown", Resolve, Resolve),
        (Answer::Fatal("io"), "Unknown", Resolve, Resolve),
        (
            Answer::Corrupt {
                blob: None,
                message: "",
            },
            "Unknown",
            Resolve,
            Resolve,
        ),
        (Answer::Barrier, "Unknown", Resolve, Resolve),
        (Answer::Absent, "Unknown", Resolve, Resolve),
        (Answer::Rows(&result), "Unknown", Resolve, Resolve),
    ];
    let args = [Arg::Value(Value::Uint(5)), Arg::Value(Value::Text("x"))];
    let one_arg = [Arg::Value(Value::Uint(1))];
    let txn = [
        CallIn {
            statement: one,
            args: &args,
        },
        CallIn {
            statement: nothing,
            args: &one_arg,
        },
    ];
    for (a, kind, first, resend) in cases {
        let mut sc = Script::new();
        sc.answer(a);
        let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
        let o = c.txn(&head(), &txn);
        let k = match o {
            Outcome::Committed { result: r, .. } => {
                assert_eq!(r, &result[..]);
                "Committed"
            }
            Outcome::Aborted { .. } => "Aborted",
            Outcome::Refused(_) => "Refused",
            Outcome::NotSent(_) => "NotSent",
            Outcome::Unknown(_) => "Unknown",
        };
        assert_eq!(k, kind, "{a:?}");
        assert_eq!((o.class(false), o.class(true)), (first, resend), "{a:?}");
        // A malformed answer closes the connection; any other leaves it
        // open.
        let closed = matches!(o, Outcome::Unknown(Error::Protocol(_)));
        assert_eq!(c.now() == Err(Error::Closed), closed, "{a:?}");
    }
    // Not sent: a transport that fails part way, a request that does
    // not encode, a closed client.
    let mut sc = Script::new();
    sc.fail_write_at = Some(0);
    let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
    let o = c.txn(&head(), &txn);
    assert_eq!(o, Outcome::NotSent(Error::Send(TransportError::Failed(32))));
    assert_eq!((o.class(false), o.class(true)), (Retry, Resolve));
    let o = c.txn(&head(), &txn);
    assert_eq!(o, Outcome::NotSent(Error::Closed));
    assert_eq!((o.class(false), o.class(true)), (Retry, Resolve));
    // Refusals the client reports as unknown are classified so wherever
    // they appear: only Denied, TooLarge and SchemaChanged are
    // definite.
    for r in [
        Refusal::Deadline,
        Refusal::Corrupt { blob: None },
        Refusal::Fatal,
        Refusal::Barrier,
    ] {
        let o = Outcome::Refused(r);
        assert_eq!((o.class(false), o.class(true)), (Resolve, Resolve), "{r:?}");
    }
    let mut sc = Script::new();
    let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
    let bad = [CallIn {
        statement: one,
        args: &one_arg,
    }];
    let o = c.txn(&head(), &bad);
    assert_eq!(
        o,
        Outcome::NotSent(Error::Request(WireError::Range(
            "an argument per parameter"
        )))
    );
    assert_eq!((o.class(false), o.class(true)), (NotApplied, Resolve));
    let too_many = [txn[1]; CALLS_MAX + 1];
    assert!(matches!(
        c.txn(&head(), &too_many),
        Outcome::NotSent(Error::Request(_))
    ));
    // Sent and lost: the answer never comes.
    let o = c.txn(&head(), &txn);
    assert_eq!(o, Outcome::Unknown(Error::Receive(TransportError::Closed)));
    assert_eq!((o.class(false), o.class(true)), (Resolve, Resolve));
    drop(c);
    // Requests that do not encode were never written.
    assert_eq!(sc.frames().len(), 1);
}

#[test]
fn resolve_answers_as_designed() {
    let s = schema();
    let r = Resolve {
        op_id: [9; 16],
        epoch: [2; 16],
        expires_ms: 1_000,
    };
    let res = [1u8, 2, 3];
    let cases: Vec<(Answer<'_>, Resolved<'_>)> = vec![
        (
            Answer::Committed {
                commit_seq: 3,
                withheld: false,
                result: &res,
            },
            Resolved::Committed {
                commit_seq: 3,
                result: Some(&res),
            },
        ),
        (
            Answer::Committed {
                commit_seq: 3,
                withheld: true,
                result: &[],
            },
            Resolved::Committed {
                commit_seq: 3,
                result: None,
            },
        ),
        (
            Answer::Aborted {
                reason: AbortReason::Abandoned,
                call: 0,
            },
            Resolved::Aborted(AbortReason::Abandoned),
        ),
        (
            Answer::Aborted {
                reason: AbortReason::Mismatch,
                call: 0,
            },
            Resolved::Aborted(AbortReason::Mismatch),
        ),
        (Answer::Absent, Resolved::Absent),
        (Answer::Forgotten, Resolved::Forgotten),
        (Answer::Busy(""), Resolved::Refused(Refusal::Busy)),
        (
            Answer::Aborted {
                reason: AbortReason::Constraint(1),
                call: 0,
            },
            Resolved::Lost(Error::Protocol(WireError::Unexpected(Kind::Aborted))),
        ),
        (
            Answer::SchemaChanged,
            Resolved::Lost(Error::Protocol(WireError::Unexpected(Kind::SchemaChanged))),
        ),
    ];
    for (a, want) in cases {
        let mut sc = Script::new();
        sc.answer(a);
        let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
        // Compare with the result copied out of the client's buffer.
        let got = c.resolve(&r);
        let same = match (got, want) {
            (
                Resolved::Committed {
                    commit_seq: a,
                    result: x,
                },
                Resolved::Committed {
                    commit_seq: b,
                    result: y,
                },
            ) => a == b && x == y,
            (g, w) => g == w,
        };
        assert!(same, "{a:?}");
    }
    let mut sc = Script::new();
    let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
    assert_eq!(
        c.resolve(&r),
        Resolved::Lost(Error::Receive(TransportError::Closed))
    );
    drop(c);
    let frames = sc.frames();
    let (h, body) = split(&frames[0]).unwrap();
    let Request::Resolve(sent) = Request::decode(h, body, &s).unwrap() else {
        panic!()
    };
    assert_eq!(sent, r);
}

/// An upload the store has no room for aborts `Space`, which a caller
/// tells from `Busy`, and the connection goes on; another abort is a
/// protocol error.
#[test]
fn an_upload_without_room_aborts_space() {
    let s = schema();
    let mut sc = Script::new();
    sc.answer(Answer::Aborted {
        reason: AbortReason::Space,
        call: 0,
    })
    .answer(Answer::Time(5))
    .answer(Answer::Aborted {
        reason: AbortReason::Invalid,
        call: 0,
    });
    let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
    assert_eq!(
        c.blob_begin(150, &[3; 32], 1_000),
        Err(Error::Aborted(AbortReason::Space))
    );
    assert_eq!(c.now(), Ok(5));
    assert_eq!(
        c.blob_begin(150, &[3; 32], 1_000),
        Err(Error::Protocol(WireError::Unexpected(Kind::Aborted)))
    );
}

#[test]
fn snapshots_clock_waits_and_blobs() {
    let s = schema();
    let data = [7u8; 100];
    let mut sc = Script::new();
    sc.answer(Answer::Snapshot {
        commit_seq: 4,
        now_ms: 5,
    })
    .answer(Answer::Ended)
    .answer(Answer::Time(99))
    .woken(&[1, 2])
    .answer(Answer::Uploading)
    .answer(Answer::Ticket(&[3; 32]))
    .answer(Answer::Bytes(&data[..10]))
    .answer(Answer::Aborted {
        reason: AbortReason::Invalid,
        call: 0,
    })
    .answer(Answer::Bytes(&data));
    let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
    assert_eq!(
        c.begin(1_000),
        Ok(Snapshot {
            commit_seq: 4,
            now_ms: 5
        })
    );
    assert_eq!(c.end(), Ok(()));
    assert_eq!(c.now(), Ok(99));
    let mut counters = [0u64; 2];
    assert_eq!(c.wait(&[(0, 1), (1, 1)], 100, &mut counters), Ok(()));
    assert_eq!(counters, [1, 2]);
    assert_eq!(c.blob_data(&data), Err(Error::Closed));
    c.blob_begin(150, &[3; 32], 1_000).unwrap();
    // Out of order while uploading.
    assert_eq!(c.now(), Err(Error::Closed));
    c.blob_data(&data).unwrap();
    assert_eq!(
        c.blob_data(&data),
        Err(Error::Request(WireError::Range("blob data")))
    );
    c.blob_data(&data[..50]).unwrap();
    assert_eq!(c.blob_end(), Ok([3; 32]));
    let mut out = [0u8; 20];
    assert_eq!(c.blob_read(&[3; 32], 0, &mut out), Ok(10));
    assert_eq!(out[..10], data[..10]);
    assert_eq!(
        c.blob_read(&[3; 32], 0, &mut out),
        Err(Error::Aborted(AbortReason::Invalid))
    );
    // More bytes than asked.
    assert_eq!(
        c.blob_read(&[3; 32], 0, &mut out),
        Err(Error::Protocol(WireError::Unexpected(Kind::Bytes)))
    );
    drop(c);
    let kinds: Vec<Kind> = sc
        .frames()
        .iter()
        .map(|f| split(f).unwrap().0.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            Kind::Begin,
            Kind::End,
            Kind::Now,
            Kind::Wait,
            Kind::BlobBegin,
            Kind::BlobData,
            Kind::BlobData,
            Kind::BlobEnd,
            Kind::BlobRead,
            Kind::BlobRead,
            Kind::BlobRead,
        ]
    );
    // A woken of another count.
    let mut sc = Script::new();
    sc.woken(&[1]);
    let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
    assert_eq!(
        c.wait(&[(0, 1), (1, 1)], 100, &mut counters),
        Err(Error::Protocol(WireError::Unexpected(Kind::Woken)))
    );
}

#[test]
fn steady_state_calls_allocate_nothing() {
    let s = schema();
    let many = s.statement("many").unwrap();
    let (one, _) = calls(&s);
    let shape = Shape::query(&s, many).unwrap();
    let r1 = row(&shape, &[Value::Uint(1), Value::Null]);
    let ret = match crate::wire::Returns::of(&s, one).unwrap() {
        crate::wire::Returns::Row(sh) => row(&sh, &[Value::Uint(5), Value::Text("x")]),
        r => panic!("{r:?}"),
    };
    let mut sc = Script::new();
    sc.answer(ready())
        .answer(Answer::Rows(&r1))
        .answer(Answer::Done {
            partial: true,
            rows: 1,
            work: 1,
            continuation: &[1; 64],
        })
        .answer(Answer::Done {
            partial: false,
            rows: 0,
            work: 1,
            continuation: &[],
        })
        .answer(Answer::Committed {
            commit_seq: 1,
            withheld: false,
            result: &ret,
        })
        .answer(Answer::Forgotten)
        .answer(Answer::Busy("full"));
    let b = td_alloc::Budget::with_reservation_limit(64 << 20, 128).unwrap();
    let mut c = Client::new(&mut sc, &s, &b).unwrap();
    assert!((0..=128).any(|_| td_alloc::Reservations::admit_allocation(&b).is_err()));
    let used = b.used();
    let ids = [Value::Uint(1)];
    let args = [Arg::Value(Value::Uint(5)), Arg::Value(Value::Text("x"))];
    let mut rows = 0;
    {
        c.hello(&DIGEST, "t").unwrap();
        let mut cont = Continuation::new();
        loop {
            let d = c
                .query(many, &[Arg::Array(&ids)], &mut cont, &mut |_| rows += 1)
                .unwrap();
            if !d.partial {
                break;
            }
        }
        let o = c.txn(
            &head(),
            &[CallIn {
                statement: one,
                args: &args,
            }],
        );
        assert!(matches!(o, Outcome::Committed { .. }));
        assert_eq!(
            c.resolve(&Resolve {
                op_id: [1; 16],
                epoch: [2; 16],
                expires_ms: 3
            }),
            Resolved::Forgotten
        );
        assert_eq!(c.now(), Err(Error::Refused(Refusal::Busy)));
        assert_eq!(c.message(), "full");
    }
    assert_eq!(rows, 1);
    assert_eq!(b.used(), used);
}

#[test]
fn a_client_from_a_spent_budget_is_refused() {
    let s = schema();
    let mut sc = Script::new();
    let small = td_alloc::Budget::new(64 << 10).unwrap();
    assert!(matches!(
        Client::new(&mut sc, &s, &small),
        Err(Error::Request(WireError::Space))
    ));
    let mut rng = Rng(7);
    // Seeded garbage answers never panic the client.
    for _ in 0..2_000 {
        let n = rng.below(64) as usize;
        let mut sc = Script::new();
        sc.answers = (0..n).map(|_| rng.next() as u8).collect();
        if n >= 8 && rng.below(2) == 0 {
            sc.answers[..4].copy_from_slice(&((n - 4) as u32).to_le_bytes());
            sc.answers[6] = 0;
            sc.answers[7] = 0;
        }
        let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
        let _ = c.hello(&DIGEST, "f");
        let _ = c.query(
            s.statement("every").unwrap(),
            &[Arg::Value(Value::Uint(1))],
            &mut Continuation::new(),
            &mut |r| {
                r.iter().for_each(drop);
            },
        );
        let _ = c.txn(&head(), &[]);
    }
}

#[test]
fn a_message_is_the_last_answers_alone() {
    let s = schema();
    let mut sc = Script::new();
    sc.answer(Answer::Busy("first"))
        .answer(Answer::Busy("first"))
        .answer(Answer::Denied("second"));
    // A head whose body, the length of the last one, never comes.
    sc.answers
        .extend_from_slice(&[11, 0, 0, 0, Kind::Fatal as u8, 0, 0, 0]);
    let mut c = Client::new(&mut sc, &s, &budget()).unwrap();
    assert_eq!(c.message(), "");
    assert_eq!(c.now(), Err(Error::Refused(Refusal::Busy)));
    assert_eq!(c.message(), "first");
    // Refused before sending: no answer, no message.
    assert_eq!(c.blob_data(&[1]), Err(Error::Closed));
    assert_eq!(c.message(), "");
    assert_eq!(c.now(), Err(Error::Refused(Refusal::Busy)));
    assert!(c.hello(&DIGEST, &"x".repeat(65)).is_err());
    assert_eq!(c.message(), "");
    assert_eq!(c.now(), Err(Error::Refused(Refusal::Denied)));
    assert_eq!(c.message(), "second");
    // A new head read over the old body, then the read fails.
    assert_eq!(c.now(), Err(Error::Receive(TransportError::Closed)));
    assert_eq!(c.message(), "");
    assert_eq!(c.now(), Err(Error::Closed));
    assert_eq!(c.message(), "");
}
