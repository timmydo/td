//! The logical export's framing (DESIGN.md §17): a stream reads back
//! as written, its blobs are found by the index, and every damage the
//! chain, the counts, the SHA-256, the packing, the blob references and
//! the state digest catch is refused, without a panic.

use crate::checksum::sha256;
use crate::digest::{self, Canon, STATE_TAG};
use crate::export::{self, *};
use crate::types::{Type, Value};

/// The schema the fixture's frames are: what the server checks them
/// against (td-db-server's `logical`).
const SOURCE: &[u8] = b"store x version 3;
role r;
table a { id u64, name text(16)?, body blob?, primary key (id), }
table b { k bytes(4), primary key (k), }
";

const COLS_A: [(&str, Type, bool); 3] = [
    ("id", Type::U64, false),
    ("name", Type::Text(16), true),
    ("body", Type::Blob, true),
];
const COLS_B: [(&str, Type, bool); 1] = [("k", Type::Bytes(4), false)];

/// A table frame's body: `01 name columns:u16 {name type bound null}`.
fn table(name: &str, cols: &[(&str, Type, bool)]) -> Vec<u8> {
    let mut b = vec![1u8];
    b.extend_from_slice(&(name.len() as u16).to_be_bytes());
    b.extend_from_slice(name.as_bytes());
    b.extend_from_slice(&(cols.len() as u16).to_be_bytes());
    for (n, ty, nullable) in cols {
        b.extend_from_slice(&(n.len() as u16).to_be_bytes());
        b.extend_from_slice(n.as_bytes());
        let (code, bound) = digest::type_code(*ty);
        b.push(code);
        b.extend_from_slice(&bound.to_be_bytes());
        b.push(u8::from(*nullable));
    }
    b
}

/// A formats frame's body.
fn formats(format: u16, since: &[u16]) -> Vec<u8> {
    let mut b = format.to_be_bytes().to_vec();
    for s in since {
        b.extend_from_slice(&s.to_be_bytes());
    }
    b
}

