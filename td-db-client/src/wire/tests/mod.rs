//! The codec's oracles (DESIGN.md §19, "Decoders"): every frame and
//! every type round-trips, edge values included; each rule refuses a
//! case of its own, typed; seeded random bytes and mutations of valid
//! frames never panic, and a mutation the decoder accepts re-encodes to
//! itself; nothing allocates.

use super::*;
use crate::schema::Schema;
use td_db_types::{Type, Value};

/// Every column type, as a parameter, a nullable one, an array and a
/// result item.
pub(crate) const SCHEMA: &str = "store t version 1;
role r; channel c0; channel c1; abort nope = 3;
table all {
    id u32, b bool, u8c u8, u16c u16, u32c u32, u64c u64, i i64, t time,
    fb bytes(4), vb bytes(..8), tx text(8), bl blob, nb bool?, ntx text(8)?,
    wide bytes(1024)?,
    primary key (id),
}
query every(id u32) for r {
    select b, u8c, u16c, u32c, u64c, i, t, fb, vb, tx, bl, nb, ntx
    from all where id = $id }
query counted(id u32) for r { select count(*) from all where id >= $id limit 10 }
query many(ids [u32; 8]) for r { select id, ntx from all where id in $ids limit 8 }
command put(id u32, b bool, u8c u8, u16c u16, u32c u32, u64c u64, i i64,
            t time, fb bytes(4), vb bytes(..8), tx text(8), bl blob,
            nb bool?, ntx text(8)?, big text(65535)?, wide bytes(1024)?) for r {
    -- $big is past a row: a parameter's bound is its own.
    insert all (id, b, u8c, u16c, u32c, u64c, i, t, fb, vb, tx, bl, nb, ntx,
                wide)
        values ($id, $b, $u8c, $u16c, $u32c, $u64c, $i, $t, $fb, $vb, $tx,
                $bl, $nb, $ntx, $wide);
}
command arrays(a [bool; 4], b [u8; 4], c [u16; 4], d [u32; 4], e [u64; 4],
               f [i64; 4], g [time; 4], h [bytes(4); 4], j [bytes(..8); 4],
               k [text(8); 1024], l [text(255); 1024]) for r {
    for x in $d { delete from all where id = x; }
}
command bump(id u32) for r {
    let x = update all set u64c = u64c + 1 where id = $id returning u64c, ntx;
    return x;
}
command one(id u32, t text(8)) for r { return $id, $t; }
command nothing(id u32) for r { delete from all where id = $id; }
command counting(id u32) for r {
    let n = select count(*) from all where id >= $id limit 10;
    return n;
}
";

pub(crate) fn budget() -> td_alloc::Budget {
    td_alloc::Budget::new(64 << 20).unwrap()
}

pub(crate) fn schema() -> Schema<'static> {
    match Schema::parse(SCHEMA.as_bytes(), &budget()) {
        Ok(s) => s,
        Err(e) => panic!("{e} {:?}", e.kind),
    }
}

/// A small seeded generator.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Encode `values` as a row of `shape`, as the executor writes one.
pub(crate) fn row(shape: &Shape, values: &[Value<'_>]) -> Vec<u8> {
    let mut buf = vec![0u8; BUF];
    let mut w = Writer {
        buf: &mut buf,
        at: 0,
    };
    if shape.is_count() {
        let Value::Uint(n) = values[0] else { panic!() };
        w.u32(n as u32).unwrap();
    } else {
        let mut map = vec![0u8; values.len().div_ceil(8)];
        for (i, v) in values.iter().enumerate() {
            if v.is_null() {
                map[i / 8] |= 1 << (i % 8);
            }
        }
        w.bytes(&map).unwrap();
        for (i, v) in values.iter().enumerate() {
            if !v.is_null() {
                value::put_value(&mut w, shape.item(i).unwrap().0, *v).unwrap();
            }
        }
    }
    let n = w.at;
    buf.truncate(n);
    buf
}

fn frame_of(f: impl FnOnce(&mut [u8]) -> Result<usize, WireError>) -> Vec<u8> {
    let mut buf = vec![0u8; BUF];
    let n = f(&mut buf).unwrap();
    buf.truncate(n);
    buf
}

fn request<'a>(s: &'a Schema<'_>, frame: &'a [u8]) -> Result<Request<'a>, WireError> {
    let (h, body) = split(frame)?;
    Request::decode(h, body, s)
}

fn answer(frame: &[u8]) -> Result<Answer<'_>, WireError> {
    let (h, body) = split(frame)?;
    Answer::decode(h, body)
}

/// A request decodes and encodes back to the same bytes.
fn request_round_trip(s: &Schema<'_>, frame: &[u8]) {
    let req = request(s, frame).unwrap();
    let again = frame_of(|b| req.encode(b));
    assert_eq!(again, frame, "{req:?}");
}

fn answer_round_trip(a: Answer<'_>) -> Vec<u8> {
    let f = frame_of(|b| a.encode(b));
    let back = answer(&f).unwrap();
    assert_eq!(back, a);
    f
}

const ID: [u8; 32] = [0xAB; 32];

/// A value's debug form, which outlives its bytes.
fn owned(v: Value<'_>) -> String {
    format!("{v:?}")
}

fn put_args<'a>(
    by: &'a [u8; 4],
    vb: &'a [u8],
    tx: &'a str,
    big: Option<&'a str>,
    wide: Option<&'a [u8]>,
    extreme: bool,
) -> Vec<Arg<'a>> {
    let (u, i) = if extreme {
        (u64::MAX, i64::MIN)
    } else {
        (0, i64::MAX)
    };
    vec![
        Arg::Value(Value::Uint(u64::from(u32::MAX))),
        Arg::Value(Value::Bool(extreme)),
        Arg::Value(Value::Uint(if extreme { 255 } else { 0 })),
        Arg::Value(Value::Uint(if extreme { 65_535 } else { 0 })),
        Arg::Value(Value::Uint(u64::from(u32::MAX))),
        Arg::Value(Value::Uint(u)),
        Arg::Value(Value::Int(i)),
        Arg::Value(Value::Time(if extreme { i64::MAX } else { i64::MIN })),
        Arg::Value(Value::Bytes(by)),
        Arg::Value(Value::Bytes(vb)),
        Arg::Value(Value::Text(tx)),
        Arg::Value(Value::Blob(&ID)),
        Arg::Value(if extreme {
            Value::Null
        } else {
            Value::Bool(true)
        }),
        Arg::Value(Value::Null),
        Arg::Value(big.map_or(Value::Null, Value::Text)),
        Arg::Value(wide.map_or(Value::Null, Value::Bytes)),
    ]
}

