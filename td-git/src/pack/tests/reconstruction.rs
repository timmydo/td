//! Per-operation work budgets over a growing history.
use crate::pack::tests::Lower;
use crate::pack::*;
use td_alloc::Alloc;

// Each file body; later files are deltas of the seed's or whole.
const SIZE: usize = 4096;
const MAIN: &str = "refs/heads/main";

// Distinct objects get distinct IDs. SHA-256 serves only the index
// checksum, which the test encoder fills with the same value.
fn hash(format: Format, data: &[u8]) -> Id {
    if format == Format::Sha256 {
        return Id::Sha256([8; 32]);
    }
    let mut out = [0u8; 20];
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for (i, b) in data.iter().enumerate() {
        h = (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
        out[i % 20] ^= (h >> 32) as u8;
    }
    out[0] ^= h as u8;
    Id::Sha1(out)
}

fn object_id(kind: Kind, body: &[u8]) -> Id {
    let mut object = format!("{} {}\0", kind.name(), body.len()).into_bytes();
    object.extend_from_slice(body);
    hash(Format::Sha1, &object)
}

fn file(n: u8) -> Vec<u8> {
    let mut body = vec![b'x'; SIZE];
    *body.last_mut().unwrap() = n;
    body
}

// The seed's file with its last byte replaced by `n`.
fn program(n: u8) -> Vec<u8> {
    let mut program = Vec::new();
    for _ in 0..2 {
        program.extend([(SIZE & 127) as u8 | 128, (SIZE >> 7) as u8]);
    }
    let copied = SIZE - 1;
    program.extend([0x80 | 0x30, copied as u8, (copied >> 8) as u8, 1, n]);
    program
}

fn tree(files: &[(u8, Id)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (n, id) in files {
        body.extend(format!("100644 f{n:03}\0").as_bytes());
        body.extend(id.as_bytes());
    }
    body
}

fn commit(tree: Id, parent: Option<Id>) -> Vec<u8> {
    let parent = parent.map_or(String::new(), |p| format!("parent {p}\n"));
    format!("tree {tree}\n{parent}author T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n").into_bytes()
}

// The sum of every object body in a snapshot's closure.
fn bodies(pack: &[u8], tip: Id) -> u64 {
    let hex = tip.to_string();
    let tip = Tip::from_ref(Format::Sha1, &hex, MAIN)
        .unwrap()
        .time_bounded();
    let a = Alloc::UNLIMITED;
    let rows = tip.verify_pack(&a, pack, hash).unwrap();
    rows.iter().map(|row| row.size as u64).sum()
}

#[test]
fn file_walk_rebuilds_and_extends_the_same_graph_in_steps() {
    let a = Alloc::UNLIMITED;
    let mut history = History::seed(&a);
    for n in 1..=24 {
        let (tip, incoming) = history.push(&a, n, 1, n % 2 == 0);
        history.advance(&a, tip, &incoming).unwrap();
    }
    let hex = history.tip();
    let tip = Tip::from_ref(Format::Sha1, &hex, MAIN)
        .unwrap()
        .time_bounded();
    let (new, extra) = history.push(&a, 25, 2, false);
    let name = new.to_string();
    let next = Tip::from_ref(Format::Sha1, &name, MAIN)
        .unwrap()
        .time_bounded();
    let inc = next.increment(&extra, hash).unwrap();
    let size = history.pack.len();
    assert!(size > 4096);
    let header = (history.pack.first_chunk().unwrap(), size);
    let read = |at: usize, dst: &mut [u8]| {
        assert!(at >= 12 && at + dst.len() <= size - 20 && dst.len() <= 4096);
        dst.copy_from_slice(&history.pack[at..at + dst.len()]);
        Ok(())
    };
    let rebuilt = tip.snapshot_index_from(&a, header, &read, hash).unwrap();
    let encode = |index: SnapshotIndex| index.encode(&a, &[7; 32], |_| [8; 32]).unwrap();
    assert_eq!(encode(rebuilt), history.cache(&a).bytes);
    assert!(matches!(
        tip.snapshot_index_from(&a, header, &|_, _| Err(Error::Read), hash),
        Err(Error::Read)
    ));
    assert!(matches!(
        tip.snapshot_index_from(&Alloc::new(0), header, &read, hash),
        Err(Error::Allocation)
    ));
    let extended = inc
        .rebuild_index_from(&a, history.tip, header, &read, hash)
        .unwrap();
    history.advance(&a, new, &extra).unwrap();
    assert_eq!(encode(extended), history.cache(&a).bytes);
}

#[test]
fn a_repack_holds_no_more_than_its_limit() {
    let a = Alloc::UNLIMITED;
    let mut history = History::seed(&a);
    let end = history.pack.len() - 20;
    for n in 1..=10 {
        let (tip, incoming) = history.push(&a, n, 1, true);
        history.advance(&a, tip, &incoming).unwrap();
    }
    let hex = history.tip.to_string();
    let tip = Tip::from_ref(Format::Sha1, &hex, MAIN).unwrap();
    let cache = history.cache(&a);
    let read = |at: usize, dst: &mut [u8]| {
        dst.copy_from_slice(history.pack.get(at..at + dst.len()).ok_or(Error::Read)?);
        Ok(())
    };
    let prefix = history.pack.first_chunk().unwrap();
    let repack = |limit: usize| {
        let mut out = Vec::with_capacity(limit);
        out.extend_from_slice(history.pack.get(..end).unwrap());
        let done = tip
            .indexed_reader(&a, prefix, history.pack.len(), &cache, &read, hash)
            .unwrap()
            .unwrap()
            .repack_entries(end, limit.saturating_sub(end + 20), |part| {
                out.extend_from_slice(part);
                Ok(())
            });
        match done {
            Ok(n) => {
                let all = n + u32::from_be_bytes(out[8..12].try_into().unwrap());
                out[8..12].copy_from_slice(&all.to_be_bytes());
                out.extend_from_slice(hash(Format::Sha1, &out).as_bytes());
                (true, out)
            }
            Err(e) => {
                assert_eq!(e, Error::Exceeds(Bound::Snapshot));
                (false, out)
            }
        }
    };
    let (done, whole) = repack(2 * history.pack.len());
    assert!(done);
    assert_eq!(repack(whole.len()), (true, whole.clone()));
    for limit in [end, whole.len() - 1] {
        let (done, out) = repack(limit);
        assert!(!done && out.capacity() <= limit, "{limit}");
    }
}

#[test]
fn a_snapshots_writer_is_bound_by_its_bytes_alone() {
    let a = Alloc::UNLIMITED;
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend(500_001u32.to_be_bytes());
    assert_eq!(
        Writer::resume(&a, &mut pack.clone(), 0, 4096).err(),
        Some(Error::Exceeds(Bound::Entries))
    );
    let mut out = pack.clone();
    let mut writer = Writer::snapshot(&a, &mut out, 4096).unwrap();
    writer.object(Kind::Blob, b"one more").unwrap();
    assert_eq!(writer.count(), 500_002);
    let mut seed = 1u64;
    let noise = [0u8; 8192].map(|_| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 56) as u8
    });
    assert_eq!(
        writer.object(Kind::Blob, &noise),
        Err(Error::Exceeds(Bound::Snapshot))
    );
    assert_eq!(
        Writer::snapshot(&a, &mut pack, 11).err(),
        Some(Error::Exceeds(Bound::Snapshot))
    );
}

