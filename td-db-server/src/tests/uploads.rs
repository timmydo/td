//! An upload's trigram set through the server (DESIGN.md §10, §14):
//! its connection extracts it as the frames arrive and the writer
//! stores it as the row's pending parts, so a trigram index over a blob
//! column finds an uploaded body by its words, not as an `overflow` row
//! every search returns. The store is read back after each serve: no
//! row is `overflow` but those past 65,536 distinct trigrams.

use super::server::{
    activate, admin, call, connected_with, prepare, serving, short_root, stat_of, stats, Sock,
};
use crate::catalog::digest;
use crate::config::Config;
use crate::exec::OVERFLOW_LIST;
use crate::file::{self, NewStore};
use crate::server::admin as adm;
use crate::server::Options;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_db::btree::{Budget as Reads, Direction, Start};
use td_db::cache::Cache;
use td_db::db::{Db, DbConfig};
use td_db::engine::Engine;
use td_db::io::SystemClock;
use td_db_client::client::{Class, Client, Continuation, Error, Outcome, Refusal};
use td_db_client::schema::Schema;
use td_db_client::wire::{Admin, Arg, CallIn, TxnHead};
use td_db_types::Value;
use td_primitives::sha::Digest;

const VT: &str = "store p version 1;
role app;
table m { a u32, id u32, body blob, primary key (a, id), trigram index by_body (a; body), }
command putm(a u32, id u32, body blob) for app { insert m (a, id, body) values ($a, $id, $body); }
command setm(a u32, id u32, body blob) for app {
    update m set body = $body where a = $a and id = $id; }
command delm(a u32, id u32) for app { delete from m where a = $a and id = $id; }
query findm(a u32, term text(64)) for app {
    select id from m where a = $a and body contains $term limit 4096 scan 20000 }
";

/// The index's trees: its first (scope and number to key) is the one
/// past table `m`'s; pending and postings follow the counter's.
const PENDING: u32 = 19;
const POSTINGS: u32 = 20;
/// The pending part an overflow row holds.
const OVERFLOW_PART: u8 = 0xff;

/// A connection of role `app`.
struct App<'s> {
    c: Client<'s, Sock>,
    epoch: [u8; 16],
}

fn connect<'s>(run: &Path, s: &'s Schema<'s>, b: &Budget) -> App<'s> {
    let stream = connected_with(&run.join("app/socket"), Duration::from_secs(60));
    bind(Sock(stream), VT, s, b)
}

/// `stream` bound by `Hello` to the schema of `src`, parsed as `s`,
/// asked again while a generation swaps.
fn bind<'s>(stream: Sock, src: &str, s: &'s Schema<'s>, b: &Budget) -> App<'s> {
    let mut c = Client::new(stream, s, b).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let epoch = loop {
        match c.hello(&digest(src.as_bytes()), "t") {
            Err(Error::Refused(Refusal::SchemaChanged | Refusal::Barrier))
                if Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            r => break r.unwrap().store_epoch,
        }
    };
    App { c, epoch }
}

/// The SHA-256 of `data`.
fn sha(data: &[u8]) -> [u8; 32] {
    td_primitives::sha::Sha256::digest(data)
}