#[test]
fn every_value_type_round_trips_with_its_edges() {
    let s = schema();
    let put = s.statement("put").unwrap();
    let big = "é".repeat(32_767) + "x";
    assert_eq!(big.len(), 65_535);
    let wide = [7u8; 1024];
    let cases = [
        put_args(&[1, 2, 3, 4], b"", "", None, None, false),
        put_args(
            &[0, 0, 0, 0],
            &[0, 255, 0, 1, 2, 3, 4, 5],
            "ünï8b",
            Some(&big),
            Some(&wide),
            true,
        ),
    ];
    let head = TxnHead {
        op_id: [1; 16],
        epoch: [2; 16],
        expires_ms: u64::MAX,
        deadline_ms: TXN_DEADLINE_MAX_MS,
    };
    for args in &cases {
        let mut buf = vec![0u8; BUF];
        let calls = [CallIn {
            statement: put,
            args,
        }];
        let n = encode_txn(&mut buf, &s, &head, &calls).unwrap();
        let f = &buf[..n];
        request_round_trip(&s, f);
        let Request::Txn { head: h, calls: c } = request(&s, f).unwrap() else {
            panic!()
        };
        assert_eq!(h, head);
        assert_eq!(c.len(), 1);
        let call = c.get(0).unwrap();
        assert_eq!(call.statement, put);
        let got: Vec<ArgRef<'_>> = call.args.iter().collect();
        assert_eq!(got.len(), args.len());
        for (g, a) in got.iter().zip(args.iter()) {
            let Arg::Value(v) = a else { panic!() };
            assert_eq!(*g, ArgRef::Value(*v));
        }
        assert!(c.get(1).is_none());
    }
}

#[test]
fn arrays_round_trip_at_one_and_at_their_bound() {
    let s = schema();
    let st = s.statement("arrays").unwrap();
    let texts: Vec<String> = (0..1024).map(|i| "t".repeat(i % 9)).collect();
    let tv: Vec<Value<'_>> = texts.iter().map(|t| Value::Text(t)).collect();
    let empties: Vec<Value<'_>> = (0..1024).map(|_| Value::Text("")).collect();
    let by = [[1u8, 2, 3, 4], [0; 4], [255; 4], [9; 4]];
    let vbs: [&[u8]; 4] = [b"", b"\0", b"12345678", b"a"];
    let sets: Vec<Vec<Vec<Value<'_>>>> = vec![
        // One element each, the text arrays empty strings.
        vec![
            vec![Value::Bool(true)],
            vec![Value::Uint(255)],
            vec![Value::Uint(65_535)],
            vec![Value::Uint(u64::from(u32::MAX))],
            vec![Value::Uint(u64::MAX)],
            vec![Value::Int(i64::MIN)],
            vec![Value::Time(i64::MAX)],
            vec![Value::Bytes(&by[0])],
            vec![Value::Bytes(b"")],
            vec![Value::Text("")],
            vec![Value::Text("")],
        ],
        // Each at its bound.
        vec![
            vec![
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(false),
                Value::Bool(true),
            ],
            (0..4).map(|i| Value::Uint(i * 85)).collect(),
            (0..4).map(|i| Value::Uint(i * 21_845)).collect(),
            (0..4).map(|i| Value::Uint(i * 1_431_655_765)).collect(),
            (0..4).map(|i| Value::Uint(u64::MAX - i)).collect(),
            (0..4).map(|i| Value::Int(i64::MIN + i)).collect(),
            (0..4).map(|i| Value::Time(i - 2)).collect(),
            by.iter().map(|b| Value::Bytes(b)).collect(),
            vbs.iter().map(|b| Value::Bytes(b)).collect(),
            tv.clone(),
            empties.clone(),
        ],
    ];
    for set in &sets {
        let args: Vec<Arg<'_>> = set.iter().map(|v| Arg::Array(v)).collect();
        let mut buf = vec![0u8; BUF];
        let n = encode_args(&mut buf, params(&s, st), &args).unwrap();
        let a = Args::parse(params(&s, st), &buf[..n]).unwrap();
        assert_eq!(a.bytes(), &buf[..n]);
        for (i, want) in set.iter().enumerate() {
            let Some(ArgRef::Array(arr)) = a.get(i) else {
                panic!("{i}")
            };
            assert_eq!(arr.len(), want.len());
            assert_eq!(arr.iter().collect::<Vec<_>>(), *want, "{i}");
            assert_eq!(arr.get(want.len()), None);
        }
        assert_eq!(a.get(set.len()), None);
    }
    // A text array at its bound of 255-byte texts is past a frame.
    let long: Vec<String> = (0..1024).map(|_| "x".repeat(255)).collect();
    let lv: Vec<Value<'_>> = long.iter().map(|t| Value::Text(t)).collect();
    let mut args: Vec<Arg<'_>> = sets[0].iter().map(|v| Arg::Array(v)).collect();
    args[10] = Arg::Array(&lv);
    let mut buf = vec![0u8; BUF];
    assert_eq!(
        encode_args(&mut buf, params(&s, st), &args),
        Err(WireError::Space)
    );
}

fn params<'a>(s: &'a Schema<'_>, st: u16) -> &'a [crate::schema::Param] {
    let r = s.statements()[usize::from(st)].params.range();
    &s.params()[r]
}

/// td-mta's largest flag batch is one `Txn`: eight calls and one a
/// mailbox gaining or losing emails, 256 mailboxes each way (DESIGN.md
/// §12). The tests below follow the constant; this pins it.
#[test]
fn a_txn_carries_td_mta_s_largest_flag_batch() {
    assert_eq!(CALLS_MAX, 8 + 2 * 256);
    assert_eq!(CALLS_MAX, 520);
}

/// A `Txn`'s calls end at the first that does not decode, whatever
/// the misaligned bytes after it would decode as.
#[test]
fn calls_end_at_the_first_that_does_not_decode() {
    let s = schema();
    let nothing = s.statement("nothing").unwrap();
    let every = s.statement("every").unwrap();
    let mut args = [0u8; 64];
    let n = encode_args(
        &mut args,
        params(&s, nothing),
        &[Arg::Value(Value::Uint(1))],
    )
    .unwrap();
    let mut one = nothing.to_le_bytes().to_vec();
    one.extend(&args[..n]);
    // A query's id is refused once its two bytes are read; a whole call
    // follows it.
    let mut bytes = one.clone();
    bytes.extend(every.to_le_bytes());
    bytes.extend(&one);
    let calls = Calls {
        statements: s.statements(),
        params: s.params(),
        bytes: &bytes,
        n: 3,
    };
    let mut it = calls.iter();
    assert_eq!(it.next().map(|c| c.statement), Some(nothing));
    assert!(it.next().is_none());
    assert!(it.next().is_none());
    assert!(calls.get(2).is_none());
}