// `index` in the format before this one, which had 8 more bytes on each
// side of the count of links, after the version, binding and tip.
fn previous(index: &CachedIndex) -> CachedIndex {
    let (head, rest) = index.bytes.split_at(8 + 32 + 20);
    let (links, rest) = rest.split_at(4);
    let mut bytes = [head, &[7; 8], links, &[7; 8], rest].concat();
    *bytes.get_mut(7).unwrap() -= 1;
    CachedIndex {
        digest: index.digest,
        bytes,
    }
}

// A branch advanced the way the forge advances main: each push a thin
// pack of one commit whose files are REF deltas of the seed's file,
// verified against the cached index of the snapshot it extends.
struct History {
    pack: Vec<u8>,
    index: SnapshotIndex,
    tip: Id,
    seed: Id,
}

impl History {
    fn seed(a: &Alloc) -> Self {
        let body = file(0);
        let seed = object_id(Kind::Blob, &body);
        let root = tree(&[(0, seed)]);
        let first = commit(object_id(Kind::Tree, &root), None);
        let tip = object_id(Kind::Commit, &first);
        let mut pack = Vec::new();
        let mut writer = Writer::new(a, &mut pack, MAX_PACK).unwrap();
        writer.object(Kind::Blob, &body).unwrap();
        writer.object(Kind::Tree, &root).unwrap();
        writer.object(Kind::Commit, &first).unwrap();
        writer.finish(Format::Sha1, &hash).unwrap();
        let hex = tip.to_string();
        let index = Tip::from_ref(Format::Sha1, &hex, MAIN)
            .unwrap()
            .snapshot_index(a, &pack, hash)
            .unwrap();
        Self {
            pack,
            index,
            tip,
            seed,
        }
    }

