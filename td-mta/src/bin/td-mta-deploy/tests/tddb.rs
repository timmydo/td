#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;
use crate::tests::{admitted, UNLIMITED};

/// td-db-bench's own output: a quick run of its commit group.
const BENCH: &str = "\
# td-db-bench full run at unix time 1797205110, 16 hardware threads
# cpu: AMD Ryzen 7 5700G with Radeon Graphics; governor powersave; sha-ni yes
# stores in /run/td-mta-recovery-ab/local/tdb-27923-0/d: file system ext4; store files no-copy-on-write: not btrfs: overwritten in place
case                                         samples    median       p99     p99.9  note
[commit]
commit/group of 1                               1000   2.31 ms   9.80 ms   12.1 ms  433 txn/s; one 100-byte put and a receipt each
commit/group of 1, its sync                     1000   2.25 ms   9.71 ms   12.0 ms  sync_data of the log entry, both copies
commit/group of 1, beside its sync              1000   54.3 us   62.9 us   70.0 us  seals 5 pages, 23.2 us of H128; beside the sync, target under 1 ms: met
commit/group of 16                               300    3.11 ms   11.2 ms         -  5144 txn/s; one 100-byte put and a receipt each
commit/group of 64                               300   4.20 ms   12.0 ms         -  15238 txn/s; one 100-byte put and a receipt each
# a one-transaction commit: 2.25 ms of sync, 54.3 us beside it
commit/device sync                                 3   1.96 ms   2.04 s         -  a 4 KiB overwrite, then sync_data
";

#[test]
fn bench_cases_read_their_own_row_in_nanoseconds() {
    assert_eq!(
        bench_case(BENCH, "commit/group of 1"),
        Some(Case {
            samples: 1000,
            median: 2_310_000,
            p99: 9_800_000
        })
    );
    // A case whose name another begins with reads its own row only.
    assert_eq!(
        bench_case(BENCH, "commit/group of 1, its sync")
            .unwrap()
            .median,
        2_250_000
    );
    assert_eq!(
        bench_case(BENCH, "commit/group of 1, beside its sync")
            .unwrap()
            .p99,
        62_900
    );
    assert_eq!(
        bench_case(BENCH, "commit/group of 16").unwrap().samples,
        300
    );
    assert_eq!(
        bench_case(BENCH, "commit/device sync").unwrap().p99,
        2_040_000_000
    );
    assert_eq!(bench_case(BENCH, "commit/group of 4"), None);
    assert_eq!(bench_case(BENCH, "commit/group"), None);
    assert_eq!(bench_filesystem(BENCH), Some("ext4"));
    for (value, unit, ns) in [
        ("1.38", "us", Some(1380)),
        ("0.00", "ns", Some(0)),
        ("10", "s", Some(10_000_000_000)),
        ("1", "min", None),
        ("-1", "ms", None),
        ("nan", "ms", None),
        ("1e30", "s", None),
    ] {
        assert_eq!(nanoseconds(value, unit), ns, "{value} {unit}");
    }
}

#[test]
fn a_bench_record_names_its_filesystem_and_every_commit_case() {
    let row = admitted(|admission| bench_json(admission, "/data", BENCH));
    assert_eq!(row.get("mount").and_then(Json::as_str), Some("/data"));
    assert_eq!(row.get("filesystem").and_then(Json::as_str), Some("ext4"));
    let sync = row.get("sync").unwrap();
    assert_eq!(
        sync.get("median_ns").and_then(Json::as_u64),
        Some(2_250_000)
    );
    assert_eq!(sync.get("samples").and_then(Json::as_u64), Some(1000));
    for key in ["commit", "beside_sync", "group_of_64", "device_sync"] {
        assert!(row.get(key).is_some(), "{key}");
    }
    // A run that reported no commit case, or no file system, is no record.
    let partial = BENCH.replace("commit/group of 64 ", "commit/group of 65 ");
    assert!(bench_json(&UNLIMITED, "/data", &partial).is_err());
    let anonymous = BENCH.replace(": file system ext4;", ":");
    assert!(bench_json(&UNLIMITED, "/data", &anonymous).is_err());
}

#[test]
fn the_candidate_serves_each_role_the_schema_declares_on_one_group() {
    let schema = "store mail version 1;\n\
                  table t { a u32, primary key (a), }\n\
                  role frontend;\n  role receive;\nrole owner ;\n";
    let roles = admitted(|admission| schema_roles(admission, schema));
    assert_eq!(roles, ["frontend", "receive", "owner"]);
    let config = admitted(|admission| config(admission, &roles, 998));
    assert_eq!(
        config.lines().skip(1).collect::<Vec<_>>(),
        [
            "connections 64",
            "role frontend group 998",
            "role receive group 998",
            "role owner group 998",
        ]
    );
    for refused in [
        "table t {}\n",
        "role frontend\n",
        "role 9lives;\n",
        "role a-b;\n",
        "role frontend;\nrole frontend;\n",
    ] {
        assert!(schema_roles(&UNLIMITED, refused).is_err(), "{refused}");
    }
}

#[test]
fn stats_and_proc_status_read_their_values() {
    let stats = "version 1\ncommit_seq 1\nmemory_bytes 74823463\nholds 0\n";
    assert_eq!(stat(stats, "memory_bytes"), Some(74_823_463));
    assert_eq!(stat(stats, "memory"), None);
    let status = "Name:\ttd-db-server\nVmHWM:\t  241000 kB\nVmRSS:\t  229376 kB\n";
    assert_eq!(status_bytes(status, "VmRSS"), Some(229_376 * 1024));
    assert_eq!(status_bytes(status, "VmHWM"), Some(241_000 * 1024));
    assert_eq!(status_bytes(status, "VmSwap"), None);
}

#[test]
fn the_real_schema_declares_td_mtas_eight_roles() {
    // The tools release joins these in schema.tdb order.
    let text = concat!(
        include_str!("../../../../../td-mta-schema/mail.tdb"),
        include_str!("../../../../../td-mta-schema/statements.tdb")
    );
    // Its column and its assignment named role are not declarations.
    assert!(text.contains("\n    role text(64)?,\n"));
    assert!(text.contains("role = $role,"));
    assert_eq!(
        schema_roles(&UNLIMITED, text).unwrap(),
        [
            "frontend",
            "receive",
            "relay",
            "migadu",
            "acme",
            "owner",
            "replica_publisher",
            "replica_reader",
        ]
    );
}

#[test]
fn only_a_top_level_role_statement_declares_a_role() {
    let schema = "-- role commented;\n\
                  table t {\n    role text(64)?,\n    primary key (role),\n}\n\
                  statement s(role text) { update t set role = $role, x = 'a;b' }\n\
                  role frontend; role\n  receive -- the second\n;\n";
    assert_eq!(
        schema_roles(&UNLIMITED, schema).unwrap(),
        ["frontend", "receive"]
    );
    let many: String = (0..17).map(|i| format!("role r{i};\n")).collect();
    for refused in [
        "role admin;\n",
        "role a b;\n",
        "role ;\n",
        "table t { a u32 ;\n",
        "role x; select 'unterminated;\n",
        many.as_str(),
    ] {
        assert!(schema_roles(&UNLIMITED, refused).is_err(), "{refused}");
    }
    let sixteen: String = (0..16).map(|i| format!("role r{i};\n")).collect();
    assert_eq!(schema_roles(&UNLIMITED, &sixteen).unwrap().len(), 16);
}