impl App<'_> {
    /// Upload `data` in the frames `cuts` end, then 64 KiB ones: its
    /// ticket.
    fn upload_cut(&mut self, data: &[u8], cuts: &[usize]) -> Result<[u8; 32], Error> {
        self.c.blob_begin(data.len() as u64, &sha(data), 60_000)?;
        let mut at = 0;
        for &c in cuts.iter().chain([&data.len()]) {
            for part in data[at..c].chunks(64 << 10) {
                self.c.blob_data(part)?;
            }
            at = c;
        }
        self.c.blob_end()
    }

    fn upload(&mut self, data: &[u8]) -> [u8; 32] {
        self.upload_cut(data, &[]).unwrap()
    }

    /// Upload `data`, asked again while the role's shares are all held
    /// (`Busy`): one returns once the server has seen it go.
    fn upload_when_free(&mut self, data: &[u8]) -> [u8; 32] {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            match self.upload_cut(data, &[]) {
                Err(Error::Refused(Refusal::Busy)) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                r => break r.unwrap(),
            }
        }
    }

    /// One transaction of `calls`, sent again while it is answered as a
    /// first send may be retried: whether it committed.
    fn txn(&mut self, calls: &[(&str, &[Arg<'_>])]) -> bool {
        let ins: Vec<CallIn<'_>> = calls
            .iter()
            .map(|(name, args)| CallIn {
                statement: self.c.statement(name).unwrap(),
                args,
            })
            .collect();
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let mut op_id = [0u8; 16];
            td_primitives::random::fill(&mut op_id).unwrap();
            let h = TxnHead {
                op_id,
                epoch: self.epoch,
                expires_ms: self.c.now().unwrap() + 3_600_000,
                deadline_ms: 5_000,
            };
            match self.c.txn(&h, &ins) {
                Outcome::Committed { .. } => return true,
                o if o.class(false) == Class::Retry && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                o => {
                    eprintln!("{o:?}");
                    return false;
                }
            }
        }
    }

    fn put(&mut self, a: u32, id: u32, ticket: &[u8; 32]) -> bool {
        let args = [
            Arg::Value(Value::Uint(a.into())),
            Arg::Value(Value::Uint(id.into())),
            Arg::Value(Value::Blob(ticket)),
        ];
        self.txn(&[("putm", &args)])
    }

    /// The candidates a search for `term` in scope `a` returns, every
    /// page, by id.
    fn find(&mut self, a: u32, term: &str) -> Vec<u32> {
        let st = self.c.statement("findm").unwrap();
        let args = [
            Arg::Value(Value::Uint(a.into())),
            Arg::Value(Value::Text(term)),
        ];
        let mut cont = Continuation::new();
        let mut ids = vec![];
        loop {
            let done = self
                .c
                .query(st, &args, &mut cont, &mut |r| {
                    if let Some(Value::Uint(id)) = r.get(0) {
                        ids.push(id as u32);
                    }
                })
                .unwrap();
            if !done.partial {
                break;
            }
        }
        ids.sort_unstable();
        ids
    }
}

/// A new store of [`VT`] at `dir`'s `s` and a run directory `r`.
fn store(dir: &Path, size: u64) -> (std::path::PathBuf, std::path::PathBuf) {
    store_of(dir, size, VT)
}

/// A new store of the schema `src` at `dir`'s `s` and a run directory
/// `r`.
fn store_of(dir: &Path, size: u64, src: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let (store, run) = (dir.join("s"), dir.join("r"));
    std::fs::create_dir(&run).unwrap();
    file::create(
        &store,
        &NewStore {
            size,
            log_bytes: 8 << 20,
            schema: Some(src.as_bytes()),
        },
    )
    .unwrap();
    (store, run)
}

/// Serve `store` with the role line's `role` options while `f` runs,
/// then stop it orderly.
fn serve_then_stop(store: &Path, run: &Path, role: &str, f: impl FnOnce()) {
    let g = std::fs::metadata("/proc/self").unwrap().gid();
    // Room to grow: twice the store.
    let max = 2 * std::fs::metadata(store).unwrap().len();
    let config = Config::parse(&format!(
        "connections 4\nmax-size {max}\nrole app group {g} {role}\n"
    ))
    .unwrap();
    let opts = Options { store, run, config };
    let (exit, ()) = serving(&opts, || {
        f();
        call(&mut admin(run), Admin::Checkpoint, &[adm::STOP]).unwrap();
    });
    assert_eq!(exit, crate::server::Exit::Stopped);
}

/// Serve `store` with the role line's `role` options while `f` runs on
/// a connection of its, then stop it orderly.
fn served(store: &Path, run: &Path, role: &str, f: impl FnOnce(&mut App<'_>)) {
    let b = Budget::new(16 << 20).unwrap();
    let s = Schema::parse(VT.as_bytes(), &b).unwrap();
    serve_then_stop(store, run, role, || f(&mut connect(run, &s, &b)));
}

/// Every row of `tree` in the stopped store at `path`.
fn dump(path: &Path, tree: u32) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let storage = file::open_store(path).unwrap().storage;
    let db = Db::new(
        Cache::new(&Budget::new(usize::MAX).unwrap(), &storage, 1024).unwrap(),
        SystemClock::new(),
        &DbConfig::default(),
    )
    .unwrap();
    let (e, _) = Engine::open(&db).unwrap();
    let snap = e.snapshot().unwrap();
    let mut c = snap.cursor(tree, Direction::Forward, Start::Edge).unwrap();
    let mut out = BTreeMap::new();
    let mut reads = Reads {
        rows: u64::MAX,
        pages: u64::MAX,
    };
    c.next(&mut reads, |k, v| {
        out.insert(k.to_vec(), v.to_vec());
        true
    })
    .unwrap();
    out
}

/// Each pending document, by number: its parts' numbers and values, in
/// part order.
fn pending(path: &Path) -> BTreeMap<u32, Vec<(u8, Vec<u8>)>> {
    let mut docs: BTreeMap<u32, Vec<(u8, Vec<u8>)>> = BTreeMap::new();
    for (k, v) in dump(path, PENDING) {
        let n = k.len();
        let num = u32::from_be_bytes(k[n - 5..n - 1].try_into().unwrap());
        docs.entry(num).or_default().push((k[n - 1], v));
    }
    docs
}

/// No document of the store at `path` is `overflow`, pending or merged.
fn no_overflow(path: &Path) {
    for parts in pending(path).values() {
        assert!(parts.iter().all(|(p, _)| *p != OVERFLOW_PART), "{parts:?}");
    }
    for k in dump(path, POSTINGS).keys() {
        let n = k.len();
        let list = u32::from_be_bytes(k[n - 8..n - 4].try_into().unwrap());
        assert_ne!(list, OVERFLOW_LIST, "a merged overflow row");
    }
}

/// The reference set of `b`: every window packed, sorted, distinct.
fn reference(b: &[u8]) -> Vec<u32> {
    let mut seen = vec![false; 1 << 24];
    for w in b.windows(3) {
        seen[(usize::from(w[0]) << 16) | (usize::from(w[1]) << 8) | usize::from(w[2])] = true;
    }
    (0..1u32 << 24).filter(|&t| seen[t as usize]).collect()
}

/// A document's parts joined, as numbers.
fn joined(parts: &[(u8, Vec<u8>)]) -> Vec<u32> {
    for (i, (p, _)) in parts.iter().enumerate() {
        assert_eq!(usize::from(*p), i, "parts in order from 0");
    }
    parts
        .iter()
        .flat_map(|(_, v)| {
            v.chunks(4)
                .map(|c| u32::from_be_bytes(c.try_into().unwrap()))
        })
        .collect()
}

fn temp(tag: &str) -> td_fs::TempDir {
    td_fs::TempDir::new_in(&short_root().unwrap(), tag).unwrap()
}

/// An uploaded body is indexed by its own trigrams: a search for a word
/// only it holds returns it alone, and its pending parts are the set of
/// its bytes, not the `overflow` part every search would return.
#[test]
fn an_uploaded_body_is_found_by_its_words_alone() {
    let _serial = super::hooks();
    let dir = temp("tdtu");
    let (store, run) = store(dir.path(), 64 << 20);
    let bodies: [&[u8]; 3] = [
        b"Subject: lunch\r\n\r\nthe zymurgist brews on friday",
        b"Subject: the report\r\n\r\nattached, as promised",
        b"Subject: hello\r\n\r\nno words of note",
    ];
    served(&store, &run, "", |app| {
        for (i, body) in bodies.iter().enumerate() {
            let t = app.upload(body);
            assert!(app.put(1, i as u32 + 1, &t));
        }
        assert_eq!(app.find(1, "zymurgist"), [1]);
        assert_eq!(app.find(1, "promised"), [2]);
        assert_eq!(app.find(1, "Subject: "), [1, 2, 3]);
        assert_eq!(app.find(1, "absent"), [] as [u32; 0]);
        assert_eq!(app.find(2, "zymurgist"), [] as [u32; 0]);
    });
    let docs = pending(&store);
    assert_eq!(docs.len(), 3);
    for (parts, body) in docs.values().zip(bodies) {
        assert_eq!(joined(parts), reference(body));
    }
    no_overflow(&store);
}

/// A trigram across a frame's edge is the body's whether the edge cuts
/// it after its first byte or its second: a short word uploaded cut at
/// every offset, and a byte a frame, is found every time and its parts
/// are its bytes' set.
#[test]
fn a_word_cut_at_every_offset_is_found() {
    let _serial = super::hooks();
    let dir = temp("tdtc");
    let (store, run) = store(dir.path(), 64 << 20);
    let body = b"a quokka sat";
    let mut ids = vec![];
    served(&store, &run, "", |app| {
        for cut in 1..body.len() {
            let t = app.upload_cut(body, &[cut]).unwrap();
            assert!(app.put(1, cut as u32, &t));
            ids.push(cut as u32);
        }
        let ones: Vec<usize> = (1..body.len()).collect();
        let t = app.upload_cut(body, &ones).unwrap();
        assert!(app.put(1, 100, &t));
        ids.push(100);
        for term in ["quokka", "a quo", "ka sat", "kka s"] {
            assert_eq!(app.find(1, term), ids, "{term}");
        }
        assert_eq!(app.find(1, "quokkas"), [] as [u32; 0]);
    });
    let docs = pending(&store);
    assert_eq!(docs.len(), ids.len());
    for parts in docs.values() {
        assert_eq!(joined(parts), reference(body));
    }
    no_overflow(&store);
}

/// Bytes each window of which differs from every other: the greedy de
/// Bruijn sequence of order 3 over the 41 symbols `0` to `X`, 68,923
/// bytes of text with no lower case.
fn de_bruijn() -> Vec<u8> {
    let mut seen = vec![false; 1 << 24];
    let mut out = vec![b'0', b'0'];
    loop {
        let n = out.len();
        let w = (usize::from(out[n - 2]) << 16) | (usize::from(out[n - 1]) << 8);
        let Some(c) = (b'0'..=b'X').rev().find(|&c| !seen[w | usize::from(c)]) else {
            return out;
        };
        seen[w | usize::from(c)] = true;
        out.push(c);
    }
}

/// An empty body is one empty part 0, found by a term too short for a
/// trigram and by no other; a body of 65,536 distinct trigrams is its
/// set in 69 parts; one of 65,537 is `overflow`, one empty part 255,
/// and every search's candidate.
#[test]
fn an_empty_body_a_full_set_and_an_overflow() {
    let _serial = super::hooks();
    let dir = temp("tdte");
    let (store, run) = store(dir.path(), 64 << 20);
    let db = de_bruijn();
    let full = &db[..65_538];
    let over = &db[..65_539];
    served(&store, &run, "", |app| {
        let t = app.upload(b"");
        assert!(app.put(1, 1, &t));
        let t = app.upload(full);
        assert!(app.put(1, 2, &t));
        let t = app.upload(over);
        assert!(app.put(1, 3, &t));
        assert_eq!(app.find(1, "ab"), [1, 2, 3]);
        assert_eq!(app.find(1, "abc"), [3]);
        // A run of the full body's own: its trigrams, and the overflow
        // row's.
        let term = std::str::from_utf8(&full[1000..1040]).unwrap();
        assert_eq!(app.find(1, term), [2, 3]);
    });
    let docs = pending(&store);
    let d: Vec<&Vec<(u8, Vec<u8>)>> = docs.values().collect();
    assert_eq!(d.len(), 3);
    assert_eq!(d[0], &vec![(0u8, vec![])]);
    assert_eq!(d[1].len(), 69);
    assert_eq!(joined(d[1]), reference(full));
    assert_eq!(d[2], &vec![(OVERFLOW_PART, vec![])]);
}

/// A body of the largest blob the default configuration takes, 64 MiB
/// of words in 64 KiB frames, carries its set, its last word found.
#[test]
fn a_body_of_the_largest_blob_carries_its_set() {
    let _serial = super::hooks();
    let dir = temp("tdtl");
    let (store, run) = store(dir.path(), 160 << 20);
    let mut body = Vec::with_capacity(64 << 20);
    let mut x = 0x2545_f491_u64;
    while body.len() < 64 << 20 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let len = 2 + (x % 9) as usize;
        for i in 0..len {
            body.push(b'a' + ((x >> (8 + 4 * i)) % 23) as u8);
        }
        body.push(b' ');
    }
    body.truncate((64 << 20) - 8);
    body.extend_from_slice(b" zymurgy");
    assert_eq!(body.len(), 64 << 20);
    let want = reference(&body);
    served(&store, &run, "", |app| {
        let t = app.upload(&body);
        assert!(app.put(1, 1, &t));
        let t = app.upload(b"a small one");
        assert!(app.put(1, 2, &t));
        assert_eq!(app.find(1, "zymurgy"), [1]);
        assert_eq!(app.find(1, "small"), [2]);
    });
    let docs = pending(&store);
    assert_eq!(joined(docs.values().next().unwrap()), want);
    no_overflow(&store);
}