/// A row's canonical bytes.
fn row(cols: &[(&str, Type, bool)], r: &[Value<'_>]) -> Vec<u8> {
    let mut b = vec![1u8];
    for ((_, ty, nullable), v) in cols.iter().zip(r) {
        digest::put_value(*ty, *nullable, *v, &mut |p| b.extend_from_slice(p)).unwrap();
    }
    b
}

/// Rows packed into frames as a writer packs them.
fn packed(rows: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut out = vec![Vec::new()];
    for r in rows {
        if out.last().unwrap().len() + r.len() > BODY_MAX {
            out.push(Vec::new());
        }
        out.last_mut().unwrap().extend_from_slice(r);
    }
    out.retain(|f| !f.is_empty());
    out
}

/// The frames of a stream in order, before the trailer: kind and body.
type Frames = Vec<(u8, Vec<u8>)>;

/// The rows of table `a`: at least `n`, row `i` naming blob `i` of
/// `ids` when there is one.
fn a_rows(ids: &[[u8; 32]], n: usize) -> Vec<Vec<u8>> {
    (0..n.max(ids.len()) as u64)
        .map(|i| {
            let name = if i % 3 == 0 {
                Value::Null
            } else {
                Value::Text("a name")
            };
            let body = ids.get(i as usize).map_or(Value::Null, Value::Blob);
            row(&COLS_A, &[Value::Uint(i), name, body])
        })
        .collect()
}

/// A stream's frames and its rows: two tables, a ledger row, `blobs`
/// each named by one row, the rows packed as `pack` packs them, and
/// the header's state digest computed over them.
fn frames_with(blobs: &[&[u8]], pack: impl Fn(&[Vec<u8>]) -> Vec<Vec<u8>>) -> (Frames, u64) {
    let mut ids: Vec<[u8; 32]> = blobs.iter().map(|b| sha256(b)).collect();
    ids.sort();
    let rows = a_rows(&ids, 300);
    let mut body: Frames = vec![(KIND_SOURCE, SOURCE.to_vec())];
    let mut ledger = 3u64.to_be_bytes().to_vec();
    ledger.extend_from_slice(&sha256(SOURCE));
    ledger.resize(8 + 102, 0);
    body.push((KIND_LEDGER, ledger));
    body.push((KIND_TABLE, table("a", &COLS_A)));
    body.push((KIND_FORMATS, formats(1, &[0, 0, 1])));
    for f in pack(&rows) {
        body.push((KIND_ROWS, f));
    }
    body.push((KIND_END, END.to_vec()));
    body.push((KIND_TABLE, table("b", &COLS_B)));
    body.push((KIND_FORMATS, formats(0, &[0])));
    body.push((KIND_END, END.to_vec()));
    body.push((KIND_END, END.to_vec()));
    let mut by_id: Vec<(&[u8; 32], &[u8])> = Vec::new();
    for b in blobs {
        let id = ids.iter().find(|i| **i == sha256(b)).unwrap();
        by_id.push((id, b));
    }
    by_id.sort();
    for (id, b) in &by_id {
        body.push((KIND_BLOB, blob_body(id, b.len() as u64, 1).to_vec()));
        for piece in b.chunks(DATA_MAX) {
            body.push((KIND_DATA, piece.to_vec()));
        }
    }
    body.push((KIND_END, END.to_vec()));
    let mut c = Canon::new(STATE_TAG);
    c.u64(3);
    c.bytes(&sha256(SOURCE));
    for (k, b) in &body {
        if matches!(*k, KIND_TABLE | KIND_ROWS | KIND_END | KIND_BLOB) {
            c.bytes(b);
        }
    }
    let header = Header {
        store_id: [7; 16],
        store_epoch: [8; 16],
        commit_seq: 41,
        now_ms: 1_234,
        version: 3,
        digest: sha256(SOURCE),
        state: c.finish(),
        source_len: SOURCE.len() as u32,
        ledger_rows: 1,
    };
    body.insert(0, (KIND_HEADER, header.encode().to_vec()));
    (body, rows.len() as u64)
}

fn frames(blobs: &[&[u8]]) -> (Frames, u64) {
    frames_with(blobs, packed)
}

/// Write `fs`, then the index, `per` entries a frame, and the trailer
/// as a writer does, the counts as given by `counts` from the true
/// ones.
fn write_with(fs: &Frames, rows: u64, per: usize, counts: impl FnOnce(&mut Counts)) -> Vec<u8> {
    let mut out = Vec::new();
    let mut sink = |b: &[u8]| {
        out.extend_from_slice(b);
        Ok(())
    };
    let mut w = Writer::new(&mut sink);
    let mut c = Counts::default();
    let mut entries = Vec::new();
    for (k, b) in fs {
        match *k {
            KIND_TABLE => c.tables += 1,
            KIND_BLOB => {
                let id: [u8; 32] = b[1..33].try_into().unwrap();
                entries.extend_from_slice(&index_entry(&id, w.offset()));
                c.blobs += 1;
                c.blob_bytes += u64::from_be_bytes(b[33..41].try_into().unwrap());
            }
            _ => {}
        }
        w.frame(*k, b).unwrap();
    }
    c.rows = rows;
    c.index_at = w.offset();
    for e in entries.chunks(per * ENTRY) {
        w.frame(KIND_INDEX, e).unwrap();
    }
    counts(&mut c);
    w.trailer(&c).unwrap();
    out
}

fn write(fs: &(Frames, u64), counts: impl FnOnce(&mut Counts)) -> Vec<u8> {
    write_with(&fs.0, fs.1, INDEX_ENTRIES, counts)
}

fn stream(blobs: &[&[u8]]) -> Vec<u8> {
    write(&frames(blobs), |_| {})
}

fn read_all(b: &[u8]) -> Result<Summary, ExportError> {
    let mut buf = vec![0u8; BODY_MAX];
    export::read(b, &mut buf, &mut |_| Ok(()))
}

fn big() -> Vec<u8> {
    (0..(DATA_MAX + 1000))
        .map(|i| (i * 7 % 251) as u8)
        .collect()
}

#[test]
fn a_stream_reads_back_as_written() {
    let large = big();
    let blobs: [&[u8]; 3] = [b"one", &large, b""];
    let b = stream(&blobs);
    let mut tables = Vec::new();
    let mut nrows = 0u64;
    let mut ledger = Vec::new();
    let mut source = Vec::new();
    let mut formats = Vec::new();
    let mut got: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut buf = vec![0u8; BODY_MAX];
    let s = export::read(&b[..], &mut buf, &mut |i| {
        match i {
            Item::Source(p) => source.extend_from_slice(p),
            Item::Ledger(k, v) => ledger.push((k.to_vec(), v.len())),
            Item::Table(t) => tables.push((t.name.to_string(), t.columns().len())),
            Item::Formats(f) => formats.push((
                f.format,
                (0..f.len())
                    .map(|i| f.since(i).unwrap())
                    .collect::<Vec<_>>(),
            )),
            Item::Row(v) => {
                if tables.len() == 1 {
                    assert_eq!(v[0], Value::Uint(nrows));
                }
                nrows += 1;
            }
            Item::Blob { id, .. } => got.push((id.to_vec(), Vec::new())),
            Item::Data(d) => got.last_mut().unwrap().1.extend_from_slice(d),
            Item::Header(_) | Item::TableEnd => {}
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(source, SOURCE);
    assert_eq!(ledger, vec![(3u64.to_be_bytes().to_vec(), 102)]);
    assert_eq!(tables, vec![("a".to_string(), 3), ("b".to_string(), 1)]);
    assert_eq!(formats, vec![(1, vec![0, 0, 1]), (0, vec![0])]);
    assert_eq!(nrows, 300);
    assert_eq!(s.counts.blobs, 3);
    assert_eq!(s.counts.blob_bytes, large.len() as u64 + 3);
    assert_eq!(s.bytes, b.len() as u64);
    assert_eq!(s.header.commit_seq, 41);
    for (id, bytes) in &got {
        assert_eq!(&sha256(bytes)[..], &id[..]);
    }
    // The trailer's SHA-256 is of every byte before its frame.
    let trailer_at = b.len() - (HEAD + TRAILER_LEN + LINK);
    assert_eq!(s.sha256, sha256(&b[..trailer_at]));
}

/// The blobs `0..n`, each its index's bytes.
fn many(n: u32) -> Vec<Vec<u8>> {
    (0..n).map(|i| i.to_le_bytes().to_vec()).collect()
}

#[test]
fn blobs_are_found_by_the_index() {
    let large = big();
    let many = many(INDEX_ENTRIES as u32 + 5);
    let mut blobs: Vec<&[u8]> = many.iter().map(|v| &v[..]).collect();
    blobs.push(&large);
    let b = stream(&blobs);
    let dir = td_fs::TempDir::new("td-db-export").unwrap();
    let path = dir.path().join("e");
    std::fs::write(&path, &b).unwrap();
    let f = std::fs::File::open(&path).unwrap();
    let s = read_all(&b).unwrap();
    assert_eq!(s.counts.blobs, blobs.len() as u64);
    let mut buf = vec![0u8; BODY_MAX];
    for want in [&large[..], &many[0], &many[4096], &many[4100]] {
        let id = sha256(want);
        let at = find_blob(&f, &s, &id).unwrap().unwrap();
        let mut bytes = Vec::new();
        let mut head = None;
        let (got, n) = read_blob(&f, at, &mut buf, &mut |p| {
            match p {
                Piece::Head { id, length } => head = Some((*id, length)),
                Piece::Data(d) => bytes.extend_from_slice(d),
            }
            Ok(())
        })
        .unwrap();
        assert_eq!((got, n), (id, want.len() as u64));
        assert_eq!(head, Some((id, want.len() as u64)));
        assert_eq!(bytes, want);
    }
    assert_eq!(find_blob(&f, &s, &sha256(b"absent")).unwrap(), None);
    // An index of 4,097 entries in one frame is refused: a lookup
    // places entries 4,096 a frame.
    let fs = frames(&blobs[..INDEX_ENTRIES + 1]);
    read_all(&write_with(&fs.0, fs.1, INDEX_ENTRIES, |_| {})).unwrap();
    assert_eq!(
        refused(&write_with(&fs.0, fs.1, INDEX_ENTRIES + 1, |_| {})),
        ExportError::Malformed("an index frame of another shape")
    );
}

/// `fs`'s stream, written through the [`Encoder`] instead of frame by
/// frame: rows a row at a time, blob data in `split`-byte pieces, or
/// through `piece` when `split` is 0.
fn encoded(fs: &(Frames, u64), split: usize) -> Result<Vec<u8>, crate::error::Error> {
    encoded_with(fs, split, |_| {})
}

/// [`encoded`], the index fed the blobs as `index` leaves them.
fn encoded_with(
    fs: &(Frames, u64),
    split: usize,
    index: impl FnOnce(&mut Vec<([u8; 32], u64)>),
) -> Result<Vec<u8>, crate::error::Error> {
    let mut out = Vec::new();
    let mut sink = |b: &[u8]| {
        out.extend_from_slice(b);
        Ok(())
    };
    let header = &fs.0[0].1;
    let h = Header {
        store_id: header[12..28].try_into().unwrap(),
        store_epoch: header[28..44].try_into().unwrap(),
        commit_seq: u64::from_le_bytes(header[44..52].try_into().unwrap()),
        now_ms: i64::from_le_bytes(header[52..60].try_into().unwrap()),
        version: u64::from_le_bytes(header[60..68].try_into().unwrap()),
        digest: header[68..100].try_into().unwrap(),
        state: header[100..132].try_into().unwrap(),
        source_len: u32::from_le_bytes(header[132..136].try_into().unwrap()),
        ledger_rows: u32::from_le_bytes(header[136..140].try_into().unwrap()),
    };
    let mut scratch = vec![0u8; BODY_MAX];
    let mut e = Encoder::new(&mut sink, &mut scratch, &h, SOURCE)?;
    let mut cols: &[(&str, Type, bool)] = &[];
    let mut last: &[u8] = &[];
    let mut blobs: Vec<([u8; 32], u64)> = Vec::new();
    let mut ends = 0;
    for (k, b) in &fs.0[1..] {
        match *k {
            KIND_SOURCE => {}
            KIND_LEDGER => e.ledger(&b[..8], &b[8..])?,
            KIND_TABLE => {
                cols = if b[3] == b'a' { &COLS_A } else { &COLS_B };
                last = b;
            }
            KIND_FORMATS => {
                let f = Formats::parse(b, cols.len()).unwrap();
                e.table(last, f.format, (0..f.len()).map(|i| f.since(i).unwrap()))?;
            }
            KIND_ROWS => {
                // Split the frame back into its rows.
                let mut at = 0;
                while at < b.len() {
                    let start = at;
                    at += 1;
                    for (_, ty, nullable) in cols {
                        at += digest::decode_value(*ty, *nullable, &b[at..]).unwrap().1;
                    }
                    e.row(&b[start..at])?;
                }
            }
            KIND_END => {
                match ends {
                    0 | 1 => e.table_end()?,
                    2 => e.tables_end()?,
                    _ => e.blobs_end()?,
                }
                ends += 1;
            }
            KIND_BLOB => {
                let id: [u8; 32] = b[1..33].try_into().unwrap();
                let length = u64::from_be_bytes(b[33..41].try_into().unwrap());
                e.blob(
                    &id,
                    length,
                    u64::from_be_bytes(b[41..49].try_into().unwrap()),
                )?;
                blobs.push((id, length));
            }
            KIND_DATA if split == 0 => {
                e.piece()?.copy_from_slice(b);
                e.commit()?;
            }
            KIND_DATA => {
                for p in b.chunks(split) {
                    e.data(p)?;
                }
            }
            _ => return Err(crate::error::Error::Invalid("a frame of another kind")),
        }
    }
    index(&mut blobs);
    for (id, length) in &blobs {
        e.index(id, *length)?;
    }
    let made = e.finish()?;
    assert_eq!(made.bytes, out.len() as u64);
    Ok(out)
}

#[test]
fn the_encoder_writes_the_stream_a_writer_frames() {
    let large = big();
    let blobs: [&[u8]; 3] = [b"one", &large, b""];
    let fs = frames(&blobs);
    let want = write(&fs, |_| {});
    for split in [0, 1, 4096, 65_537, DATA_MAX] {
        assert_eq!(encoded(&fs, split).unwrap(), want, "split {split}");
    }
    // A header naming another state is refused before the index.
    let mut other = fs.clone();
    other.0[0].1[100] ^= 1;
    assert_eq!(
        encoded(&other, 0).unwrap_err(),
        crate::error::Error::Invalid(STATE_MISMATCH)
    );
    // Frames out of their place are refused, as are data past a blob.
    let mut sink = |_: &[u8]| Ok(());
    let mut scratch = vec![0u8; BODY_MAX];
    let h = Header {
        store_id: [0; 16],
        store_epoch: [0; 16],
        commit_seq: 0,
        now_ms: 0,
        version: 0,
        digest: [0; 32],
        state: [0; 32],
        source_len: 0,
        ledger_rows: 0,
    };
    let mut e = Encoder::new(&mut sink, &mut scratch, &h, b"").unwrap();
    assert!(e.row(b"\x01").is_err());
    e.tables_end().unwrap();
    assert!(e.table(b"", 0, []).is_err());
    e.blob(&[1; 32], 2, 1).unwrap();
    assert!(e.data(b"abc").is_err());
    assert!(e.blobs_end().is_err());
    assert!(Encoder::new(&mut |_| Ok(()), &mut [0u8; 16], &h, b"").is_err());
}

/// Rows past one frame and blobs past one index frame: the encoder
/// packs and places them as a writer does, and the stream reads back.
#[test]
fn the_encoder_packs_many_rows_and_indexes_many_blobs() {
    let many = many(6000);
    let blobs: Vec<&[u8]> = many.iter().map(|v| &v[..]).collect();
    let fs = frames(&blobs);
    assert!(fs.0.iter().filter(|(k, _)| *k == KIND_ROWS).count() >= 2);
    let want = write(&fs, |_| {});
    let got = encoded(&fs, 3).unwrap();
    assert_eq!(got, want);
    let s = read_all(&got).unwrap();
    assert_eq!((s.counts.blobs, s.counts.rows), (6000, 6000));
    // No blob: the index begins where the trailer lies.
    let none = frames(&[]);
    let got = encoded(&none, 0).unwrap();
    assert_eq!(got, write(&none, |_| {}));
    let s = read_all(&got).unwrap();
    assert_eq!(
        s.counts.index_at,
        got.len() as u64 - (HEAD + TRAILER_LEN + LINK) as u64
    );
}

type Fed<'a> = &'a mut dyn FnMut(&mut Encoder<'_, '_>) -> Result<(), crate::error::Error>;

/// What an encoder over header `h` and `source` makes of the calls `f`
/// makes: the first refusal.
fn fed(h: &Header, source: &[u8], f: Fed<'_>) -> Result<(), crate::error::Error> {
    let mut sink = |_: &[u8]| Ok(());
    let mut scratch = vec![0u8; BODY_MAX];
    let mut e = Encoder::new(&mut sink, &mut scratch, h, source)?;
    f(&mut e)
}

fn schema_header(ledger_rows: u32) -> Header {
    Header {
        store_id: [1; 16],
        store_epoch: [2; 16],
        commit_seq: 0,
        now_ms: 0,
        version: 3,
        digest: sha256(SOURCE),
        state: [0; 32],
        source_len: SOURCE.len() as u32,
        ledger_rows,
    }
}

/// Past the header and its one ledger row, at table `a`'s rows.
fn at_rows(e: &mut Encoder<'_, '_>) -> Result<(), crate::error::Error> {
    e.ledger(&3u64.to_be_bytes(), &[0; 102])?;
    e.table(&table("a", &COLS_A), 1, [0, 0, 1])
}

/// Past table `a`, with no row, at the blobs.
fn at_blobs(e: &mut Encoder<'_, '_>) -> Result<(), crate::error::Error> {
    at_rows(e)?;
    e.table_end()?;
    e.tables_end()
}

/// The bytes an encoder over `h` and `source` writes before `f`'s
/// calls end, and how they end.
fn written(h: &Header, source: &[u8], f: Fed<'_>) -> (usize, Result<(), crate::error::Error>) {
    let mut n = 0usize;
    let mut sink = |b: &[u8]| {
        n += b.len();
        Ok(())
    };
    let mut scratch = vec![0u8; BODY_MAX];
    let r = match Encoder::new(&mut sink, &mut scratch, h, source) {
        Ok(mut e) => f(&mut e),
        Err(e) => Err(e),
    };
    (n, r)
}

/// A refusal writes nothing of the call refused: a table whose formats
/// do not fit is refused before its table frame, and a state other
/// than the header's before the blobs' end frame, so a sink's own
/// refusal of that frame is not mistaken for it.
#[test]
fn the_encoder_refuses_before_it_writes() {
    let h = schema_header(1);
    let frame = |len: usize| HEAD + len + LINK;
    let (n, r) = written(&h, SOURCE, &mut |e| {
        e.ledger(&3u64.to_be_bytes(), &[0; 102])?;
        e.table(&table("a", &COLS_A), 1, [0, 0])
    });
    assert!(r.is_err());
    assert_eq!(n, frame(HEADER_LEN) + frame(SOURCE.len()) + frame(8 + 102));
    let empty = Header {
        version: 0,
        digest: [0; 32],
        source_len: 0,
        ledger_rows: 0,
        state: [9; 32],
        ..h
    };
    let (n, r) = written(&empty, b"", &mut |e| {
        e.tables_end()?;
        e.blobs_end()
    });
    assert_eq!(r, Err(crate::error::Error::Invalid(STATE_MISMATCH)));
    assert_eq!(n, frame(HEADER_LEN) + frame(1));
    // The sink's refusal of the blobs' end frame is its own.
    let mut bytes = 0;
    let mut sink = |b: &[u8]| {
        bytes += b.len();
        if bytes > frame(HEADER_LEN) + frame(1) {
            Err(crate::error::Error::Invalid("the sink"))
        } else {
            Ok(())
        }
    };
    let mut scratch = vec![0u8; BODY_MAX];
    let mut c = Canon::new(STATE_TAG);
    c.u64(0);
    c.bytes(&[0; 32]);
    c.bytes(END);
    c.bytes(END);
    let right = Header {
        state: c.finish(),
        ..empty
    };
    let mut e = Encoder::new(&mut sink, &mut scratch, &right, b"").unwrap();
    e.tables_end().unwrap();
    assert_eq!(e.blobs_end(), Err(crate::error::Error::Invalid("the sink")));
}

/// Every input the reader refuses the encoder refuses, before it
/// writes it, at the first call that can tell.
#[test]
fn the_encoder_refuses_what_the_reader_refuses() {
    use crate::error::Error::Invalid;
    let h = schema_header(1);
    let no = |m: &'static str| Err(Invalid(m));
    let nov = |m: &'static str| -> Result<Vec<u8>, _> { Err(Invalid(m)) };
    let none = &mut |_: &mut Encoder<'_, '_>| Ok(());
    // The header and its source.
    let mut other = h;
    other.digest[0] ^= 1;
    assert_eq!(
        fed(&other, SOURCE, none),
        no("a source other than the header's digest")
    );
    assert_eq!(
        fed(&h, b"store x", none),
        no("a header whose source is not the one given")
    );
    let mut bare = h;
    bare.version = 0;
    assert_eq!(
        fed(&bare, SOURCE, none),
        no("a header whose schema is not one")
    );
    let big_source = vec![b' '; SOURCE_MAX + 1];
    let mut huge = h;
    huge.source_len = big_source.len() as u32;
    assert_eq!(
        fed(&huge, &big_source, none),
        no("a schema source past 1 MiB")
    );
    // The ledger: the header's count, keys a version, ascending.
    assert_eq!(
        fed(&h, SOURCE, &mut |e| e.table(
            &table("a", &COLS_A),
            1,
            [0, 0, 1]
        )),
        no("an export's frame out of its place")
    );
    assert_eq!(
        fed(&schema_header(0), SOURCE, &mut |e| e
            .ledger(&3u64.to_be_bytes(), &[])),
        no("an export's frame out of its place")
    );
    assert_eq!(
        fed(&h, SOURCE, &mut |e| e.ledger(&[3; 4], &[])),
        no("a ledger key other than a version")
    );
    assert_eq!(
        fed(&schema_header(2), SOURCE, &mut |e| {
            e.ledger(&3u64.to_be_bytes(), &[])?;
            e.ledger(&3u64.to_be_bytes(), &[])
        }),
        no("ledger rows out of order")
    );
    // Tables: frames that decode, formats of their columns, names in
    // order, none in a store without a schema.
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            e.ledger(&3u64.to_be_bytes(), &[])?;
            e.table(b"\x01", 1, [])
        }),
        no("a table frame that does not decode")
    );
    for (format, since) in [(1, vec![0, 0]), (1, vec![0, 2, 0]), (1, vec![1, 0, 1])] {
        assert_eq!(
            fed(&h, SOURCE, &mut |e| {
                e.ledger(&3u64.to_be_bytes(), &[])?;
                e.table(&table("a", &COLS_A), format, since.iter().copied())
            }),
            no("a formats frame of another shape"),
            "{since:?}"
        );
    }
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            e.ledger(&3u64.to_be_bytes(), &[])?;
            e.table(&table("b", &COLS_B), 0, [0])?;
            e.table_end()?;
            e.table(&table("a", &COLS_A), 1, [0, 0, 1])
        }),
        no("tables out of name order")
    );
    let empty = Header {
        version: 0,
        digest: [0; 32],
        source_len: 0,
        ledger_rows: 0,
        ..h
    };
    assert_eq!(
        fed(&empty, b"", &mut |e| e.table(
            &table("a", &COLS_A),
            1,
            [0, 0, 1]
        )),
        no("a table of a store without a schema")
    );
    // Rows: whole, marked, decoding as the table's columns.
    let good = row(&COLS_A, &[Value::Uint(1), Value::Null, Value::Null]);
    for (bad, why) in [
        (vec![], "a row without its marker"),
        (
            [&[2u8][..], &good[1..]].concat(),
            "a row without its marker",
        ),
        (
            good[..good.len() - 1].to_vec(),
            "a row's value that does not decode",
        ),
        (
            [&good[..], &[0]].concat(),
            "a row with bytes past its values",
        ),
    ] {
        assert_eq!(
            fed(&h, SOURCE, &mut |e| {
                at_rows(e)?;
                e.row(&bad)
            }),
            no(why),
            "{bad:?}"
        );
    }
    // Blobs: ids ascending, named, their bytes their id's in the
    // canonical split.
    let one = sha256(b"one");
    let two = sha256(b"two");
    let (lo, hi, hi_bytes) = if one < two {
        (one, two, b"two")
    } else {
        (two, one, b"one")
    };
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            at_blobs(e)?;
            e.blob(&sha256(b""), 0, 1)?;
            e.blob(&sha256(b""), 0, 1)
        }),
        no("blobs out of id order")
    );
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            at_blobs(e)?;
            e.blob(&hi, 3, 1)?;
            e.data(hi_bytes)?;
            e.blob(&lo, 3, 1)
        }),
        no("blobs out of id order")
    );
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            at_blobs(e)?;
            e.blob(&one, 3, 0)
        }),
        no("a blob no row names")
    );
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            at_blobs(e)?;
            e.blob(&one, 0, 1)
        }),
        no("a blob whose bytes are not its id's")
    );
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            at_blobs(e)?;
            e.blob(&one, 3, 1)?;
            e.data(b"owe")
        }),
        no("a blob whose bytes are not its id's")
    );
    // A short frame mid-blob, through either path.
    let long = sha256(&vec![5u8; DATA_MAX + 1]);
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            at_blobs(e)?;
            e.blob(&long, DATA_MAX as u64 + 1, 1)?;
            e.data(&[5; 10])?;
            e.commit()
        }),
        no("a commit of no piece")
    );
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            at_blobs(e)?;
            e.blob(&long, DATA_MAX as u64 + 1, 1)?;
            e.data(&[5; 10])?;
            e.piece().map(|_| ())
        }),
        no("a piece after part of one")
    );
    assert_eq!(
        fed(&h, SOURCE, &mut |e| {
            at_blobs(e)?;
            e.blob(&long, DATA_MAX as u64 + 1, 1)?;
            e.piece()?;
            e.data(&[5; 10])
        }),
        no("data into a lent piece")
    );
    // The heads count a blob otherwise than the rows name it.
    let mut fs = frames(&[b"one"]);
    for (k, b) in fs.0.iter_mut() {
        if *k == KIND_BLOB {
            b[48] = 2;
        }
    }
    assert_eq!(encoded(&fs, 0), nov("blob references other than the rows'"));
    // A blob's bytes changed: not its id's.
    let mut fs = frames(&[b"one"]);
    for (k, b) in fs.0.iter_mut() {
        if *k == KIND_DATA {
            b[0] ^= 1;
        }
    }
    assert_eq!(encoded(&fs, 1), nov("a blob whose bytes are not its id's"));
    assert_eq!(encoded(&fs, 0), nov("a blob whose bytes are not its id's"));
    // The index: each blob, in order, its length its own.
    let large = big();
    let fs = frames(&[b"one", &large, b""]);
    assert_eq!(
        encoded_with(&fs, 0, |b| b.swap(0, 1)),
        nov("an index other than the blobs'")
    );
    assert_eq!(
        encoded_with(&fs, 0, |b| b[0].1 += 1),
        nov("an index other than the blobs'")
    );
    // The last blob's length places only the blobs' end.
    assert_eq!(
        encoded_with(&fs, 0, |b| {
            if let Some(last) = b.last_mut() {
                last.1 += 1;
            }
        }),
        nov("an index other than the blobs'")
    );
    let one = frames(&[b"one"]);
    assert_eq!(
        encoded_with(&one, 0, |b| b[0].1 = DATA_MAX as u64 + 1),
        nov("an index other than the blobs'")
    );
    assert_eq!(
        encoded_with(&fs, 0, |b| {
            b.pop();
        }),
        nov("an index short of the blobs")
    );
    assert_eq!(
        encoded_with(&fs, 0, |b| b.push(b[0])),
        nov("an index past the blobs")
    );
    // The fixture itself, every way, reads back.
    for split in [0, 1, DATA_MAX] {
        read_all(&encoded(&fs, split).unwrap()).unwrap();
    }
}

