//! Reconstructed-byte budgets over a growing history.
use crate::pack::*;
use td_alloc::Alloc;

// Each file body; every later file is a delta of the seed's.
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
    let tip = Tip::from_ref(Format::Sha1, &hex, MAIN).unwrap();
    let a = Alloc::UNLIMITED;
    let rows = tip.verify_pack(&a, pack, hash).unwrap();
    rows.iter().map(|row| row.size as u64).sum()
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

    // One commit adding files `first..first + count`.
    fn push(&self, a: &Alloc, first: u8, count: u8) -> (Id, Vec<u8>) {
        let mut files = Vec::new();
        let mut pack = Vec::new();
        let mut writer = Writer::new(a, &mut pack, MAX_PACK).unwrap();
        for n in first..first + count {
            files.push((n, object_id(Kind::Blob, &file(n))));
            writer.delta(self.seed, &program(n)).unwrap();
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

    fn advance(&mut self, a: &Alloc, new: Id, incoming: &[u8]) -> Result<(), Error> {
        let hex = new.to_string();
        let tip = Tip::from_ref(Format::Sha1, &hex, MAIN).unwrap();
        let cache = self.cache(a);
        let (pack, index) = tip.extend_snapshot(a, self.tip, incoming, hash, |_| {
            Ok::<_, Error>((self.pack.clone(), Some(cache)))
        })?;
        (self.pack, self.index, self.tip) = (pack, index, new);
        Ok(())
    }
}

#[test]
fn a_snapshot_charged_past_eight_gib_still_advances_and_reads() {
    let a = Alloc::UNLIMITED;
    let mut history = History::seed(&a);
    let seed = bodies(&history.pack, history.tip);
    // Main as it stands once its bodies have cost 8 GiB to verify.
    let left = MAX_RECONSTRUCTED.saturating_sub(8 << 30);
    history.index.limits.remaining = left;
    let (tip, incoming) = history.push(&a, 1, 1);
    history.advance(&a, tip, &incoming).unwrap();
    // The advance extended the cached budget by exactly its new bodies.
    let added = bodies(&history.pack, history.tip) - seed;
    assert_eq!(history.index.limits.remaining, left - added);
    let hex = tip.to_string();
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
    let (_, body) = reader.read_path(RepoPath::new(b"f001").unwrap()).unwrap();
    assert_eq!(body, file(1));
    // A version 2 index recorded its budget against 8 GiB and is not
    // reused: the next advance rebuilds it.
    let mut old = history.cache(&a);
    *old.bytes.get_mut(7).unwrap() = 2;
    assert!(!old.matches_binding());
    assert!(tip
        .indexed_reader(&a, prefix, size, &old, &read, hash)
        .unwrap()
        .is_none());
}