/// An upload abandoned part way, refused at its end, or whose ticket
/// expires unlinked gives its set's buffer back: with one set for the
/// role, each next upload is still indexed by its own trigrams.
#[test]
fn an_abandoned_upload_gives_its_set_back() {
    let _serial = super::hooks();
    let dir = temp("tdta");
    let (store, run) = store(dir.path(), 64 << 20);
    let b = Budget::new(16 << 20).unwrap();
    let s = Schema::parse(VT.as_bytes(), &b).unwrap();
    served(&store, &run, "uploads 1", |app| {
        // Part way, then the connection closes.
        {
            let mut other = connect(&run, &s, &b);
            let body = b"never finished: a pangolin";
            other
                .c
                .blob_begin(body.len() as u64, &sha(body), 60_000)
                .unwrap();
            other.c.blob_data(&body[..10]).unwrap();
        }
        // The role's one upload returns once the server sees the close.
        let t = app.upload_when_free(b"first: an aardvark");
        assert!(app.put(1, 1, &t));
        // Refused at its end: another digest than its bytes'.
        let body = b"refused: a narwhal";
        app.c
            .blob_begin(body.len() as u64, &sha(b"other"), 60_000)
            .unwrap();
        app.c.blob_data(body).unwrap();
        assert!(app.c.blob_end().is_err());
        let t = app.upload(b"second: a bandicoot");
        assert!(app.put(1, 2, &t));
        // A ticket that expires unlinked: its share and set return
        // within a second past its deadline, which is long enough for
        // the upload itself on a loaded host.
        let body = b"expired: a capybara";
        app.c
            .blob_begin(body.len() as u64, &sha(body), 400)
            .unwrap();
        app.c.blob_data(body).unwrap();
        app.c.blob_end().unwrap();
        let t = app.upload_when_free(b"third: a dugong");
        assert!(app.put(1, 3, &t));
        assert_eq!(app.find(1, "aardvark"), [1]);
        assert_eq!(app.find(1, "bandicoot"), [2]);
        assert_eq!(app.find(1, "dugong"), [3]);
        for gone in ["pangolin", "narwhal", "capybara"] {
            assert_eq!(app.find(1, gone), [] as [u32; 0], "{gone}");
        }
    });
    assert_eq!(pending(&store).len(), 3);
    no_overflow(&store);
}