/// The refusal of `b`; one accepted fails, showing its summary.
fn refused(b: &[u8]) -> ExportError {
    read_all(b).unwrap_err()
}

/// `fs`, the header's state digest recomputed over its frames.
fn rehashed(mut fs: (Frames, u64)) -> (Frames, u64) {
    let mut c = Canon::new(STATE_TAG);
    let h = &fs.0[0].1;
    c.u64(u64::from_le_bytes(h[60..68].try_into().unwrap()));
    c.bytes(&h[68..100]);
    for (k, b) in &fs.0 {
        if matches!(*k, KIND_TABLE | KIND_ROWS | KIND_END | KIND_BLOB) {
            c.bytes(b);
        }
    }
    let d = c.finish();
    fs.0[0].1[100..132].copy_from_slice(&d);
    fs
}

#[test]
fn each_damage_is_refused() {
    let blobs: [&[u8]; 2] = [b"one", b"two"];
    let fs = frames(&blobs);
    let good = write(&fs, |_| {});
    read_all(&good).unwrap();
    // Every byte flipped.
    for i in 0..good.len() {
        let mut b = good.clone();
        b[i] ^= 0x40;
        refused(&b);
    }
    // Every prefix: a truncated trailer and every frame cut short.
    for n in 0..good.len() {
        refused(&good[..n]);
    }
    // A byte after the trailer.
    let mut b = good.clone();
    b.push(0);
    assert_eq!(refused(&b), ExportError::Trailing);
    // A frame dropped, or two reordered, the chain and state digest
    // rewritten for them: the order, counts, SHA-256, packing or
    // references still refuse them.
    for i in 1..fs.0.len() {
        let mut d = fs.clone();
        d.0.remove(i);
        refused(&write(&rehashed(d), |_| {}));
        if i + 1 < fs.0.len() && fs.0[i] != fs.0[i + 1] {
            let mut r = fs.clone();
            r.0.swap(i, i + 1);
            refused(&write(&rehashed(r), |_| {}));
        }
    }
    // The same frames chained but the chain's frame dropped as bytes.
    let at = HEAD + HEADER_LEN + LINK;
    let len = HEAD + SOURCE.len() + LINK;
    let mut cut = good[..at].to_vec();
    cut.extend_from_slice(&good[at + len..]);
    assert!(matches!(refused(&cut), ExportError::Chain(1)));
    // Counts other than the stream's.
    refused(&write(&fs, |c| c.rows += 1));
    refused(&write(&fs, |c| c.tables -= 1));
    refused(&write(&fs, |c| c.blob_bytes += 1));
    refused(&write(&fs, |c| c.index_at += 1));
    // A header whose state digest is not the content's.
    let mut h = fs.clone();
    h.0[0].1[100] ^= 1;
    assert_eq!(
        refused(&write(&h, |_| {})),
        ExportError::Malformed("a state digest other than the header's")
    );
    // A header whose schema digest is not the source's.
    let mut h = fs.clone();
    h.0[0].1[68] ^= 1;
    refused(&write(&h, |_| {}));
    // A row whose value does not decode by its column.
    let mut r = fs.clone();
    let rows_at = r.0.iter().position(|(k, _)| *k == KIND_ROWS).unwrap();
    r.0[rows_at].1.truncate(5);
    refused(&write(&r, |_| {}));
    // A blob whose bytes are not its id's.
    let mut x = fs.clone();
    let data_at = x.0.iter().position(|(k, _)| *k == KIND_DATA).unwrap();
    x.0[data_at].1[0] ^= 1;
    assert_eq!(
        refused(&write(&x, |_| {})),
        ExportError::Malformed("a blob whose bytes are not its id's")
    );
}