    // One commit adding files `first..first + count`, as deltas of the
    // seed's file or whole.
    fn push(&self, a: &Alloc, first: u8, count: u8, whole: bool) -> (Id, Vec<u8>) {
        let mut files = Vec::new();
        let mut pack = Vec::new();
        let mut writer = Writer::new(a, &mut pack, MAX_PACK).unwrap();
        for n in first..first + count {
            files.push((n, object_id(Kind::Blob, &file(n))));
            if whole {
                writer.object(Kind::Blob, &file(n)).unwrap();
            } else {
                writer.delta(self.seed, &program(n)).unwrap();
            }
        }
        let root = tree(&files);
        let body = commit(object_id(Kind::Tree, &root), Some(self.tip));
        writer.object(Kind::Tree, &root).unwrap();
        writer.object(Kind::Commit, &body).unwrap();
        writer.finish(Format::Sha1, &hash).unwrap();
        (object_id(Kind::Commit, &body), pack)
    }

    fn cache(&self, a: &Alloc) -> CachedIndex {
        CachedIndex {
            digest: [7; 32],
            bytes: self.index.encode(a, &[7; 32], |_| [8; 32]).unwrap(),
        }
    }

    // Extend through the cached index, or on a miss by verifying the
    // stored snapshot again under `old`'s allowance.
    fn extend(&mut self, a: &Alloc, new: Id, incoming: &[u8], cached: bool) -> Result<(), Error> {
        let hex = new.to_string();
        let tip = Tip::from_ref(Format::Sha1, &hex, MAIN).unwrap();
        let tip = if cached { tip } else { tip.time_bounded() };
        let cache = cached.then(|| self.cache(a));
        let (pack, index) = tip.extend_snapshot(a, self.tip, incoming, hash, |_| {
            Ok::<_, Error>((self.pack.clone(), cache))
        })?;
        (self.pack, self.index, self.tip) = (pack, index, new);
        Ok(())
    }

    fn advance(&mut self, a: &Alloc, new: Id, incoming: &[u8]) -> Result<(), Error> {
        self.extend(a, new, incoming, true)
    }

    fn tip(&self) -> String {
        self.tip.to_string()
    }
}

// Caps a few files cross: each advance below reconstructs at most two
// files and inflates at most one.
fn lower() -> Lower {
    Lower::caps(|caps| {
        caps.reconstructed = 3 * SIZE as u64;
        caps.inflated = 2 * SIZE;
    })
}