/// A schema with a blob and no trigram index over it.
const V0: &str = "store p version 1;
role app;
table k { a u32, id u32, body blob, primary key (a, id), }
command putk(a u32, id u32, body blob) for app { insert k (a, id, body) values ($a, $id, $body); }
";

/// An upload begun while the schema has no trigram index on a blob
/// column takes no set, and a later schema's index takes its row in as
/// `overflow`: every search's candidate, its own words' too. One begun
/// after the activation, on the same connection, is its words'.
#[test]
fn an_upload_from_before_a_blob_index_is_overflow() {
    across_activation(
        "tdtg",
        |app| app.upload(b"before: an okapi"),
        |app, before| {
            assert!(app.put(1, 1, &before));
            let after = app.upload(b"after: a quagga");
            assert!(app.put(1, 2, &after));
            assert_eq!(app.find(1, "okapi"), [1]);
            assert_eq!(app.find(1, "quagga"), [1, 2]);
            assert_eq!(app.find(1, "absent"), [1]);
        },
    );
}

/// The same body uploaded again on one connection, after an activation
/// adds a blob trigram index, replaces the ticket it uploaded before:
/// the row linked is indexed by the new upload's set, not `overflow` by
/// the old ticket's lack of one.
#[test]
fn an_upload_again_replaces_its_earlier_ticket() {
    across_activation(
        "tdtr",
        |app| app.upload(b"again: an okapi"),
        |app, before| {
            let again = app.upload(b"again: an okapi");
            assert_eq!(again, before);
            assert!(app.put(1, 1, &again));
            assert_eq!(app.find(1, "okapi"), [1]);
            assert_eq!(app.find(1, "absent"), [] as [u32; 0]);
        },
    );
}