#[test]
fn what_a_writer_never_writes_is_refused() {
    let blobs: [&[u8]; 2] = [b"one", b"two"];
    // Rows in two frames that fit in one.
    let split = rehashed(frames_with(&blobs, |rows| {
        let at = rows.len() / 2;
        vec![rows[..at].concat(), rows[at..].concat()]
    }));
    assert_eq!(
        refused(&write(&split, |_| {})),
        ExportError::Malformed("rows not packed as a writer packs them")
    );
    // A blob head counting a reference no row makes, or none.
    for refs in [0u64, 2] {
        let mut x = frames(&blobs);
        let at = x.0.iter().position(|(k, _)| *k == KIND_BLOB).unwrap();
        x.0[at].1[41..49].copy_from_slice(&refs.to_be_bytes());
        let x = rehashed(x);
        refused(&write(&x, |_| {}));
    }
    // A row naming a blob the export lacks.
    let mut x = frames(&blobs);
    let at = x.0.iter().position(|(k, _)| *k == KIND_BLOB).unwrap();
    let blob_frames = x.0[at..].iter().take_while(|(k, _)| *k != KIND_END).count();
    x.0.drain(at..at + 2.min(blob_frames));
    assert_eq!(
        refused(&write(&rehashed(x), |_| {})),
        ExportError::Malformed("blob references other than the rows'")
    );
    // A formats frame of a column's format past its table's, or of
    // another column count.
    for bad in [
        formats(0, &[0, 0, 1]),
        formats(1, &[0, 1]),
        formats(1, &[1, 0, 1]),
    ] {
        let mut x = frames(&blobs);
        let at = x.0.iter().position(|(k, _)| *k == KIND_FORMATS).unwrap();
        x.0[at].1 = bad;
        assert_eq!(
            refused(&write(&x, |_| {})),
            ExportError::Malformed("a formats frame of another shape")
        );
    }
    // A source in pieces short of a whole body but the last.
    let mut x = frames(&blobs);
    let at = x.0.iter().position(|(k, _)| *k == KIND_SOURCE).unwrap();
    let rest = x.0[at].1.split_off(10);
    x.0.insert(at + 1, (KIND_SOURCE, rest));
    assert_eq!(
        refused(&write(&x, |_| {})),
        ExportError::Malformed("a source of another split")
    );
    // A column's format asked for past any: none, not a wrapped index.
    let fm = formats(1, &[0, 0, 1]);
    let f = Formats::parse(&fm, 3).unwrap();
    assert_eq!(f.since(2), Some(1));
    assert_eq!(f.since(usize::MAX / 2), None);
    assert_eq!(f.since(usize::MAX), None);
    // A source past 1 MiB.
    let mut x = frames(&blobs);
    let long = SOURCE_MAX as u32 + 1;
    x.0[0].1[132..136].copy_from_slice(&long.to_le_bytes());
    assert_eq!(
        refused(&write(&x, |_| {})),
        ExportError::Malformed("a schema source past 1 MiB")
    );
    // A table in a store without a schema.
    let mut x = frames(&[]);
    x.0.retain(|(k, _)| !matches!(*k, KIND_SOURCE | KIND_LEDGER));
    let h = &mut x.0[0].1;
    h[60..68].copy_from_slice(&0u64.to_le_bytes());
    h[68..100].copy_from_slice(&[0; 32]);
    h[132..140].copy_from_slice(&[0; 8]);
    assert_eq!(
        refused(&write(&rehashed(x), |_| {})),
        ExportError::Malformed("a table of a store without a schema")
    );
}