#[test]
fn every_frame_round_trips() {
    let s = schema();
    let every = s.statement("every").unwrap();
    let many = s.statement("many").unwrap();
    let cont = [5u8; CONTINUATION_MAX];
    let ids = [Value::Uint(1), Value::Uint(2)];
    let name = "n".repeat(NAME_MAX);
    let data = [3u8; BLOB_DATA_MAX];
    let body = [9u8; BODY_MAX];
    {
        let mut frames: Vec<Vec<u8>> = vec![];
        let mut req = |f: Vec<u8>| {
            request_round_trip(&s, &f);
            frames.push(f);
        };
        for (protocol, name) in [(PROTOCOL, ""), (u16::MAX, name.as_str())] {
            req(frame_of(|b| {
                Request::Hello {
                    protocol,
                    digest: &ID,
                    name,
                }
                .encode(b)
            }));
        }
        for age in [1, SNAPSHOT_AGE_MAX_MS] {
            req(frame_of(|b| Request::Begin { max_age_ms: age }.encode(b)));
        }
        for r in [Request::End, Request::BlobEnd, Request::Now] {
            req(frame_of(|b| r.encode(b)));
        }
        let one = [Arg::Value(Value::Uint(0))];
        for c in [None, Some(&cont[..1]), Some(&cont[..])] {
            req(frame_of(|b| encode_query(b, &s, every, &one, c)));
        }
        let arr = [Arg::Array(&ids)];
        req(frame_of(|b| encode_query(b, &s, many, &arr, None)));
        let head = TxnHead {
            op_id: [0; 16],
            epoch: [0; 16],
            expires_ms: 0,
            deadline_ms: 1,
        };
        let nothing = s.statement("nothing").unwrap();
        let calls = [CallIn {
            statement: nothing,
            args: &one,
        }; CALLS_MAX];
        for n in [1, CALLS_MAX] {
            req(frame_of(|b| encode_txn(b, &s, &head, &calls[..n])));
        }
        for (op, exp) in [([0; 16], 0), ([0xFF; 16], u64::MAX)] {
            req(frame_of(|b| {
                Request::Resolve(Resolve {
                    op_id: op,
                    epoch: [3; 16],
                    expires_ms: exp,
                })
                .encode(b)
            }));
        }
        for (length, timeout) in [(0, 1), (BLOB_MAX, UPLOAD_TIMEOUT_MAX_MS)] {
            req(frame_of(|b| {
                Request::BlobBegin {
                    length,
                    sha256: &ID,
                    timeout_ms: timeout,
                }
                .encode(b)
            }));
        }
        for d in [&data[..1], &data[..]] {
            req(frame_of(|b| Request::BlobData(d).encode(b)));
        }
        for (offset, length) in [(0, 1), (u64::MAX, BODY_MAX as u32)] {
            req(frame_of(|b| {
                Request::BlobRead {
                    handle: &ID,
                    offset,
                    length,
                }
                .encode(b)
            }));
        }
        let chans: Vec<(u8, u64)> = (0..64).map(|c| (c, u64::from(c) * 3)).collect();
        for (c, t) in [(&chans[..1], 0), (&chans[..], WAIT_MAX_MS)] {
            req(frame_of(|b| encode_wait(b, c, t)));
        }
        for admin in [
            Admin::Stats,
            Admin::Checkpoint,
            Admin::Verify,
            Admin::Backup,
            Admin::Follow,
            Admin::Prepare,
            Admin::Activate,
            Admin::SetBarrier,
            Admin::Grow,
            Admin::Export,
        ] {
            for b in [&body[..0], &body[..]] {
                req(frame_of(|buf| {
                    Request::Admin { admin, body: b }.encode(buf)
                }));
            }
        }
        // Answers.
        let limits = Limits {
            blob_max: BLOB_MAX,
            snapshot_age_max_ms: SNAPSHOT_AGE_MAX_MS,
            statement_deadline_ms: STATEMENT_DEADLINE_MAX_MS,
            txn_deadline_max_ms: TXN_DEADLINE_MAX_MS,
            idle_ms: u32::MAX,
            txn_pages: TXN_PAGES_MAX,
        };
        let counters = [7u8; 64 * 8];
        let answers = [
            Answer::Ready(Ready {
                store_id: [1; 16],
                store_epoch: [2; 16],
                schema_version: u64::MAX,
                commit_seq: 0,
                limits,
            }),
            Answer::Snapshot {
                commit_seq: 1,
                now_ms: u64::MAX,
            },
            Answer::Ended,
            Answer::Rows(&body[..1]),
            Answer::Rows(&body[..]),
            Answer::Done {
                partial: false,
                rows: 0,
                work: 0,
                continuation: &[],
            },
            Answer::Done {
                partial: true,
                rows: ROWS_MAX,
                work: u64::MAX,
                continuation: &cont,
            },
            Answer::Committed {
                commit_seq: 9,
                withheld: false,
                result: &body[..RESULT_MAX],
            },
            Answer::Committed {
                commit_seq: 9,
                withheld: true,
                result: &[],
            },
            Answer::Aborted {
                reason: AbortReason::Constraint(u16::MAX),
                call: CALLS_MAX as u16 - 1,
            },
            Answer::Aborted {
                reason: AbortReason::Budget,
                call: 256,
            },
            Answer::Aborted {
                reason: AbortReason::Constraint(0),
                call: 0,
            },
            Answer::Aborted {
                reason: AbortReason::Budget,
                call: 1,
            },
            Answer::Aborted {
                reason: AbortReason::ReadBudget,
                call: 33,
            },
            Answer::Aborted {
                reason: AbortReason::Deadline,
                call: 0,
            },
            Answer::Aborted {
                reason: AbortReason::Space,
                call: 0,
            },
            Answer::Aborted {
                reason: AbortReason::Invalid,
                call: 0,
            },
            Answer::Aborted {
                reason: AbortReason::Expired,
                call: 0,
            },
            Answer::Aborted {
                reason: AbortReason::Abandoned,
                call: 0,
            },
            Answer::Aborted {
                reason: AbortReason::Mismatch,
                call: 0,
            },
            Answer::Aborted {
                reason: AbortReason::EpochChanged,
                call: 0,
            },
            Answer::Aborted {
                reason: AbortReason::Footprint,
                call: 3,
            },
            Answer::Aborted {
                reason: AbortReason::Handles,
                call: 0,
            },
            Answer::Absent,
            Answer::Forgotten,
            Answer::Uploading,
            Answer::Ticket(&ID),
            Answer::Bytes(&[]),
            Answer::Bytes(&body),
            Answer::Woken(Counters {
                bytes: &counters[..8],
            }),
            Answer::Woken(Counters { bytes: &counters }),
            Answer::Time(u64::MAX),
            Answer::Status(&[]),
            Answer::Stream(&body),
            Answer::Busy(""),
            Answer::Busy("group abandoned, retry"),
            Answer::Deadline,
            Answer::Denied("ø"),
            Answer::TooLarge,
            Answer::Corrupt {
                blob: None,
                message: "page",
            },
            Answer::Corrupt {
                blob: Some((&ID, u64::MAX)),
                message: "",
            },
            Answer::Fatal(&"m".repeat(MESSAGE_MAX)),
            Answer::SchemaChanged,
            Answer::Barrier,
        ];
        let mut seen = vec![];
        for a in answers {
            answer_round_trip(a);
            seen.push(a.kind());
        }
        let mut reqs = vec![];
        for f in &frames {
            reqs.push(request(&s, f).unwrap().kind());
        }
        // Every kind is covered.
        for k in KINDS {
            assert!(seen.contains(k) || reqs.contains(k), "{k:?}");
        }
        let encoded = frame_of(|b| encode_woken(b, &[1, 2, 3]));
        let Answer::Woken(c) = answer(&encoded).unwrap() else {
            panic!()
        };
        assert_eq!(c.iter().collect::<Vec<_>>(), [1, 2, 3]);
    }
}

#[test]
fn kinds_are_numbered_as_designed() {
    let want: &[(Kind, u8)] = &[
        (Kind::Hello, 0x01),
        (Kind::Now, 0x0C),
        (Kind::Stats, 0x20),
        (Kind::Grow, 0x28),
        (Kind::Export, 0x29),
        (Kind::Ready, 0x40),
        (Kind::Time, 0x4D),
        (Kind::Status, 0x50),
        (Kind::Stream, 0x51),
        (Kind::Busy, 0x60),
        (Kind::Barrier, 0x67),
    ];
    for (k, b) in want {
        assert_eq!(*k as u8, *b);
        assert_eq!(Kind::from_u8(*b), Some(*k));
    }
    for b in 0..=255u8 {
        if let Some(k) = Kind::from_u8(b) {
            assert_eq!(k as u8, b);
            assert_eq!(k.is_request(), b < 0x40);
        }
    }
    assert_eq!(KINDS.len(), 46);
    assert_eq!(BODY_MAX, (256 << 10) - 4);
    assert_eq!(CONTINUATION_MAX, 9_052);
}