#[test]
fn each_advance_and_read_pays_only_for_its_own_objects() {
    let a = Alloc::UNLIMITED;
    let _lower = lower();
    let mut history = History::seed(&a);
    // Each delta advance reconstructs the seed's file and its own.
    for n in 1..=6 {
        let (tip, incoming) = history.push(&a, n, 1, false);
        history.advance(&a, tip, &incoming).unwrap();
    }
    // Each whole advance inflates its own file.
    for n in 7..=9 {
        let (tip, incoming) = history.push(&a, n, 1, true);
        history.advance(&a, tip, &incoming).unwrap();
    }
    // A cache miss verifies the stored snapshot again before the push.
    let (tip, incoming) = history.push(&a, 10, 1, false);
    history.extend(&a, tip, &incoming, false).unwrap();
    // The history's bodies and whole files are far past both caps.
    assert!(bodies(&history.pack, history.tip) > 10 * SIZE as u64);

    // A fetch reads through the cached index and pays for its objects.
    let hex = history.tip();
    let tip = Tip::from_ref(Format::Sha1, &hex, MAIN).unwrap();
    let cache = history.cache(&a);
    let read = |at: usize, dst: &mut [u8]| {
        dst.copy_from_slice(history.pack.get(at..at + dst.len()).ok_or(Error::Read)?);
        Ok(())
    };
    let prefix = history.pack.first_chunk().unwrap();
    let size = history.pack.len();
    let mut reader = tip
        .indexed_reader(&a, prefix, size, &cache, &read, hash)
        .unwrap()
        .unwrap();
    let path = |name: &'static [u8]| RepoPath::new(name).unwrap();
    assert_eq!(reader.read_path(path(b"f010")).unwrap().1, file(10));
    // The previous format is read like the current one, by a reader and
    // by an advance, until it is damaged. The one before that is not.
    assert!(!cache.outdated());
    let old = previous(&history.cache(&a));
    assert!(old.outdated() && old.matches_binding());
    assert!(old.bytes.len() <= SnapshotIndex::most(history.index.order.len()));
    let mut reader = tip
        .indexed_reader(&a, prefix, size, &old, &read, hash)
        .unwrap()
        .unwrap();
    assert_eq!(reader.graph(), Some(history.index.graph()));
    assert_eq!(reader.read_path(path(b"f010")).unwrap().1, file(10));
    let count = history.index.order.len();
    let decoded = SnapshotIndex::decode(
        &a,
        history.index.tip,
        count,
        size - 20,
        &old.digest,
        &old.bytes,
        &hash,
    );
    let sha256 = |b: &[u8]| hash(Format::Sha256, b).as_bytes().try_into().unwrap();
    let again = decoded.unwrap().encode(&a, &old.digest, sha256).unwrap();
    assert!(again == cache.bytes, "not the same index in the new format");
    let mut damaged = previous(&history.cache(&a));
    *damaged.bytes.get_mut(10).unwrap() ^= 1;
    let mut older = previous(&history.cache(&a));
    *older.bytes.get_mut(7).unwrap() = 2;
    assert!(!older.outdated() && !older.matches_binding());
    for unread in [damaged, older] {
        assert!(tip
            .indexed_reader(&a, prefix, size, &unread, &read, hash)
            .unwrap()
            .is_none());
    }
    // A cache miss verifies the whole stored history, bounded by time.
    let mut reader = tip
        .time_bounded()
        .reader(&a, &history.pack, None, hash)
        .unwrap();
    let blob = |n| object_id(Kind::Blob, &file(n));
    assert_eq!(reader.read_blob(blob(6)).unwrap(), file(6));
    // A request pays for what it reads: a second whole file is past this
    // one's inflation cap, and within the next request's.
    assert_eq!(
        reader.read_blob(blob(9)),
        Err(Error::Exceeds(Bound::Inflated))
    );
    let mut reader = tip
        .indexed_reader(&a, prefix, size, &cache, &read, hash)
        .unwrap()
        .unwrap();
    assert_eq!(reader.read_blob(blob(9)).unwrap(), file(9));
    assert_eq!(
        tip.time_bounded()
            .verify_snapshot(&a, &history.pack, hash)
            .map(|o| o.len()),
        Ok(3 + 10 * 3)
    );
    // The same pack as a sender's has the byte totals.
    assert_eq!(
        tip.reader(&a, &history.pack, None, hash).err(),
        Some(Error::Exceeds(Bound::Inflated))
    );
    let _inflated = Lower::caps(|caps| caps.inflated = MAX_INFLATED);
    assert_eq!(
        tip.verify_snapshot(&a, &history.pack, hash).err(),
        Some(Error::Exceeds(Bound::Reconstructed))
    );
}