#[test]
fn seeded_mutations_never_panic() {
    let blobs: [&[u8]; 2] = [b"one", b"two"];
    let good = stream(&blobs);
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..2_000 {
        let mut b = good.clone();
        for _ in 0..1 + next() % 4 {
            let i = (next() as usize) % b.len();
            match next() % 3 {
                0 => b[i] = next() as u8,
                1 => {
                    b.remove(i);
                }
                _ => b.insert(i, next() as u8),
            }
        }
        if b != good {
            let _ = read_all(&b);
        }
    }
}

#[test]
fn a_lookup_past_the_last_frame_number_is_refused() {
    use td_primitives::sha::{Digest, Sha256};
    // A blob frame numbered u64::MAX: its data's number would wrap.
    let body = blob_body(&sha256(b"x"), 1, 1);
    let mut head = [0u8; HEAD];
    head[0] = KIND_BLOB;
    head[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
    head[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    let prev = [0u8; LINK];
    let mut h = Sha256::new();
    h.update(&prev);
    h.update(&head);
    h.update(&body);
    let mut b = prev.to_vec();
    b.extend_from_slice(&head);
    b.extend_from_slice(&body);
    b.extend_from_slice(&crate::backup::link_of(h));
    let dir = td_fs::TempDir::new("td-db-export").unwrap();
    let path = dir.path().join("e");
    std::fs::write(&path, &b).unwrap();
    let f = std::fs::File::open(&path).unwrap();
    let mut buf = vec![0u8; BODY_MAX];
    let e = read_blob(&f, LINK as u64, &mut buf, &mut |_| Ok(())).unwrap_err();
    assert_eq!(e, ExportError::Malformed("a frame index past its range"));
}