#[test]
fn rows_and_results_round_trip_by_their_items() {
    let s = schema();
    let every = Shape::query(&s, s.statement("every").unwrap()).unwrap();
    assert_eq!(every.len(), 13);
    assert_eq!(every.item(11), Some((Type::Bool, true)));
    assert_eq!(every.item(0), Some((Type::Bool, false)));
    let by = [1u8, 2, 3, 4];
    let full = [
        Value::Bool(true),
        Value::Uint(255),
        Value::Uint(65_535),
        Value::Uint(u64::from(u32::MAX)),
        Value::Uint(u64::MAX),
        Value::Int(i64::MIN),
        Value::Time(i64::MAX),
        Value::Bytes(&by),
        Value::Bytes(b"12345678"),
        Value::Text("8 bytes!"),
        Value::Blob(&ID),
        Value::Bool(false),
        Value::Text("é"),
    ];
    let mut nulls = full;
    nulls[11] = Value::Null;
    nulls[12] = Value::Null;
    nulls[8] = Value::Bytes(b"");
    nulls[9] = Value::Text("");
    let mut body = row(&every, &full);
    body.extend(row(&every, &nulls));
    {
        let rows = Rows::new(&every, &body).unwrap();
        assert_eq!(rows.total(), 2);
        let got: Vec<Vec<Value<'_>>> = rows.map(|r| r.iter().collect()).collect();
        assert_eq!(got, [full.to_vec(), nulls.to_vec()]);
        let first = Rows::new(&every, &body).unwrap().next().unwrap();
        assert_eq!(first.bytes(), &body[..first.bytes().len()]);
        assert_eq!(first.get(13), None);
    }
    let count = Shape::query(&s, s.statement("counted").unwrap()).unwrap();
    assert!(count.is_count());
    let c = row(&count, &[Value::Uint(7)]);
    let r: Vec<_> = Rows::new(&count, &c).unwrap().collect();
    assert_eq!(r[0].get(0), Some(Value::Uint(7)));
    // A command's results: one row, a let's rows after their count, a
    // count's, nothing.
    let st = |n| s.statement(n).unwrap();
    let Returns::Row(one) = Returns::of(&s, st("one")).unwrap() else {
        panic!()
    };
    let Returns::Rows(bump) = Returns::of(&s, st("bump")).unwrap() else {
        panic!()
    };
    let Returns::Rows(counting) = Returns::of(&s, st("counting")).unwrap() else {
        panic!()
    };
    assert!(counting.is_count());
    assert_eq!(Returns::of(&s, st("nothing")).unwrap(), Returns::Nothing);
    let mut result = row(&one, &[Value::Uint(5), Value::Text("x")]);
    result.extend(2u32.to_le_bytes());
    result.extend(row(&bump, &[Value::Uint(1), Value::Null]));
    result.extend(row(&bump, &[Value::Uint(2), Value::Text("t")]));
    result.extend(1u32.to_le_bytes());
    result.extend(row(&counting, &[Value::Uint(3)]));
    let calls = [st("one"), st("nothing"), st("bump"), st("counting")];
    let mut seen = vec![];
    results(&s, &calls, &result, &mut |c, r| {
        seen.push((c, r.get(0).map(owned), r.get(1).map(owned)))
    })
    .unwrap();
    let o = |v: Value<'_>| Some(owned(v));
    assert_eq!(
        seen,
        [
            (0, o(Value::Uint(5)), o(Value::Text("x"))),
            (2, o(Value::Uint(1)), o(Value::Null)),
            (2, o(Value::Uint(2)), o(Value::Text("t"))),
            (3, o(Value::Uint(3)), None),
        ]
    );
    // Calls past 255 are named, to the most a `Txn` carries.
    let mut most = vec![st("nothing"); CALLS_MAX];
    most[CALLS_MAX - 1] = st("one");
    let last = row(&one, &[Value::Uint(5), Value::Text("x")]);
    let mut at = vec![];
    results(&s, &most, &last, &mut |c, _| at.push(c)).unwrap();
    assert_eq!(at, [CALLS_MAX as u16 - 1]);
    most.push(st("nothing"));
    assert_eq!(
        results(&s, &most, &last, &mut |_, _| ()),
        Err(WireError::Range("calls"))
    );
    // Short, long, or a count past a let's rows.
    let f = |b: &[u8]| results(&s, &calls, b, &mut |_, _| ());
    assert_eq!(f(&result[..result.len() - 1]), Err(WireError::Short));
    let mut long = result.clone();
    long.push(0);
    assert_eq!(f(&long), Err(WireError::Long));
    let mut over = row(&one, &[Value::Uint(5), Value::Text("x")]);
    over.extend(1025u32.to_le_bytes());
    assert_eq!(f(&over), Err(WireError::Range("let rows")));
    // A query is not a command, nor a command a query.
    assert_eq!(
        Returns::of(&s, st("every")).err(),
        Some(WireError::Statement)
    );
    assert_eq!(
        Shape::query(&s, st("put")).err(),
        Some(WireError::Statement)
    );
}

/// A frame of `kind` and `flags` around `body`.
fn raw(kind: u8, flags: u8, body: &[u8]) -> Vec<u8> {
    let mut f = ((body.len() + 4) as u32).to_le_bytes().to_vec();
    f.extend([kind, flags, 0, 0]);
    f.extend(body);
    f
}

fn query_body(st: u16, args: &[u8]) -> Vec<u8> {
    let mut b = st.to_le_bytes().to_vec();
    b.extend(args);
    b
}