/// Serve a store of [`V0`]; on one connection run `before`, activate
/// [`VT`] with `V0`'s table beside it, bind the same connection to it,
/// its tickets kept, and run `after` with what `before` returned.
fn across_activation(
    tag: &str,
    before: impl FnOnce(&mut App<'_>) -> [u8; 32],
    after: impl FnOnce(&mut App<'_>, [u8; 32]),
) {
    let _serial = super::hooks();
    let dir = temp(tag);
    let (store, run) = store_of(dir.path(), 64 << 20, V0);
    let v2 = VT.replace("store p version 1;", "store p version 2;")
        + "table k { a u32, id u32, body blob, primary key (a, id), }\n"
        + "command putk(a u32, id u32, body blob) for app { \
           insert k (a, id, body) values ($a, $id, $body); }\n";
    let b = Budget::new(16 << 20).unwrap();
    let (s0, s2) = (
        Schema::parse(V0.as_bytes(), &b).unwrap(),
        Schema::parse(v2.as_bytes(), &b).unwrap(),
    );
    serve_then_stop(&store, &run, "", || {
        let stream = connected_with(&run.join("app/socket"), Duration::from_secs(60));
        let mut app = bind(Sock(stream), V0, &s0, &b);
        let held = before(&mut app);
        let mut a = admin(&run);
        prepare(&mut a, &v2).unwrap();
        activate(&mut a, adm::ACTIVATE).unwrap();
        let mut app = bind(app.c.into_transport(), &v2, &s2, &b);
        after(&mut app, held);
    });
}

/// The writer's maintenance steps so far.
fn maintenance(run: &Path) -> u64 {
    stat_of(&stats(&mut admin(run)), "maintenance")
}

/// Wait for the writer's maintenance, which rows put since it read
/// `first` started, to run and go quiet: its step count past `first`,
/// then still for four times the longest gap seen between its changes
/// and at least a second (`bench/mta.rs`'s rule), so a slow step under
/// way cannot pass for quiet.
fn settle(run: &Path, first: u64) {
    let mut a = admin(run);
    let start = Instant::now();
    let (mut last, mut changed, mut longest) = (first, start, Duration::ZERO);
    loop {
        assert!(start.elapsed() < Duration::from_secs(120), "never settled");
        std::thread::sleep(Duration::from_millis(50));
        let now = stat_of(&stats(&mut a), "maintenance");
        let at = Instant::now();
        if now != last {
            longest = longest.max(at.duration_since(changed));
            (last, changed) = (now, at);
        } else if last != first
            && at.duration_since(changed) >= (4 * longest).max(Duration::from_secs(1))
        {
            return;
        }
    }
}

/// Uploaded rows merged into the postings and pending beside them, then
/// updated and deleted: each search returns exactly the rows that hold
/// its word, before and after the merges that follow, and no row is
/// `overflow`.
#[test]
fn uploaded_rows_merge_update_and_delete() {
    let _serial = super::hooks();
    let dir = temp("tdtm");
    let (store, run) = store(dir.path(), 64 << 20);
    let planted = |i: u32| i % 50 == 7;
    let body = |i: u32| {
        let word = if planted(i) { "zymurgy" } else { "hello" };
        format!("message {i:04} says {word}")
    };
    served(
        &store,
        &run,
        "uploads 16\nuploads-per-connection 16",
        |app| {
            // 272 rows, 16 a transaction: past the 256 pending that start a
            // merge of the oldest 64.
            let put_rows = |app: &mut App<'_>, from: u32, n: u32| {
                for batch in (from..from + n).collect::<Vec<_>>().chunks(16) {
                    let tickets: Vec<[u8; 32]> = batch
                        .iter()
                        .map(|&i| app.upload(body(i).as_bytes()))
                        .collect();
                    let args: Vec<[Arg<'_>; 3]> = batch
                        .iter()
                        .zip(&tickets)
                        .map(|(&i, t)| {
                            [
                                Arg::Value(Value::Uint(1)),
                                Arg::Value(Value::Uint(i.into())),
                                Arg::Value(Value::Blob(t)),
                            ]
                        })
                        .collect();
                    let calls: Vec<(&str, &[Arg<'_>])> =
                        args.iter().map(|a| ("putm", &a[..])).collect();
                    assert!(app.txn(&calls));
                }
            };
            let m = maintenance(&run);
            put_rows(app, 1, 272);
            settle(&run, m);
            let mut want: Vec<u32> = (1..=272).filter(|&i| planted(i)).collect();
            assert_eq!(app.find(1, "zymurgy"), want);
            assert_eq!(app.find(1, "message 0100 "), [100]);
            // Row 7, merged, takes another body; row 57, merged, goes.
            let t = app.upload(b"message 0007 says kumquat");
            let args = [
                Arg::Value(Value::Uint(1)),
                Arg::Value(Value::Uint(7)),
                Arg::Value(Value::Blob(&t)),
            ];
            assert!(app.txn(&[("setm", &args)]));
            let args = [Arg::Value(Value::Uint(1)), Arg::Value(Value::Uint(57))];
            assert!(app.txn(&[("delm", &args)]));
            want.retain(|&i| i != 7 && i != 57);
            assert_eq!(app.find(1, "zymurgy"), want);
            assert_eq!(app.find(1, "kumquat"), [7]);
            assert_eq!(app.find(1, "message 0057"), [] as [u32; 0]);
            // More rows, more merges past the deleted and rewritten ones.
            let m = maintenance(&run);
            put_rows(app, 273, 64);
            settle(&run, m);
            want.extend((273..=336).filter(|&i| planted(i)));
            assert_eq!(app.find(1, "zymurgy"), want);
            assert_eq!(app.find(1, "kumquat"), [7]);
            assert_eq!(app.find(1, "message 0057"), [] as [u32; 0]);
        },
    );
    // Merged: some postings, fewer pending documents than rows; none of
    // either `overflow`.
    assert!(!dump(&store, POSTINGS).is_empty());
    let docs = pending(&store);
    assert!(docs.len() < 335 && !docs.is_empty(), "{}", docs.len());
    no_overflow(&store);
}

/// One connection may hold every upload the store has. A commit gives back
/// those that it links, wherever they are among these, and no other.
#[test]
fn a_commit_gives_back_the_uploads_it_links() {
    use td_db::blob::MAX_UPLOADS;
    const HALF: usize = MAX_UPLOADS / 2;
    let _serial = super::hooks();
    let dir = temp("tdall");
    let (store, run) = store(dir.path(), 64 << 20);
    let role = format!("uploads {MAX_UPLOADS}\nuploads-per-connection {MAX_UPLOADS}");
    served(&store, &run, &role, |app| {
        let upload = |app: &mut App<'_>, from: usize, to: usize| -> Vec<[u8; 32]> {
            let bodies = (from..to).map(|n| format!("body {n}"));
            bodies.map(|body| app.upload(body.as_bytes())).collect()
        };
        let is_full = |app: &mut App<'_>| {
            let more = app.upload_cut(b"one more", &[]);
            matches!(more, Err(Error::Refused(Refusal::Busy)))
        };
        let mut next = 0;
        let mut link = |app: &mut App<'_>, tickets: &[[u8; 32]]| {
            let args: Vec<_> = tickets
                .iter()
                .map(|ticket| {
                    next += 1;
                    [
                        Arg::Value(Value::Uint(1)),
                        Arg::Value(Value::Uint(next)),
                        Arg::Value(Value::Blob(ticket)),
                    ]
                })
                .collect();
            let calls: Vec<(&str, &[Arg<'_>])> = args.iter().map(|a| ("putm", &a[..])).collect();
            assert!(app.txn(&calls));
        };
        let first = upload(app, 0, MAX_UPLOADS);
        assert!(is_full(app));
        link(app, &first[HALF..]);
        // Their places are free, and only theirs.
        let second = upload(app, MAX_UPLOADS, MAX_UPLOADS + HALF);
        assert!(is_full(app));
        link(app, &first[..HALF]);
        link(app, &second);
        upload(app, 2 * MAX_UPLOADS, 3 * MAX_UPLOADS);
    });
}