#[test]
fn a_small_push_buys_no_more_than_one_advance_of_work() {
    let a = Alloc::UNLIMITED;
    let _lower = lower();
    let mut history = History::seed(&a);
    // Three files of copies of the seed's: a few bytes each in the pack,
    // a whole file each to reconstruct, past the advance's cap.
    let (tip, bomb) = history.push(&a, 1, 3, false);
    assert!(bomb.len() < SIZE / 8);
    assert_eq!(
        history.advance(&a, tip, &bomb),
        Err(Error::Exceeds(Bound::Reconstructed))
    );
    // A time-bounded tip verifies only the stored base without a total,
    // on a cache hit or a miss; the advance keeps its own.
    let hex = tip.to_string();
    let timed = Tip::from_ref(Format::Sha1, &hex, MAIN)
        .unwrap()
        .time_bounded();
    for cache in [Some(history.cache(&a)), None] {
        let pack = history.pack.clone();
        let load = move |_| Ok::<_, Error>((pack, cache));
        assert_eq!(
            timed
                .extend_snapshot(&a, history.tip, &bomb, hash, load)
                .err(),
            Some(Error::Exceeds(Bound::Reconstructed))
        );
    }
    // The old base it decodes counts too: two deltas and their base
    // are three files.
    let (tip, two) = history.push(&a, 1, 2, false);
    assert_eq!(
        history.advance(&a, tip, &two),
        Err(Error::Exceeds(Bound::Reconstructed))
    );
    // Its entries inflate against the advance's own cap.
    let (tip, whole) = history.push(&a, 1, 2, true);
    assert_eq!(
        history.advance(&a, tip, &whole),
        Err(Error::Exceeds(Bound::Inflated))
    );
    // One delta fits. Only the graph's links carry to the next advance:
    // the seed's two and this commit's three.
    let (tip, one) = history.push(&a, 1, 1, false);
    history.advance(&a, tip, &one).unwrap();
    assert_eq!(history.index.limits.links, 2 + 3);
}

#[test]
fn a_snapshot_outgrows_what_one_push_may_add() {
    let a = Alloc::UNLIMITED;
    let mut history = History::seed(&a);
    let (_, one) = history.push(&a, 1, 1, false);
    // One commit of one file is three objects and three links.
    let cap = one.len() + 16;
    let _lower = Lower::caps(|caps| {
        caps.pack = cap;
        caps.entries = 3;
        caps.links = 3;
    });
    for n in 1..=9 {
        let (tip, incoming) = history.push(&a, n, 1, false);
        assert!(incoming.len() <= cap);
        history.extend(&a, tip, &incoming, n % 4 != 0).unwrap();
    }
    assert!(history.pack.len() > 4 * cap);
    assert_eq!(history.index.graph(), (3 + 9 * 3, 2 + 9 * 3));

    // Two files at once are past each cap of one push.
    let (tip, two) = history.push(&a, 10, 2, false);
    let refused = |history: &mut History, change: fn(&mut Caps)| {
        let _raised = Lower::caps(change);
        history.advance(&a, tip, &two).err()
    };
    assert_eq!(
        refused(&mut history, |_| {}),
        Some(Error::Exceeds(Bound::Pack))
    );
    assert_eq!(
        refused(&mut history, |caps| caps.pack = MAX_PACK),
        Some(Error::Exceeds(Bound::Entries))
    );
    assert_eq!(
        refused(&mut history, |caps| (caps.pack, caps.entries) =
            (MAX_PACK, 4)),
        Some(Error::Exceeds(Bound::Links))
    );
    // A sender gets no more for a whole history than for an addition.
    let hex = history.tip();
    let tip = Tip::from_ref(Format::Sha1, &hex, MAIN).unwrap();
    assert_eq!(
        tip.verify_snapshot(&a, &history.pack, hash).err(),
        Some(Error::Exceeds(Bound::Pack))
    );
    assert!(tip
        .time_bounded()
        .verify_snapshot(&a, &history.pack, hash)
        .is_ok());
}

#[test]
fn a_snapshot_grows_to_its_own_limit_and_no_further() {
    let a = Alloc::UNLIMITED;
    let mut history = History::seed(&a);
    let (tip, incoming) = history.push(&a, 1, 1, false);
    let full = history.pack.len() + incoming.len() - 32;
    for cached in [true, false] {
        let _lower = Lower::caps(|caps| caps.snapshot = full - 1);
        assert_eq!(
            history.extend(&a, tip, &incoming, cached),
            Err(Error::Exceeds(Bound::Snapshot))
        );
    }
    let _lower = Lower::caps(|caps| caps.snapshot = full);
    history.advance(&a, tip, &incoming).unwrap();
    assert_eq!(history.pack.len(), full);
    // Reading what is stored needs no room for more.
    let hex = history.tip();
    let tip = Tip::from_ref(Format::Sha1, &hex, MAIN)
        .unwrap()
        .time_bounded();
    assert!(tip.reader(&a, &history.pack, None, hash).is_ok());
}