#[test]
fn malformed_frames_are_refused_by_rule() {
    let s = schema();
    let every = s.statement("every").unwrap();
    let many = s.statement("many").unwrap();
    let put = s.statement("put").unwrap();
    let hello = frame_of(|b| {
        Request::Hello {
            protocol: 1,
            digest: &ID,
            name: "x",
        }
        .encode(b)
    });
    let q0 = query_body(every, &[0, 7, 0, 0, 0]);
    let txn_head = |deadline: u32, n: u16| {
        let mut b = vec![1; 16];
        b.extend([2; 16]);
        b.extend(5u64.to_le_bytes());
        b.extend(deadline.to_le_bytes());
        b.extend(n.to_le_bytes());
        b
    };
    let mut good_txn = txn_head(1, 1);
    good_txn.extend(s.statement("nothing").unwrap().to_le_bytes());
    good_txn.extend([0, 1, 0, 0, 0]);
    request(&s, &raw(Kind::Txn as u8, 0, &good_txn)).unwrap();
    let mut long_hello = hello.clone();
    long_hello.push(0);
    long_hello[0] += 1;
    let mut nonzero = hello.clone();
    nonzero[6] = 1;
    let mut big = hello.clone();
    big[..4].copy_from_slice(&((FRAME_MAX + 1) as u32).to_le_bytes());
    let mut tiny = hello.clone();
    tiny[..4].copy_from_slice(&3u32.to_le_bytes());
    let mut truncated = hello.clone();
    truncated.pop();
    // `put`'s arguments with one value replaced: a byte string per
    // parameter, null bits first.
    let put_with = |map: [u8; 2], vb: &[u8], tx: &[u8], b: u8| {
        let mut a = map.to_vec();
        a.extend(1u32.to_le_bytes()); // id
        a.push(b); // b
        a.push(1); // u8c
        a.extend(1u16.to_le_bytes());
        a.extend(1u32.to_le_bytes());
        a.extend(1u64.to_le_bytes());
        a.extend(1i64.to_le_bytes());
        a.extend(1i64.to_le_bytes());
        a.extend([1, 2, 3, 4]); // by
        a.extend((vb.len() as u16).to_le_bytes());
        a.extend(vb);
        a.extend((tx.len() as u16).to_le_bytes());
        a.extend(tx);
        a.extend(ID); // bl
                      // nb, ntx, big, wide null by the map.
        let mut t = txn_head(1, 1);
        t.extend(query_body(put, &a));
        raw(Kind::Txn as u8, 0, &t)
    };
    let nulls = [0, 0b1111_0000]; // params 12..15 null
    request(&s, &put_with(nulls, b"ok", b"ok", 1)).unwrap();
    let many_ids = |n: u16, extra: &[u8]| {
        let mut a = vec![0u8];
        a.extend(n.to_le_bytes());
        for i in 0..u32::from(n) {
            a.extend(i.to_le_bytes());
        }
        a.extend(extra);
        raw(Kind::Query as u8, 0, &query_body(many, &a))
    };
    request(&s, &many_ids(8, &[])).unwrap();
    let mut done_partial = 0u32.to_le_bytes().to_vec();
    done_partial.extend(0u64.to_le_bytes());
    let mut done_long = done_partial.clone();
    done_long.push(1);
    let mut done_huge = done_partial.clone();
    done_huge.extend(vec![0; CONTINUATION_MAX + 1]);
    let mut committed_withheld = 0u64.to_le_bytes().to_vec();
    committed_withheld.push(1);
    let mut committed_big = 0u64.to_le_bytes().to_vec();
    committed_big.extend(vec![0; RESULT_MAX + 1]);
    let aborted = |reason: u8, call: u16, code: u16| {
        let mut b = vec![reason];
        b.extend(call.to_le_bytes());
        b.extend(code.to_le_bytes());
        raw(Kind::Aborted as u8, 0, &b)
    };
    let wait = |chans: &[(u8, u64)], t: u32| {
        let mut b = vec![chans.len() as u8];
        for (c, v) in chans {
            b.push(*c);
            b.extend(v.to_le_bytes());
        }
        b.extend(t.to_le_bytes());
        raw(Kind::Wait as u8, 0, &b)
    };
    type Case = (&'static str, Vec<u8>, WireError);
    let reqs: Vec<Case> = vec![
        ("short head", hello[..7].to_vec(), WireError::Short),
        ("short body", truncated, WireError::Short),
        ("long body", long_hello, WireError::Long),
        ("length 3", tiny, WireError::Length(3)),
        (
            "length past 256 KiB",
            big,
            WireError::Length(FRAME_MAX as u32 + 1),
        ),
        ("kind 0", raw(0, 0, &[]), WireError::Kind(0)),
        ("kind 0x3F", raw(0x3F, 0, &[]), WireError::Kind(0x3F)),
        ("kind 0xFF", raw(0xFF, 0, &[]), WireError::Kind(0xFF)),
        ("nonzero zero", nonzero, WireError::Zero),
        ("hello flags", raw(1, 1, &[]), WireError::Flags(1)),
        (
            "query flag 2",
            raw(Kind::Query as u8, 2, &q0),
            WireError::Flags(2),
        ),
        (
            "an answer sent as a request",
            raw(Kind::Time as u8, 0, &[0; 8]),
            WireError::Unexpected(Kind::Time),
        ),
        (
            "hello name past 64",
            {
                let mut b = 1u16.to_le_bytes().to_vec();
                b.extend(ID);
                b.push(65);
                b.extend([b'x'; 65]);
                raw(1, 0, &b)
            },
            WireError::Range("name"),
        ),
        (
            "hello name not UTF-8",
            {
                let mut b = 1u16.to_le_bytes().to_vec();
                b.extend(ID);
                b.extend([1, 0xFF]);
                raw(1, 0, &b)
            },
            WireError::Utf8,
        ),
        (
            "begin age 0",
            raw(2, 0, &0u32.to_le_bytes()),
            WireError::Range("snapshot age"),
        ),
        (
            "begin past its ceiling",
            raw(2, 0, &(SNAPSHOT_AGE_MAX_MS + 1).to_le_bytes()),
            WireError::Range("snapshot age"),
        ),
        (
            "no such statement",
            raw(Kind::Query as u8, 0, &query_body(999, &[])),
            WireError::Statement,
        ),
        (
            "a query of a command",
            raw(Kind::Query as u8, 0, &query_body(put, &[])),
            WireError::Statement,
        ),
        (
            "a txn of a query",
            {
                let mut t = txn_head(1, 1);
                t.extend(q0.clone());
                raw(Kind::Txn as u8, 0, &t)
            },
            WireError::Statement,
        ),
        (
            "a continuation flag without one",
            raw(Kind::Query as u8, 1, &q0),
            WireError::Range("continuation"),
        ),
        (
            "a continuation past its bound",
            {
                let mut b = q0.clone();
                b.extend(vec![0; CONTINUATION_MAX + 1]);
                raw(Kind::Query as u8, 1, &b)
            },
            WireError::Range("continuation"),
        ),
        (
            "bytes after the arguments",
            {
                let mut b = q0.clone();
                b.push(0);
                raw(Kind::Query as u8, 0, &b)
            },
            WireError::Long,
        ),
        (
            "a null bit for a non-null parameter",
            raw(Kind::Query as u8, 0, &query_body(every, &[1, 7, 0, 0, 0])),
            WireError::Value("null for a non-null parameter"),
        ),
        (
            "a null bit past the last parameter",
            raw(Kind::Query as u8, 0, &query_body(every, &[2, 7, 0, 0, 0])),
            WireError::Value("a null bit past the last value"),
        ),
        (
            "a null array",
            raw(Kind::Query as u8, 0, &query_body(many, &[1])),
            WireError::Value("a null array"),
        ),
        (
            "an empty array",
            many_ids(0, &[]),
            WireError::Range("array length"),
        ),
        (
            "an array past its bound",
            many_ids(9, &[]),
            WireError::Range("array length"),
        ),
        (
            "an array cut short",
            {
                let mut f = many_ids(2, &[]);
                f.truncate(f.len() - 1);
                f[0] -= 1;
                f
            },
            WireError::Short,
        ),
        (
            "a bool of 2",
            put_with(nulls, b"", b"", 2),
            WireError::Value("a bool other than 0 or 1"),
        ),
        (
            "bytes past their bound",
            put_with(nulls, b"123456789", b"", 1),
            WireError::TooLong,
        ),
        (
            "text past its bound",
            put_with(nulls, b"", b"123456789", 1),
            WireError::TooLong,
        ),
        (
            "text not UTF-8",
            put_with(nulls, b"", b"\xC3", 1),
            WireError::Utf8,
        ),
        (
            "text with NUL",
            put_with(nulls, b"", b"a\0", 1),
            WireError::Value("NUL in text"),
        ),
        (
            "a txn deadline of 0",
            raw(Kind::Txn as u8, 0, &txn_head(0, 1)),
            WireError::Range("deadline"),
        ),
        (
            "a txn deadline past 10 s",
            raw(Kind::Txn as u8, 0, &txn_head(TXN_DEADLINE_MAX_MS + 1, 1)),
            WireError::Range("deadline"),
        ),
        (
            "a txn of no calls",
            raw(Kind::Txn as u8, 0, &txn_head(1, 0)),
            WireError::Range("calls"),
        ),
        (
            "a txn of 521 calls",
            raw(Kind::Txn as u8, 0, &txn_head(1, CALLS_MAX as u16 + 1)),
            WireError::Range("calls"),
        ),
        (
            "a txn's second call missing",
            {
                let mut t = good_txn.clone();
                t[16 + 16 + 8 + 4] = 2;
                raw(Kind::Txn as u8, 0, &t)
            },
            WireError::Short,
        ),
        (
            "empty blob data",
            raw(Kind::BlobData as u8, 0, &[]),
            WireError::Range("blob data"),
        ),
        (
            "blob data past 64 KiB",
            raw(Kind::BlobData as u8, 0, &vec![0; BLOB_DATA_MAX + 1]),
            WireError::Range("blob data"),
        ),
        (
            "a blob past 1 GiB",
            {
                let mut b = (BLOB_MAX + 1).to_le_bytes().to_vec();
                b.extend(ID);
                b.extend(1u32.to_le_bytes());
                raw(Kind::BlobBegin as u8, 0, &b)
            },
            WireError::Range("blob length"),
        ),
        (
            "an upload timeout past an hour",
            {
                let mut b = 1u64.to_le_bytes().to_vec();
                b.extend(ID);
                b.extend((UPLOAD_TIMEOUT_MAX_MS + 1).to_le_bytes());
                raw(Kind::BlobBegin as u8, 0, &b)
            },
            WireError::Range("upload timeout"),
        ),
        (
            "a read of nothing",
            {
                let mut b = ID.to_vec();
                b.extend(0u64.to_le_bytes());
                b.extend(0u32.to_le_bytes());
                raw(Kind::BlobRead as u8, 0, &b)
            },
            WireError::Range("read length"),
        ),
        (
            "a wait of no channel",
            wait(&[], 0),
            WireError::Range("channels"),
        ),
        (
            "channels out of order",
            wait(&[(2, 0), (1, 0)], 0),
            WireError::Range("channels ascending, below 64"),
        ),
        (
            "a channel twice",
            wait(&[(1, 0), (1, 0)], 0),
            WireError::Range("channels ascending, below 64"),
        ),
        (
            "channel 64",
            wait(&[(64, 0)], 0),
            WireError::Range("channels ascending, below 64"),
        ),
        (
            "a wait past 30 s",
            wait(&[(1, 0)], WAIT_MAX_MS + 1),
            WireError::Range("wait"),
        ),
    ];
    for (what, f, want) in &reqs {
        assert_eq!(request(&s, f).err(), Some(*want), "{what}");
    }
    let answers: Vec<Case> = vec![
        (
            "a request sent as an answer",
            raw(1, 0, &[]),
            WireError::Unexpected(Kind::Hello),
        ),
        (
            "rows of nothing",
            raw(Kind::Rows as u8, 0, &[]),
            WireError::Range("rows"),
        ),
        (
            "partial without its continuation",
            raw(Kind::Done as u8, 1, &done_partial),
            WireError::Range("continuation"),
        ),
        (
            "a whole page with a continuation",
            raw(Kind::Done as u8, 0, &done_long),
            WireError::Long,
        ),
        (
            "a continuation past its bound",
            raw(Kind::Done as u8, 1, &done_huge),
            WireError::Range("continuation"),
        ),
        (
            "rows past a page's",
            {
                let mut b = (ROWS_MAX + 1).to_le_bytes().to_vec();
                b.extend(0u64.to_le_bytes());
                raw(Kind::Done as u8, 0, &b)
            },
            WireError::Range("rows"),
        ),
        (
            "a withheld result",
            raw(Kind::Committed as u8, 1, &committed_withheld),
            WireError::Long,
        ),
        (
            "a result past 16 KiB",
            raw(Kind::Committed as u8, 0, &committed_big),
            WireError::Range("result"),
        ),
        (
            "abort reason 12",
            aborted(12, 0, 0),
            WireError::Range("abort reason"),
        ),
        (
            "a call beside Handles",
            aborted(10, 1, 0),
            WireError::Range("abort call"),
        ),
        (
            "a code beside Handles",
            aborted(10, 0, 1),
            WireError::Range("abort code"),
        ),
        (
            "a code beside ReadBudget",
            aborted(11, 1, 1),
            WireError::Range("abort code"),
        ),
        (
            "a ReadBudget call past the frame limit",
            aborted(11, CALLS_MAX as u16, 0),
            WireError::Range("abort call"),
        ),
        (
            "a code beside a footprint",
            aborted(9, 1, 1),
            WireError::Range("abort code"),
        ),
        (
            "a code beside another reason",
            aborted(1, 0, 1),
            WireError::Range("abort code"),
        ),
        (
            "a call beside a receipt rule",
            aborted(5, 1, 0),
            WireError::Range("abort call"),
        ),
        (
            "call 520",
            aborted(0, CALLS_MAX as u16, 0),
            WireError::Range("abort call"),
        ),
        (
            "woken of none",
            raw(Kind::Woken as u8, 0, &[0]),
            WireError::Range("channels"),
        ),
        (
            "woken cut short",
            raw(Kind::Woken as u8, 0, &[2, 0, 0, 0, 0, 0, 0, 0, 0]),
            WireError::Short,
        ),
        (
            "a message not UTF-8",
            raw(Kind::Busy as u8, 0, &[1, 0xC0]),
            WireError::Utf8,
        ),
        (
            "a message cut short",
            raw(Kind::Denied as u8, 0, &[2, b'a']),
            WireError::Short,
        ),
        (
            "corrupt's blob cut short",
            raw(Kind::Corrupt as u8, 1, &[0; 10]),
            WireError::Short,
        ),
        (
            "ready past its limits",
            {
                let mut b = vec![0; 48];
                b.extend((BLOB_MAX + 1).to_le_bytes());
                b.extend([1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
                b.extend(1u32.to_le_bytes());
                raw(Kind::Ready as u8, 0, &b)
            },
            WireError::Range("blob_max"),
        ),
        (
            "ready of no transaction pages",
            {
                let mut b = vec![0; 48];
                b.extend(0u64.to_le_bytes());
                b.extend([1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
                b.extend(0u32.to_le_bytes());
                raw(Kind::Ready as u8, 0, &b)
            },
            WireError::Range("txn pages"),
        ),
        (
            "ready past its transaction pages",
            {
                let mut b = vec![0; 48];
                b.extend(0u64.to_le_bytes());
                b.extend([1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
                b.extend((TXN_PAGES_MAX + 1).to_le_bytes());
                raw(Kind::Ready as u8, 0, &b)
            },
            WireError::Range("txn pages"),
        ),
        (
            "ready of protocol 2, short of its pages",
            {
                let mut b = vec![0; 48];
                b.extend(0u64.to_le_bytes());
                b.extend([1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
                raw(Kind::Ready as u8, 0, &b)
            },
            WireError::Short,
        ),
        (
            "a ticket cut short",
            raw(Kind::Ticket as u8, 0, &[0; 31]),
            WireError::Short,
        ),
        (
            "time with more",
            raw(Kind::Time as u8, 0, &[0; 9]),
            WireError::Long,
        ),
        (
            "ended with a body",
            raw(Kind::Ended as u8, 0, &[0]),
            WireError::Long,
        ),
        (
            "committed flags 2",
            raw(Kind::Committed as u8, 2, &[0; 8]),
            WireError::Flags(2),
        ),
    ];
    for (what, f, want) in &answers {
        assert_eq!(answer(f).err(), Some(*want), "{what}");
    }
    // Rows refused by their items.
    let every_shape = Shape::query(&s, every).unwrap();
    let by = [0u8; 4];
    let mut vals = [Value::Bool(true); 13];
    for (i, v) in vals.iter_mut().enumerate() {
        let (ty, _) = every_shape.item(i).unwrap();
        *v = match ty {
            Type::Bool => Value::Bool(false),
            Type::Bytes(_) => Value::Bytes(&by),
            Type::VarBytes(_) => Value::Bytes(b""),
            Type::Text(_) => Value::Text(""),
            Type::Blob => Value::Blob(&ID),
            Type::I64 => Value::Int(0),
            Type::Time => Value::Time(0),
            _ => Value::Uint(0),
        };
    }
    let good = row(&every_shape, &vals);
    Rows::new(&every_shape, &good).unwrap();
    let mut null_bad = good.clone();
    null_bad[0] |= 1; // b is not nullable
    let mut past = good.clone();
    past[1] |= 0b0100_0000; // bit 14 of 13
    let mut bool2 = good.clone();
    bool2[2] = 2;
    let rows_cases: Vec<(&str, Vec<u8>, WireError)> = vec![
        (
            "a null in a non-null item",
            null_bad,
            WireError::Value("null in a non-null item"),
        ),
        (
            "a null bit past the last item",
            past,
            WireError::Value("a null bit past the last value"),
        ),
        (
            "a bool of 2",
            bool2,
            WireError::Value("a bool other than 0 or 1"),
        ),
        (
            "a row cut short",
            good[..good.len() - 1].to_vec(),
            WireError::Short,
        ),
    ];
    for (what, b, want) in &rows_cases {
        assert_eq!(Rows::new(&every_shape, b).err(), Some(*want), "{what}");
    }
}

/// Feed `bytes` to every decoder; none may panic.
fn decode_all(s: &Schema<'_>, shapes: &[Shape], bytes: &[u8]) -> bool {
    let mut ok = false;
    if let Ok((h, body)) = split(bytes) {
        if let Ok(r) = Request::decode(h, body, s) {
            ok = true;
            // An accepted frame re-encodes to itself: one encoding a
            // value.
            let again = frame_of(|b| r.encode(b));
            assert_eq!(again, bytes, "{r:?}");
            if let Request::Txn { calls, .. } = r {
                for c in calls.iter() {
                    for a in c.args.iter() {
                        if let ArgRef::Array(x) = a {
                            x.iter().for_each(drop);
                        }
                    }
                }
            }
        }
        if let Ok(a) = Answer::decode(h, body) {
            ok = true;
            let again = frame_of(|b| a.encode(b));
            assert_eq!(again, bytes, "{a:?}");
        }
    }
    for sh in shapes {
        if let Ok(rows) = Rows::new(sh, bytes) {
            for r in rows {
                r.iter().for_each(drop);
            }
        }
    }
    let calls = [
        s.statement("one").unwrap(),
        s.statement("bump").unwrap(),
        s.statement("counting").unwrap(),
    ];
    let _ = results(s, &calls, bytes, &mut |_, r| r.iter().for_each(drop));
    for st in 0..s.statements().len() as u16 {
        let _ = Args::parse(params(s, st), bytes).map(|a| a.iter().for_each(drop));
    }
    ok
}

/// Valid frames of every kind, the mutation corpus.
fn corpus(s: &Schema<'_>) -> Vec<Vec<u8>> {
    let mut out = vec![];
    let put = s.statement("put").unwrap();
    let by = [1u8, 2, 3, 4];
    let args = put_args(&by, b"vb", "tx", Some("big"), None, true);
    let head = TxnHead {
        op_id: [1; 16],
        epoch: [2; 16],
        expires_ms: 3,
        deadline_ms: 4,
    };
    out.push(frame_of(|b| {
        encode_txn(
            b,
            s,
            &head,
            &[
                CallIn {
                    statement: put,
                    args: &args,
                },
                CallIn {
                    statement: s.statement("nothing").unwrap(),
                    args: &[Arg::Value(Value::Uint(1))],
                },
            ],
        )
    }));
    let ks = [Value::Text("a"), Value::Text(""), Value::Text("bcd")];
    let ns = [Value::Uint(1)];
    let arr: Vec<Arg<'_>> = (0..11)
        .map(|i| match i {
            9 | 10 => Arg::Array(&ks),
            0 => Arg::Array(&[Value::Bool(true)]),
            7 => Arg::Array(&[Value::Bytes(&[1, 2, 3, 4])]),
            8 => Arg::Array(&[Value::Bytes(b"x")]),
            5 => Arg::Array(&[Value::Int(-1)]),
            6 => Arg::Array(&[Value::Time(-1)]),
            _ => Arg::Array(&ns),
        })
        .collect();
    out.push(frame_of(|b| {
        encode_txn(
            b,
            s,
            &head,
            &[CallIn {
                statement: s.statement("arrays").unwrap(),
                args: &arr,
            }],
        )
    }));
    out.push(frame_of(|b| {
        encode_query(
            b,
            s,
            s.statement("many").unwrap(),
            &[Arg::Array(&ns)],
            Some(&[1, 2, 3]),
        )
    }));
    out.push(frame_of(|b| {
        Request::Hello {
            protocol: 1,
            digest: &ID,
            name: "client",
        }
        .encode(b)
    }));
    out.push(frame_of(|b| encode_wait(b, &[(0, 1), (1, 2)], 5)));
    for a in [
        Answer::Done {
            partial: true,
            rows: 3,
            work: 4,
            continuation: &[9; 40],
        },
        Answer::Aborted {
            reason: AbortReason::Constraint(3),
            call: 2,
        },
        Answer::Committed {
            commit_seq: 1,
            withheld: false,
            result: &[1, 2, 3],
        },
        Answer::Corrupt {
            blob: Some((&ID, 3)),
            message: "chunk",
        },
        Answer::Ready(Ready {
            store_id: [1; 16],
            store_epoch: [2; 16],
            schema_version: 3,
            commit_seq: 4,
            limits: Limits {
                blob_max: 5,
                snapshot_age_max_ms: 6,
                statement_deadline_ms: 7,
                txn_deadline_max_ms: 8,
                idle_ms: 9,
                txn_pages: 10,
            },
        }),
    ] {
        out.push(frame_of(|b| a.encode(b)));
    }
    let every = Shape::query(s, s.statement("every").unwrap()).unwrap();
    let by = [0u8; 4];
    let mut vals = vec![];
    for i in 0..every.len() {
        vals.push(match every.item(i).unwrap().0 {
            Type::Bool => Value::Bool(true),
            Type::Bytes(_) => Value::Bytes(&by),
            Type::VarBytes(_) => Value::Bytes(b"ab"),
            Type::Text(_) => Value::Text("cd"),
            Type::Blob => Value::Blob(&ID),
            Type::I64 => Value::Int(-5),
            Type::Time => Value::Time(5),
            _ => Value::Uint(1),
        });
    }
    let r = row(&every, &vals);
    out.push(frame_of(|b| Answer::Rows(&r).encode(b)));
    out
}

#[test]
fn seeded_bytes_and_mutations_never_panic() {
    let s = schema();
    let shapes = [
        Shape::query(&s, s.statement("every").unwrap()).unwrap(),
        Shape::COUNT,
        Shape::query(&s, s.statement("many").unwrap()).unwrap(),
    ];
    let corpus = corpus(&s);
    for f in &corpus {
        assert!(decode_all(&s, &shapes, f));
    }
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut accepted = 0;
    // Arbitrary bytes, some with a plausible head.
    for _ in 0..20_000 {
        let n = rng.below(96) as usize;
        let mut b: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        if b.len() >= 8 && rng.below(2) == 0 {
            b[..4].copy_from_slice(&((n - 4) as u32).to_le_bytes());
            b[4] = KINDS[rng.below(KINDS.len() as u64) as usize] as u8;
            b[5] = rng.below(2) as u8;
            b[6] = 0;
            b[7] = 0;
        }
        accepted += usize::from(decode_all(&s, &shapes, &b));
    }
    // Single-byte mutations of valid frames, truncations and
    // extensions.
    for _ in 0..40_000 {
        let mut f = corpus[rng.below(corpus.len() as u64) as usize].clone();
        match rng.below(4) {
            0 => {
                let i = rng.below(f.len() as u64) as usize;
                f[i] ^= 1 << rng.below(8);
            }
            1 => {
                let i = rng.below(f.len() as u64) as usize;
                f[i] = rng.next() as u8;
            }
            2 => {
                f.truncate(rng.below(f.len() as u64) as usize);
            }
            _ => {
                f.push(rng.next() as u8);
                let n = f.len() as u32 - 4;
                if rng.below(2) == 0 {
                    f[..4].copy_from_slice(&n.to_le_bytes());
                }
            }
        }
        accepted += usize::from(decode_all(&s, &shapes, &f));
    }
    // Some mutations are other valid frames (a value's byte changed).
    assert!(accepted > 1_000, "{accepted}");
}

#[test]
fn arguments_not_of_their_parameters_do_not_encode() {
    let s = schema();
    let every = s.statement("every").unwrap();
    let many = s.statement("many").unwrap();
    let mut buf = vec![0u8; BUF];
    let mut q = |st, a: &[Arg<'_>]| encode_query(&mut buf, &s, st, a, None);
    assert_eq!(
        q(every, &[]),
        Err(WireError::Range("an argument per parameter"))
    );
    assert_eq!(
        q(every, &[Arg::Value(Value::Null)]),
        Err(WireError::Value("null in a non-nullable column"))
    );
    assert_eq!(
        q(every, &[Arg::Value(Value::Uint(1 << 32))]),
        Err(WireError::Value("integer out of range"))
    );
    assert_eq!(
        q(every, &[Arg::Value(Value::Int(1))]),
        Err(WireError::Value("value type"))
    );
    assert_eq!(
        q(every, &[Arg::Array(&[Value::Uint(1)])]),
        Err(WireError::Value("an argument of another shape"))
    );
    assert_eq!(
        q(many, &[Arg::Array(&[])]),
        Err(WireError::Range("array length"))
    );
    let nine = [Value::Uint(1); 9];
    assert_eq!(
        q(many, &[Arg::Array(&nine)]),
        Err(WireError::Range("array length"))
    );
    assert_eq!(
        q(many, &[Arg::Array(&[Value::Null])]),
        Err(WireError::Value("null in a non-nullable column"))
    );
    assert_eq!(
        q(s.statement("put").unwrap(), &[]),
        Err(WireError::Statement)
    );
    let mut small = [0u8; 9];
    assert_eq!(
        encode_query(&mut small, &s, every, &[Arg::Value(Value::Uint(1))], None),
        Err(WireError::Space)
    );
    let head = TxnHead {
        op_id: [0; 16],
        epoch: [0; 16],
        expires_ms: 0,
        deadline_ms: 0,
    };
    assert_eq!(
        encode_txn(&mut buf, &s, &head, &[]),
        Err(WireError::Range("calls"))
    );
    let call = [CallIn {
        statement: s.statement("nothing").unwrap(),
        args: &[Arg::Value(Value::Uint(1))],
    }];
    assert_eq!(
        encode_txn(&mut buf, &s, &head, &call),
        Err(WireError::Range("deadline"))
    );
    assert_eq!(
        encode_txn(
            &mut buf,
            &s,
            &TxnHead {
                deadline_ms: 1,
                ..head
            },
            &[CallIn {
                statement: every,
                args: &[Arg::Value(Value::Uint(1))],
            }]
        ),
        Err(WireError::Statement)
    );
    assert_eq!(
        encode_wait(&mut buf, &[(1, 0), (0, 0)], 0),
        Err(WireError::Range("channels ascending, below 64"))
    );
}

/// An element of a decoded array argument is read alone, in constant
/// time: the arguments were checked once, when they were decoded, and
/// the executor reads elements in loops and per key.
#[test]
fn array_elements_are_read_in_constant_time() {
    let s = schema();
    let st = s.statement("arrays").unwrap();
    let long: String = "é".repeat(120);
    let texts: Vec<Value<'_>> = (0..1024).map(|_| Value::Text(&long)).collect();
    let ids: Vec<Value<'_>> = (0..4).map(Value::Uint).collect();
    let one = [Value::Bool(true)];
    let small: Vec<Vec<Value<'_>>> = vec![
        one.to_vec(),
        vec![Value::Uint(1)],
        vec![Value::Uint(1)],
        ids,
        vec![Value::Uint(1)],
        vec![Value::Int(1)],
        vec![Value::Time(1)],
        vec![Value::Bytes(b"abcd")],
        vec![Value::Bytes(b"")],
        vec![Value::Text("")],
    ];
    let mut args: Vec<Arg<'_>> = small.iter().map(|v| Arg::Array(v)).collect();
    args.push(Arg::Array(&texts));
    let mut buf = vec![0u8; BUF];
    let n = encode_args(&mut buf, params(&s, st), &args).unwrap();
    let reads = || value::READS.with(|c| c.get());
    let before = reads();
    let a = Args::parse(params(&s, st), &buf[..n]).unwrap();
    // Decoding checks each value once.
    assert_eq!(reads() - before, 1024 + 4 + 9);
    for (param, len) in [(10, 1024), (3, 4)] {
        let before = reads();
        for i in 0..len {
            let Some(ArgRef::Array(x)) = a.get(param) else {
                panic!()
            };
            assert!(x.get(i).is_some());
        }
        assert_eq!(reads() - before, len, "param {param}");
    }
}
