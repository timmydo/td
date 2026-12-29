//! The catalog and the schema ledger (DESIGN.md §12, §15): what a
//! store records of its active schema, and the program that changes
//! it.
//!
//! The catalog tree ([`CATALOG`]) holds a head, the active schema's
//! source in chunks, and a map in chunks: each table's tree and row
//! format, the format that added each column, each index's first tree
//! and how many it owns, and the persistent id of each role and
//! statement, all by declaration index. The ledger tree
//! ([`SCHEMA_LEDGER`]) holds a row per applied version. Plans are not
//! stored: the server parses and plans the stored source again at open,
//! under the schema's child budget, so the source is the one truth.
//!
//! [`Catalog::read`] loads a stored catalog, the source into the
//! caller's buffer; [`Catalog::bind`] checks it against the schema the
//! caller parsed from that source and decodes its column defaults.
//! [`Prepared::first`] makes a new store's catalog and
//! [`Prepared::next`] a migration's, classifying the new source
//! against the old ([`td_db_client::schema::migrate`]); an
//! [`Activation`] is the one transaction that makes either the store's.
//! Everything owned is charged to the caller's [`Budget`].

use crate::exec::value::{Loc, Src, V};
use crate::exec::{KIND_INDEX, KIND_TABLE, KIND_TRIGRAM, TRIGRAM_TREES};
use td_alloc::{Budget, BudgetVec};
use td_db::btree::{Direction, Start};
use td_db::db::Snapshot;
use td_db::engine::{Abort, CATALOG, FIRST_USER_TREE, SCHEMA_LEDGER};
use td_db::error::Error;
use td_db::io::{Clock, Storage};
use td_db::key::KEY_MAX;
use td_db::txn::{Program, Stop, Tx, Write};
use td_db::types::{Type, Value};
use td_db_client::schema::migrate::{self, Changes, Map, Refused, NEW};
use td_db_client::schema::{ExprKind, Index, IndexKind, Schema};
use td_primitives::sha::{Digest, Sha256};

/// The catalog format this server reads and writes; a store holding
/// another is refused.
pub const FORMAT: u16 = 1;
/// The admin's role id: activations' receipts are filed under it. A
/// declared role never takes it.
pub const ADMIN_ROLE: u16 = u16::MAX;
/// `tree_new`'s kinds of the catalog and ledger trees.
pub const KIND_CATALOG: u8 = 4;
pub const KIND_LEDGER: u8 = 5;
/// Bytes of a source or map chunk but the last: a row of key and value
/// within 4,000 bytes.
pub const CHUNK: usize = 3_968;
/// The longest map: 256 tables, 16,384 columns, 4,096 indexes, 16
/// roles and 2,048 statements.
pub const MAP_MAX: usize = MAP_HEAD + 256 * 6 + 16_384 * 2 + 4_096 * 5 + 16 * 2 + 2_048 * 4;
const MAP_HEAD: usize = 9;
/// Keys: the head, and a chunk of the source or of the map.
const HEAD: [u8; 1] = [0];
const SOURCE: u8 = 1;
const MAP: u8 = 2;
/// The head, little endian:
///
/// ```text
/// 0   2   format
/// 2   8   version
/// 10  32  digest          SHA-256 of the source
/// 42  4   source length
/// 46  4   map length
/// 50  2   next role id
/// 52  4   next statement id
/// 56  4   next tree id
/// 60  32  pending         a pending migration's source SHA-256, or 0
/// 92  2   program         its program's commands committed
/// ```
pub const HEAD_LEN: usize = 94;
/// A pending migration's record, its source's chunks, and each table
/// pass's progress (DESIGN.md §15).
const PENDING: [u8; 1] = [3];
const PENDING_SOURCE: u8 = 4;
pub(crate) const PASS: u8 = 5;
/// The pending record, little endian:
///
/// ```text
/// 0   8   version
/// 8   32  digest          SHA-256 of the pending source
/// 40  4   source length
/// 44  4   first tree      the trees from it to the head's next are its
/// 48  2   program         its program's commands
/// 50  1   built           1 once every pass is done
/// 51  1   failed          0, or the violation's kind
/// 52  4   item            the index, check or foreign key, new schema's
/// 56  4   tree            the tree of the row it names
/// 60  2   key length
/// 62      the row's key
/// ```
const PENDING_HEAD: usize = 62;
// The head put back with a program's count fits what the planner
// leaves a migration command (DESIGN.md §15).
const _: () = assert!(td_db_plan::PUT_LOG + 1 + HEAD_LEN as u64 <= td_db_plan::MIGRATION_LOG);
/// A ledger row's value, little endian, keyed by version (`u64` big
/// endian):
///
/// ```text
/// 0   32  source SHA-256
/// 32  32  migration program SHA-256, zeros for none
/// 64  16  store_epoch
/// 80  8   commit sequence
/// 88  8   commit time, ms
/// 96  2   next role id
/// 98  4   next statement id
/// ```
pub const LEDGER_LEN: usize = 102;
/// The first persistent role and statement ids.
const FIRST_ID: u16 = 1;

/// Why a catalog could not be read, made or changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogError {
    /// The store holds no catalog: no version was ever activated.
    Absent,
    /// The store holds no schema ledger: no version was ever activated.
    NoLedger,
    /// A schema whose trees, with the catalog's and the ledger's, pass
    /// the 4,093 a store's transactions may hold (DESIGN.md §18).
    Trees,
    /// A catalog of a format this server does not know.
    Format(u16),
    /// Stored bytes that do not decode, or that another schema's.
    Corrupt(&'static str),
    /// The schema is not the one the catalog is of.
    Mismatch(&'static str),
    /// A store with no live persistent id left (DESIGN.md §12): export
    /// and import it.
    Ids(&'static str),
    /// The migration is refused.
    Refused(Refused),
    /// The budget or the allocator refused.
    Alloc,
    Store(Error),
}

impl From<Error> for CatalogError {
    fn from(e: Error) -> Self {
        CatalogError::Store(e)
    }
}

impl core::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CatalogError::Absent => f.write_str("the store holds no catalog"),
            CatalogError::NoLedger => f.write_str("the store holds no schema ledger"),
            CatalogError::Trees => f.write_str("its trees pass the 4,093 a store holds"),
            CatalogError::Format(n) => write!(f, "a catalog of unknown format {n}"),
            CatalogError::Corrupt(m) => write!(f, "the catalog: {m}"),
            CatalogError::Mismatch(m) | CatalogError::Ids(m) => f.write_str(m),
            // A lineage refusal at offset 0 is of the whole source.
            CatalogError::Refused(r) if r.kind == migrate::Refusal::Lineage && r.offset == 0 => {
                write!(f, "the migration is refused ({:?}): {}", r.kind, r.message)
            }
            CatalogError::Refused(r) => write!(
                f,
                "the migration is refused at {}:{} ({:?}): {}",
                r.line, r.column, r.kind, r.message
            ),
            CatalogError::Alloc => f.write_str("the catalog does not fit a schema's memory"),
            CatalogError::Store(e) => write!(f, "store: {e}"),
        }
    }
}

/// Why a schema source was refused, by the step that refused it, each
/// with its kind, place and message (DESIGN.md §15, §16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceError {
    Parse(td_db_client::schema::Error),
    Plan(td_db_plan::Error),
    Catalog(CatalogError),
}

impl core::fmt::Display for SourceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use td_db_client::schema::ErrorKind as P;
        use td_db_plan::ErrorKind as Q;
        match self {
            SourceError::Parse(e) if e.kind == P::Alloc => {
                f.write_str("does not fit a schema's memory to validate")
            }
            SourceError::Parse(e) => write!(
                f,
                "does not validate at {}:{} ({:?}): {}",
                e.line, e.column, e.kind, e.message
            ),
            SourceError::Plan(e) if e.kind == Q::Alloc => {
                f.write_str("does not fit a schema's memory to plan")
            }
            SourceError::Plan(e) => write!(
                f,
                "does not plan at {}:{} ({:?}): {}",
                e.line, e.column, e.kind, e.message
            ),
            SourceError::Catalog(e) => write!(f, "{e}"),
        }
    }
}

const ALLOC: CatalogError = CatalogError::Alloc;

fn filled<T: Copy>(b: &Budget, n: usize, v: T) -> Result<BudgetVec<T>, CatalogError> {
    BudgetVec::filled(b, n, v).map_err(|_| ALLOC)
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

fn put(b: &mut [u8], at: usize, v: &[u8]) -> Option<()> {
    b.get_mut(at..at.checked_add(v.len())?)?.copy_from_slice(v);
    Some(())
}

/// The stored head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Head {
    version: u64,
    digest: [u8; 32],
    source_len: u32,
    map_len: u32,
    next_role: u16,
    next_statement: u32,
    next_tree: u32,
    pending: [u8; 32],
    program: u16,
}

impl Head {
    fn encode(&self) -> [u8; HEAD_LEN] {
        let mut v = [0u8; HEAD_LEN];
        // Every field lies within HEAD_LEN bytes.
        let _ = put(&mut v, 0, &FORMAT.to_le_bytes());
        let _ = put(&mut v, 2, &self.version.to_le_bytes());
        let _ = put(&mut v, 10, &self.digest);
        let _ = put(&mut v, 42, &self.source_len.to_le_bytes());
        let _ = put(&mut v, 46, &self.map_len.to_le_bytes());
        let _ = put(&mut v, 50, &self.next_role.to_le_bytes());
        let _ = put(&mut v, 52, &self.next_statement.to_le_bytes());
        let _ = put(&mut v, 56, &self.next_tree.to_le_bytes());
        let _ = put(&mut v, 60, &self.pending);
        let _ = put(&mut v, 92, &self.program.to_le_bytes());
        v
    }

    /// The stored head in `tx`, which must be there.
    fn get(tx: &mut Tx<'_>) -> Result<Self, Stop> {
        tx.get(CATALOG, &HEAD, Head::decode)?
            .ok_or(Error::Invalid("no catalog head"))?
            .map_err(|_| Error::Invalid("a catalog head that does not decode").into())
    }

    fn decode(v: &[u8]) -> Result<Self, CatalogError> {
        let found = le16(v, 0).ok_or(CatalogError::Corrupt("catalog head"))?;
        if found != FORMAT {
            return Err(CatalogError::Format(found));
        }
        let bad = CatalogError::Corrupt("catalog head");
        if v.len() != HEAD_LEN {
            return Err(bad);
        }
        Ok(Self {
            version: le64(v, 2).ok_or(bad)?,
            digest: v.get(10..42).and_then(|d| d.try_into().ok()).ok_or(bad)?,
            source_len: le32(v, 42).ok_or(bad)?,
            map_len: le32(v, 46).ok_or(bad)?,
            next_role: le16(v, 50).ok_or(bad)?,
            next_statement: le32(v, 52).ok_or(bad)?,
            next_tree: le32(v, 56).ok_or(bad)?,
            pending: v.get(60..92).and_then(|d| d.try_into().ok()).ok_or(bad)?,
            program: le16(v, 92).ok_or(bad)?,
        })
    }
}

/// Whether a stored head names this version and digest: what the
/// executor and an activation check against.
pub(crate) fn head_is(v: &[u8], version: u64, digest: &[u8; 32]) -> bool {
    le16(v, 0) == Some(FORMAT)
        && le64(v, 2) == Some(version)
        && v.get(10..42) == Some(digest.as_slice())
}

/// A stored head's pending migration: its source's digest, zeros for
/// none, and the commands of its program committed.
pub(crate) fn head_pending(v: &[u8]) -> Option<([u8; 32], u16)> {
    Some((v.get(60..92)?.try_into().ok()?, le16(v, 92)?))
}

/// A stored head's next tree id.
pub(crate) fn head_next_tree(v: &[u8]) -> Option<u32> {
    le32(v, 56)
}

/// The head `v` with its program's count set to `n`, into `out`.
pub(crate) fn head_with_program(v: &[u8], n: u16, out: &mut [u8]) -> Option<usize> {
    let o = out.get_mut(..HEAD_LEN)?;
    o.copy_from_slice(v.get(..HEAD_LEN)?);
    put(o, 92, &n.to_le_bytes())?;
    Some(HEAD_LEN)
}

/// What fails a migration (DESIGN.md §15): an existing row a build or a
/// validation does not hold for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViolationKind {
    /// A unique index built over a row whose key another row holds.
    Unique,
    /// A `check` false for the row.
    Check,
    /// A foreign key the row does not hold: a child's parent missing,
    /// or a parent deleted under a child.
    ForeignKey,
}

/// A violation, the first a migration met: its kind, the new schema's
/// index, check or foreign key by declaration index, and the row it
/// names by its table's tree and primary key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Violation {
    pub kind: ViolationKind,
    pub item: u32,
    pub tree: u32,
    key: [u8; KEY_MAX],
    len: u16,
}

impl core::fmt::Debug for Violation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Violation")
            .field("kind", &self.kind)
            .field("item", &self.item)
            .field("tree", &self.tree)
            .field("key", &self.key())
            .finish()
    }
}

impl Violation {
    pub(crate) fn new(kind: ViolationKind, item: u32, tree: u32, key: &[u8]) -> Option<Self> {
        let mut k = [0u8; KEY_MAX];
        k.get_mut(..key.len())?.copy_from_slice(key);
        Some(Self {
            kind,
            item,
            tree,
            key: k,
            len: u16::try_from(key.len()).ok()?,
        })
    }

    /// The row's encoded primary key.
    pub fn key(&self) -> &[u8] {
        self.key.get(..usize::from(self.len)).unwrap_or_default()
    }
}

/// A pending migration's record (DESIGN.md §15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub version: u64,
    pub digest: [u8; 32],
    pub source_len: u32,
    pub first_tree: u32,
    pub program: u16,
    pub built: bool,
    pub failed: Option<Violation>,
}

impl Record {
    pub(crate) fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let key = self.failed.as_ref().map_or(&[][..], Violation::key);
        let n = PENDING_HEAD.checked_add(key.len())?;
        let o = out.get_mut(..n)?;
        o.fill(0);
        put(o, 0, &self.version.to_le_bytes())?;
        put(o, 8, &self.digest)?;
        put(o, 40, &self.source_len.to_le_bytes())?;
        put(o, 44, &self.first_tree.to_le_bytes())?;
        put(o, 48, &self.program.to_le_bytes())?;
        put(o, 50, &[u8::from(self.built)])?;
        if let Some(f) = &self.failed {
            let kind = match f.kind {
                ViolationKind::Unique => 1u8,
                ViolationKind::Check => 2,
                ViolationKind::ForeignKey => 3,
            };
            put(o, 51, &[kind])?;
            put(o, 52, &f.item.to_le_bytes())?;
            put(o, 56, &f.tree.to_le_bytes())?;
            put(o, 60, &f.len.to_le_bytes())?;
            put(o, PENDING_HEAD, key)?;
        }
        Some(n)
    }

    pub(crate) fn decode(v: &[u8]) -> Option<Self> {
        let len = usize::from(le16(v, 60)?);
        if v.len() != PENDING_HEAD.checked_add(len)? {
            return None;
        }
        let built = match *v.get(50)? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let kind = match *v.get(51)? {
            0 => None,
            1 => Some(ViolationKind::Unique),
            2 => Some(ViolationKind::Check),
            3 => Some(ViolationKind::ForeignKey),
            _ => return None,
        };
        let failed = match kind {
            None if len == 0 => None,
            None => return None,
            Some(k) => Some(Violation::new(
                k,
                le32(v, 52)?,
                le32(v, 56)?,
                v.get(PENDING_HEAD..)?,
            )?),
        };
        Some(Self {
            version: le64(v, 0)?,
            digest: v.get(8..40)?.try_into().ok()?,
            source_len: le32(v, 40)?,
            first_tree: le32(v, 44)?,
            program: le16(v, 48)?,
            built,
            failed,
        })
    }

    /// The record `snap` holds, if any.
    pub(crate) fn read<S: Storage, C: Clock>(
        snap: &Snapshot<'_, S, C>,
    ) -> Result<Option<Self>, CatalogError> {
        match snap.get(CATALOG, &PENDING, Record::decode)? {
            None => Ok(None),
            Some(None) => Err(CatalogError::Corrupt("a pending migration's record")),
            Some(r) => Ok(r),
        }
    }

    /// The record in `tx`, which must be there.
    pub(crate) fn get(tx: &mut Tx<'_>) -> Result<Self, Stop> {
        tx.get(CATALOG, &PENDING, Record::decode)?
            .flatten()
            .ok_or_else(|| Error::Invalid("no pending migration's record").into())
    }

    pub(crate) fn store(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let mut buf = [0u8; PENDING_HEAD + KEY_MAX];
        let n = self
            .encode(&mut buf)
            .ok_or(Error::Invalid("a pending record past its bounds"))?;
        tx.put(
            Write::Entry,
            CATALOG,
            &PENDING,
            buf.get(..n).unwrap_or_default(),
        )
    }
}

/// A table pass's key in [`CATALOG`]: by its table's tree.
pub(crate) fn pass_key(tree: u32) -> [u8; 5] {
    chunk_key(PASS, tree)
}

/// A pass's state, as its row stores it: absent before its first step,
/// then `0` and the last primary key it read, then `1` once done.
pub(crate) const PASS_RUNNING: u8 = 0;
pub(crate) const PASS_DONE: u8 = 1;

/// The head's key in [`CATALOG`].
pub(crate) const HEAD_KEY: &[u8] = &HEAD;

/// A chunk's key.
fn chunk_key(kind: u8, n: u32) -> [u8; 5] {
    let b = n.to_be_bytes();
    [kind, b[0], b[1], b[2], b[3]]
}

fn chunks(len: usize) -> usize {
    len.div_ceil(CHUNK)
}

/// One row of the schema ledger (DESIGN.md §15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LedgerRow {
    pub version: u64,
    pub source: [u8; 32],
    /// The migration program's SHA-256; zeros when it has none.
    pub program: [u8; 32],
    pub store_epoch: [u8; 16],
    pub commit_seq: u64,
    pub now_ms: u64,
    pub next_role: u16,
    pub next_statement: u32,
}

impl LedgerRow {
    /// The row's value as the ledger stores it, under the key
    /// `version` big endian; an export carries the same bytes.
    pub fn encode(&self) -> [u8; LEDGER_LEN] {
        let mut v = [0u8; LEDGER_LEN];
        let _ = put(&mut v, 0, &self.source);
        let _ = put(&mut v, 32, &self.program);
        let _ = put(&mut v, 64, &self.store_epoch);
        let _ = put(&mut v, 80, &self.commit_seq.to_le_bytes());
        let _ = put(&mut v, 88, &self.now_ms.to_le_bytes());
        let _ = put(&mut v, 96, &self.next_role.to_le_bytes());
        let _ = put(&mut v, 98, &self.next_statement.to_le_bytes());
        v
    }

    pub(crate) fn decode(version: u64, v: &[u8]) -> Option<Self> {
        if v.len() != LEDGER_LEN {
            return None;
        }
        Some(Self {
            version,
            source: v.get(0..32)?.try_into().ok()?,
            program: v.get(32..64)?.try_into().ok()?,
            store_epoch: v.get(64..80)?.try_into().ok()?,
            commit_seq: le64(v, 80)?,
            now_ms: le64(v, 88)?,
            next_role: le16(v, 96)?,
            next_statement: le32(v, 98)?,
        })
    }

    /// The ledger's row for `version` in `snap`, `None` if it has none.
    pub fn read<S: Storage, C: Clock>(
        snap: &Snapshot<'_, S, C>,
        version: u64,
    ) -> Result<Option<Self>, CatalogError> {
        if snap.tree_info(SCHEMA_LEDGER)?.is_none() {
            return Err(CatalogError::NoLedger);
        }
        match snap.get(SCHEMA_LEDGER, &version.to_be_bytes(), |v| {
            Self::decode(version, v)
        })? {
            None => Ok(None),
            Some(None) => Err(CatalogError::Corrupt("ledger row")),
            Some(row) => Ok(row),
        }
    }
}

/// A store's catalog: its active schema's version and digest, the
/// persistent ids and the trees and row formats of its tables and
/// indexes, each by declaration index; once bound to its schema, the
/// column defaults decoded.
#[derive(Debug)]
pub struct Catalog {
    version: u64,
    digest: [u8; 32],
    source_len: u32,
    next_role: u16,
    next_statement: u32,
    next_tree: u32,
    /// As read: a pending migration's digest, zeros for none.
    pending: [u8; 32],
    tables: BudgetVec<u32>,
    formats: BudgetVec<u16>,
    since: BudgetVec<u16>,
    indexes: BudgetVec<u32>,
    /// Trees each index owns: 1, or a trigram index's five.
    owns: BudgetVec<u8>,
    roles: BudgetVec<u16>,
    statements: BudgetVec<u32>,
    /// Per column, once bound: its default, its bytes in `pool`.
    defaults: BudgetVec<Option<V>>,
    pool: BudgetVec<u8>,
    bound: bool,
}

impl Catalog {
    /// The catalog `snap` holds, its source copied into `source`
    /// (replacing what it held, grown within its own budget). The
    /// source's SHA-256 is checked against the head's.
    pub fn read<S: Storage, C: Clock>(
        snap: &Snapshot<'_, S, C>,
        source: &mut BudgetVec<u8>,
        budget: &Budget,
    ) -> Result<Self, CatalogError> {
        if snap.tree_info(CATALOG)?.is_none() {
            return Err(CatalogError::Absent);
        }
        let head = snap
            .get(CATALOG, &HEAD, Head::decode)?
            .ok_or(CatalogError::Corrupt("no catalog head"))??;
        let slen = head.source_len as usize;
        let mlen = head.map_len as usize;
        if slen > td_db_client::schema::SOURCE_MAX || mlen > MAP_MAX {
            return Err(CatalogError::Corrupt("catalog lengths"));
        }
        source.clear();
        read_chunks(snap, SOURCE, slen, &mut |b| {
            source.try_extend_from_slice(b).map_err(|_| ALLOC)
        })?;
        let digest: [u8; 32] = Sha256::digest(source);
        if digest != head.digest {
            return Err(CatalogError::Corrupt("the source's digest"));
        }
        let mut map = td_alloc::BudgetVec::with_capacity(budget, mlen).map_err(|_| ALLOC)?;
        read_chunks(snap, MAP, mlen, &mut |b| {
            map.try_extend_from_slice(b).map_err(|_| ALLOC)
        })?;
        let c = Self::decode_map(&head, &map, budget)?;
        Ok(c)
    }

    fn empty(head: &Head, counts: [usize; 5], budget: &Budget) -> Result<Self, CatalogError> {
        let [t, c, i, r, s] = counts;
        Ok(Self {
            version: head.version,
            digest: head.digest,
            source_len: head.source_len,
            next_role: head.next_role,
            next_statement: head.next_statement,
            next_tree: head.next_tree,
            pending: head.pending,
            tables: filled(budget, t, 0)?,
            formats: filled(budget, t, 0)?,
            since: filled(budget, c, 0)?,
            indexes: filled(budget, i, 0)?,
            owns: filled(budget, i, 0)?,
            roles: filled(budget, r, 0)?,
            statements: filled(budget, s, 0)?,
            defaults: BudgetVec::new(budget).map_err(|_| ALLOC)?,
            pool: BudgetVec::new(budget).map_err(|_| ALLOC)?,
            bound: false,
        })
    }

    fn decode_map(head: &Head, m: &[u8], budget: &Budget) -> Result<Self, CatalogError> {
        let bad = CatalogError::Corrupt("catalog map");
        let t = usize::from(le16(m, 0).ok_or(bad)?);
        let i = usize::from(le16(m, 2).ok_or(bad)?);
        let c = usize::from(le16(m, 4).ok_or(bad)?);
        let r = usize::from(*m.get(6).ok_or(bad)?);
        let s = usize::from(le16(m, 7).ok_or(bad)?);
        let want = MAP_HEAD + t * 6 + c * 2 + i * 5 + r * 2 + s * 4;
        if m.len() != want {
            return Err(bad);
        }
        let mut cat = Self::empty(head, [t, c, i, r, s], budget)?;
        let mut at = MAP_HEAD;
        for (tree, format) in cat.tables.iter_mut().zip(cat.formats.iter_mut()) {
            *tree = le32(m, at).ok_or(bad)?;
            *format = le16(m, at + 4).ok_or(bad)?;
            at += 6;
        }
        for x in cat.since.iter_mut() {
            *x = le16(m, at).ok_or(bad)?;
            at += 2;
        }
        for (tree, n) in cat.indexes.iter_mut().zip(cat.owns.iter_mut()) {
            *tree = le32(m, at).ok_or(bad)?;
            *n = *m.get(at + 4).ok_or(bad)?;
            at += 5;
        }
        for x in cat.roles.iter_mut() {
            *x = le16(m, at).ok_or(bad)?;
            at += 2;
        }
        for x in cat.statements.iter_mut() {
            *x = le32(m, at).ok_or(bad)?;
            at += 4;
        }
        cat.check_ids(budget)?;
        Ok(cat)
    }

    /// Refuse a map whose values no activation writes: a tree outside
    /// the user trees below `next_tree` or held twice, an index owning
    /// another count of trees than 1 or 5, a role id 0, the admin's or
    /// at or past `next_role`, a statement id 0 or at or past
    /// `next_statement`, either held twice.
    fn check_ids(&self, budget: &Budget) -> Result<(), CatalogError> {
        let bad = |what| Err(CatalogError::Corrupt(what));
        let n: usize = self.owns.iter().map(|&k| usize::from(k)).sum();
        let mut trees =
            td_alloc::BudgetVec::with_capacity(budget, self.tables.len() + n).map_err(|_| ALLOC)?;
        for (&t, &k) in self.indexes.iter().zip(self.owns.iter()) {
            if k != 1 && u32::from(k) != TRIGRAM_TREES {
                return bad("an index's tree count");
            }
            for j in 0..u32::from(k) {
                trees.try_push(t.saturating_add(j)).map_err(|_| ALLOC)?;
            }
        }
        for &t in self.tables.iter() {
            trees.try_push(t).map_err(|_| ALLOC)?;
        }
        if trees
            .iter()
            .any(|&t| t < FIRST_USER_TREE || t >= self.next_tree)
        {
            return bad("a tree outside the catalog's");
        }
        trees.sort_unstable();
        if trees.windows(2).any(|w| w.first() == w.get(1)) {
            return bad("a tree held twice");
        }
        let mut roles = [0u16; 256];
        let r = roles
            .get_mut(..self.roles.len())
            .ok_or(CatalogError::Corrupt("roles"))?;
        r.copy_from_slice(&self.roles);
        r.sort_unstable();
        if r.iter()
            .any(|&x| x == 0 || x == ADMIN_ROLE || x >= self.next_role)
            || r.windows(2).any(|w| w.first() == w.get(1))
        {
            return bad("a role id");
        }
        let mut ids =
            td_alloc::BudgetVec::with_capacity(budget, self.statements.len()).map_err(|_| ALLOC)?;
        ids.try_extend_from_slice(&self.statements)
            .map_err(|_| ALLOC)?;
        ids.sort_unstable();
        if ids.iter().any(|&x| x == 0 || x >= self.next_statement)
            || ids.windows(2).any(|w| w.first() == w.get(1))
        {
            return bad("a statement id");
        }
        Ok(())
    }

    /// The map's bytes into `out`, which holds [`Catalog::map_len`].
    fn encode_map(&self, out: &mut [u8]) -> Option<()> {
        put(
            out,
            0,
            &u16::try_from(self.tables.len()).ok()?.to_le_bytes(),
        )?;
        put(
            out,
            2,
            &u16::try_from(self.indexes.len()).ok()?.to_le_bytes(),
        )?;
        put(out, 4, &u16::try_from(self.since.len()).ok()?.to_le_bytes())?;
        put(out, 6, &[u8::try_from(self.roles.len()).ok()?])?;
        put(
            out,
            7,
            &u16::try_from(self.statements.len()).ok()?.to_le_bytes(),
        )?;
        let mut at = MAP_HEAD;
        for (tree, format) in self.tables.iter().zip(self.formats.iter()) {
            put(out, at, &tree.to_le_bytes())?;
            put(out, at + 4, &format.to_le_bytes())?;
            at += 6;
        }
        for x in self.since.iter() {
            put(out, at, &x.to_le_bytes())?;
            at += 2;
        }
        for (tree, n) in self.indexes.iter().zip(self.owns.iter()) {
            put(out, at, &tree.to_le_bytes())?;
            put(out, at + 4, &[*n])?;
            at += 5;
        }
        for x in self.roles.iter() {
            put(out, at, &x.to_le_bytes())?;
            at += 2;
        }
        for x in self.statements.iter() {
            put(out, at, &x.to_le_bytes())?;
            at += 4;
        }
        (at == out.len()).then_some(())
    }

    fn map_len(&self) -> usize {
        MAP_HEAD
            + self.tables.len() * 6
            + self.since.len() * 2
            + self.indexes.len() * 5
            + self.roles.len() * 2
            + self.statements.len() * 4
    }

    fn head(&self) -> Head {
        Head {
            version: self.version,
            digest: self.digest,
            source_len: self.source_len,
            map_len: u32::try_from(self.map_len()).unwrap_or(u32::MAX),
            next_role: self.next_role,
            next_statement: self.next_statement,
            next_tree: self.next_tree,
            pending: [0; 32],
            program: 0,
        }
    }

    /// Check the catalog against `s`, the schema parsed from its source,
    /// and decode the column defaults into storage from `budget`.
    pub fn bind(&mut self, s: &Schema<'_>, budget: &Budget) -> Result<(), CatalogError> {
        let mismatch = CatalogError::Mismatch("the catalog is another schema's");
        if digest(s.source()) != self.digest {
            return Err(CatalogError::Mismatch("a source of another digest"));
        }
        if self.version != s.version()
            || self.tables.len() != s.tables().len()
            || self.since.len() != s.columns().len()
            || self.indexes.len() != s.indexes().len()
            || self.roles.len() != s.roles().len()
            || self.statements.len() != s.statements().len()
        {
            return Err(mismatch);
        }
        for (ix, &n) in s.indexes().iter().zip(self.owns.iter()) {
            let want = if ix.kind == IndexKind::Trigram {
                TRIGRAM_TREES
            } else {
                1
            };
            if u32::from(n) != want {
                return Err(mismatch);
            }
        }
        // A column's format is at most its table's, the order formats
        // add columns in.
        for (t, &format) in s.tables().iter().zip(self.formats.iter()) {
            let since = t
                .columns
                .ids()
                .map(|c| self.since.get(c as usize).copied().unwrap_or(u16::MAX));
            if !formats_hold(format, since) {
                return Err(CatalogError::Corrupt("a column's row format"));
            }
        }
        let mut bytes = 0usize;
        for c in s.columns() {
            if let Some(ExprKind::Str(n) | ExprKind::Bytes(n)) = c
                .default
                .and_then(|d| s.exprs().get(d as usize))
                .map(|e| e.kind)
            {
                bytes = bytes.saturating_add(n.len as usize);
            }
        }
        let mut pool = filled(budget, bytes, 0)?;
        let mut defaults = filled(budget, s.columns().len(), None)?;
        let mut at = 0usize;
        for (c, d) in s.columns().iter().zip(defaults.iter_mut()) {
            if let Some(e) = c.default {
                *d = Some(default_value(s, e, c.ty, &mut pool, &mut at)?);
            }
        }
        self.pool = pool;
        self.defaults = defaults;
        self.bound = true;
        Ok(())
    }

    /// Whether this catalog is bound to a schema of `s`'s shape.
    pub(crate) fn bound_to(&self, s: &Schema<'_>) -> bool {
        self.bound
            && self.version == s.version()
            && self.tables.len() == s.tables().len()
            && self.defaults.len() == s.columns().len()
            && self.indexes.len() == s.indexes().len()
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// The SHA-256 of the schema's source, which `Hello` presents.
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// Each table's tree, by declaration index.
    pub fn tables(&self) -> &[u32] {
        &self.tables
    }

    /// Each table's row format: what its new rows are written in.
    pub fn formats(&self) -> &[u16] {
        &self.formats
    }

    /// The row format that added each column, 0 for one every row
    /// stores.
    pub fn since(&self) -> &[u16] {
        &self.since
    }

    /// Each index's first tree; a trigram index owns
    /// [`TRIGRAM_TREES`] from it.
    pub fn indexes(&self) -> &[u32] {
        &self.indexes
    }

    /// Each role's persistent id, by declaration index.
    pub fn roles(&self) -> &[u16] {
        &self.roles
    }

    /// Each statement's persistent id, by declaration index.
    pub fn statements(&self) -> &[u32] {
        &self.statements
    }

    /// The ids the next declared role and statement take.
    pub fn next_ids(&self) -> (u16, u32) {
        (self.next_role, self.next_statement)
    }

    /// The id the next tree takes.
    pub fn next_tree(&self) -> u32 {
        self.next_tree
    }

    /// The digest of the migration pending when it was read, if any:
    /// its source and record are then read with [`Pending::read`].
    pub fn pending(&self) -> Option<&[u8; 32]> {
        (self.pending != [0; 32]).then_some(&self.pending)
    }

    /// Every tree with its `tree_new` kind: each table's, then each
    /// index's.
    pub fn trees(&self) -> impl Iterator<Item = (u32, u8)> + '_ {
        let tables = self.tables.iter().map(|&t| (t, KIND_TABLE));
        let indexes = self
            .indexes
            .iter()
            .zip(self.owns.iter())
            .flat_map(|(&i, &n)| {
                let kind = if n == 1 { KIND_INDEX } else { KIND_TRIGRAM };
                (0..u32::from(n)).map(move |k| (i.saturating_add(k), kind))
            });
        tables.chain(indexes)
    }

    /// Column `c`'s default, as an insert stores it.
    pub(crate) fn default_of(&self, c: u32) -> Option<V> {
        self.defaults.get(c as usize).copied().flatten()
    }

    /// The defaults' bytes.
    pub(crate) fn pool(&self) -> &[u8] {
        &self.pool
    }

    /// Column `c`'s default as a value, `Null` for none.
    pub(crate) fn default_value(&self, c: u32) -> Option<Value<'_>> {
        let span = |l: Loc| {
            let at = l.at as usize;
            self.pool.get(at..at.checked_add(l.len as usize)?)
        };
        Some(match self.default_of(c) {
            None | Some(V::Null) => Value::Null,
            Some(V::Bool(b)) => Value::Bool(b),
            Some(V::Uint(n)) => Value::Uint(n),
            Some(V::Int(n)) => Value::Int(n),
            Some(V::Time(n)) => Value::Time(n),
            Some(V::Bytes(l)) => Value::Bytes(span(l)?),
            Some(V::Text(l)) => Value::Text(core::str::from_utf8(span(l)?).ok()?),
            Some(V::Blob(l)) => Value::Blob(span(l)?.try_into().ok()?),
        })
    }
}

/// Read `len` bytes of `kind`'s chunks, handing each to `f`.
fn read_chunks<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    kind: u8,
    len: usize,
    f: &mut dyn FnMut(&[u8]) -> Result<(), CatalogError>,
) -> Result<(), CatalogError> {
    let n = chunks(len);
    for i in 0..n {
        let want = if i + 1 == n { len - i * CHUNK } else { CHUNK };
        let k = chunk_key(kind, u32::try_from(i).map_err(|_| ALLOC)?);
        let r = snap.get(CATALOG, &k, |v| {
            if v.len() == want {
                f(v)
            } else {
                Err(CatalogError::Corrupt("a catalog chunk"))
            }
        })?;
        r.ok_or(CatalogError::Corrupt("a missing catalog chunk"))??;
    }
    Ok(())
}

/// A column's default literal, its bytes decoded into the pool.
fn default_value(
    s: &Schema<'_>,
    d: u32,
    ty: Type,
    pool: &mut [u8],
    at: &mut usize,
) -> Result<V, CatalogError> {
    let bad = CatalogError::Mismatch("a default validation did not produce");
    let e = s.exprs().get(d as usize).ok_or(bad)?;
    Ok(match e.kind {
        ExprKind::Null => V::Null,
        ExprKind::Bool(b) => V::Bool(b),
        ExprKind::Int(n) => match ty {
            Type::I64 => V::Int(i64::try_from(n).map_err(|_| bad)?),
            Type::Time => V::Time(i64::try_from(n).map_err(|_| bad)?),
            _ => V::Uint(n),
        },
        ExprKind::NegInt(n) => {
            let v = 0i64.checked_sub_unsigned(n).ok_or(bad)?;
            if ty == Type::Time {
                V::Time(v)
            } else {
                V::Int(v)
            }
        }
        ExprKind::Str(n) | ExprKind::Bytes(n) => {
            let out = pool.get_mut(*at..).ok_or(bad)?;
            let len = if matches!(e.kind, ExprKind::Str(_)) {
                s.string_value(n, out)
            } else {
                s.bytes_value(n, out)
            }
            .ok_or(bad)?;
            let loc = Loc {
                src: Src::Pool,
                at: u32::try_from(*at).map_err(|_| bad)?,
                len: u32::try_from(len).map_err(|_| bad)?,
            };
            *at = at.saturating_add(len);
            match ty {
                Type::Text(_) => V::Text(loc),
                Type::Blob => V::Blob(loc),
                _ => V::Bytes(loc),
            }
        }
        _ => return Err(bad),
    })
}

/// A catalog made and not yet the store's, and what activating it
/// does: the map's bytes, the trees removed indexes leave, and for a
/// migration with builds or a program what [`Begin`] records and the
/// writer maintains until it activates (DESIGN.md §15).
pub struct Prepared {
    /// The catalog it was prepared from, none for a first version.
    base: Option<Base>,
    catalog: Catalog,
    changes: Changes,
    map: BudgetVec<u8>,
    drops: BudgetVec<u32>,
    build: Option<Build>,
    /// An imported version's program, run at its source and not here:
    /// its digest, which the ledger records; zeros for none.
    ran: [u8; 32],
}

/// What a migration builds and runs between [`Begin`] and its
/// activation, by the new schema's declaration indexes.
pub struct Build {
    /// Per index: one of an existing table, new or changed, built over
    /// its rows.
    pub(crate) index: BudgetVec<bool>,
    /// Per check: new on an existing table, validated over its rows.
    pub(crate) check: BudgetVec<bool>,
    /// Per foreign key: new, from or to an existing table; validated
    /// over its child's rows when the child existed, and held against
    /// the deletes of its parent's.
    pub(crate) fk: BudgetVec<bool>,
    /// Per table: an existing one whose rows build steps pass.
    pub(crate) pass: BudgetVec<bool>,
    /// Per table: an existing one that loses or changes an index the
    /// active schema still reads, which the program does not write.
    pub(crate) frozen: BudgetVec<bool>,
    /// Per table: the row format the active schema writes, which the
    /// program writes in too.
    pub(crate) old_format: BudgetVec<u16>,
    /// The program: its commands' statement indexes, in order.
    pub(crate) program: BudgetVec<u16>,
    program_digest: [u8; 32],
    /// The first tree the migration creates; the rest follow it.
    pub(crate) first_tree: u32,
}

impl Build {
    /// The program's commands.
    pub fn program_len(&self) -> u16 {
        u16::try_from(self.program.len()).unwrap_or(u16::MAX)
    }

    /// The program's SHA-256 (DESIGN.md §15), zeros for none: over each
    /// command's declaration as the source spells it, from `command` to
    /// its closing brace, each after its length as a big-endian `u32`.
    pub fn program_digest(&self) -> &[u8; 32] {
        &self.program_digest
    }

    /// The tables whose rows build steps pass, in declaration order.
    pub fn pass_tables(&self) -> impl Iterator<Item = u32> + '_ {
        self.pass
            .iter()
            .enumerate()
            .filter(|(_, &p)| p)
            .filter_map(|(t, _)| u32::try_from(t).ok())
    }
}

/// What a migration's passes have still to read, in rows, and the most
/// bytes that the indexes they build may take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Left {
    pub rows: u64,
    pub bytes: u64,
}

/// The most bytes that `index` may take over a table of `rows` rows and
/// `bytes` bytes, its pages half full at worst. An entry holds some of
/// its row's columns, at most the index's widest, and a cell's own
/// bytes. Each byte of a text begins at most one trigram, which is a
/// number of four bytes in its list.
fn index_room(index: &Index, rows: u64, bytes: u64) -> u64 {
    const CELL: u64 = 16;
    let entries = match index.kind {
        IndexKind::Trigram => bytes.saturating_mul(4),
        _ => {
            let widest = u64::from(index.key_max).saturating_add(index.value_max.into());
            bytes
                .min(rows.saturating_mul(widest))
                .saturating_add(rows.saturating_mul(CELL))
        }
    };
    entries.saturating_mul(2)
}

/// The SHA-256 of a schema's source.
pub fn digest(source: &[u8]) -> [u8; 32] {
    Sha256::digest(source)
}

/// Whether `since`, the row format each of a table's columns was added
/// in, in declaration order, is one its rows at `format` are read by
/// (the check [`Catalog::bind`] makes): none past `format`, and none
/// before the one declared ahead of it, the order formats add columns
/// in.
pub(crate) fn formats_hold(format: u16, since: impl IntoIterator<Item = u16>) -> bool {
    let mut last = 0;
    for s in since {
        if s > format || s < last {
            return false;
        }
        last = s;
    }
    true
}

/// The SHA-256 of `s`'s program, zeros for none.
pub(crate) fn program_digest(s: &Schema<'_>) -> [u8; 32] {
    let mut h = Sha256::new();
    let mut any = false;
    for st in s.statements().iter().filter(|st| st.migration) {
        let text = s
            .source()
            .get(st.at as usize..st.end as usize)
            .unwrap_or_default();
        h.update(&u32::try_from(text.len()).unwrap_or(u32::MAX).to_be_bytes());
        h.update(text);
        any = true;
    }
    if any {
        h.finalize()
    } else {
        [0; 32]
    }
}

/// The per-item maps classify writes, by the new schema's indexes.
struct Maps {
    tables: BudgetVec<u32>,
    indexes: BudgetVec<u32>,
    columns: BudgetVec<u32>,
    checks: BudgetVec<u32>,
    foreign: BudgetVec<u32>,
}

impl Prepared {
    /// A new store's catalog for `s`, its first version: every table's
    /// tree, then every index's, from the first user tree; role and
    /// statement ids from 1 in declaration order. A first version runs
    /// no program.
    pub fn first(s: &Schema<'_>, budget: &Budget) -> Result<Self, CatalogError> {
        Self::first_of(s, &[], &[], false, budget)
    }

    /// An import's first version (DESIGN.md §17): as [`Prepared::first`],
    /// each table's row format and each column's the format it was added
    /// in given by declaration index, the export's carried (empty gives
    /// every one format 0; the catalog's check holds the rest). Its
    /// migration commands, if it declares any, are its version's program
    /// as already run where it was exported: never run, built or queued
    /// here, the ledger recording the version activated with their
    /// digest.
    pub fn imported(
        s: &Schema<'_>,
        formats: &[u16],
        since: &[u16],
        budget: &Budget,
    ) -> Result<Self, CatalogError> {
        Self::first_of(s, formats, since, true, budget)
    }

    fn first_of(
        s: &Schema<'_>,
        formats: &[u16],
        since: &[u16],
        ran: bool,
        budget: &Budget,
    ) -> Result<Self, CatalogError> {
        if s.version() == 0 {
            return Err(CatalogError::Mismatch(
                "a store's first version is 1 or more",
            ));
        }
        if !ran && s.statements().iter().any(|st| st.migration) {
            return Err(CatalogError::Mismatch(
                "a store's first version declares no migration command",
            ));
        }
        let head = Head {
            version: s.version(),
            digest: digest(s.source()),
            source_len: u32::try_from(s.source().len()).map_err(|_| ALLOC)?,
            map_len: 0,
            next_role: FIRST_ID,
            next_statement: u32::from(FIRST_ID),
            next_tree: FIRST_USER_TREE,
            pending: [0; 32],
            program: 0,
        };
        let counts = [
            s.tables().len(),
            s.columns().len(),
            s.indexes().len(),
            s.roles().len(),
            s.statements().len(),
        ];
        let mut c = Catalog::empty(&head, counts, budget)?;
        if !formats.is_empty() || !since.is_empty() {
            if formats.len() != c.formats.len() || since.len() != c.since.len() {
                return Err(CatalogError::Mismatch("formats of another schema's shape"));
            }
            c.formats.copy_from_slice(formats);
            c.since.copy_from_slice(since);
        }
        for t in c.tables.iter_mut() {
            *t = c.next_tree;
            c.next_tree = c.next_tree.checked_add(1).ok_or(TREES)?;
        }
        for (ix, (t, n)) in s
            .indexes()
            .iter()
            .zip(c.indexes.iter_mut().zip(c.owns.iter_mut()))
        {
            *n = owns(ix.kind);
            *t = c.next_tree;
            c.next_tree = c.next_tree.checked_add(u32::from(*n)).ok_or(TREES)?;
        }
        for r in c.roles.iter_mut() {
            *r = take_role(&mut c.next_role)?;
        }
        for st in c.statements.iter_mut() {
            *st = take_statement(&mut c.next_statement)?;
        }
        let changes = Changes {
            tables_added: u32::try_from(s.tables().len()).unwrap_or(u32::MAX),
            indexes_added: u32::try_from(s.indexes().len()).unwrap_or(u32::MAX),
            statements_added: u32::try_from(s.statements().len()).unwrap_or(u32::MAX),
            roles_added: u32::try_from(s.roles().len()).unwrap_or(u32::MAX),
            channels_added: u32::try_from(s.channels().len()).unwrap_or(u32::MAX),
            ..Changes::default()
        };
        Self::finish(
            None,
            c,
            s,
            changes,
            BudgetVec::new(budget).map_err(|_| ALLOC)?,
            None,
            budget,
        )
        .map(|p| Self {
            ran: if ran { program_digest(s) } else { [0; 32] },
            ..p
        })
    }

    /// Prepare (DESIGN.md §15): `new`, validated, classified against
    /// `old`, the store's active catalog, and `old_s`, its schema. A
    /// table, index and column the old has keeps its tree and format;
    /// a role or statement keeps its id by name; what is new takes the
    /// next tree or id, and a removed one's is never taken again. A
    /// table gaining columns takes the next row format, which adds them.
    /// A migration with builds or a program is then begun with
    /// [`Begin`]; one without activates at once.
    pub fn next(
        old: &Catalog,
        old_s: &Schema<'_>,
        new: &Schema<'_>,
        budget: &Budget,
    ) -> Result<Self, CatalogError> {
        Self::next_from(old, old_s, new, old.next_tree, budget)
    }

    /// The migration the store has pending, prepared again as a server
    /// does after a restart: `new` parsed from the source [`Pending::read`]
    /// gave, classified against `old` with the trees `pending` began
    /// from. Refused unless it is the migration the store began.
    pub fn resume(
        old: &Catalog,
        old_s: &Schema<'_>,
        new: &Schema<'_>,
        pending: &Pending,
        budget: &Budget,
    ) -> Result<Self, CatalogError> {
        let p = Self::next_from(old, old_s, new, pending.first_tree, budget)?;
        let ok = p.catalog.digest == pending.digest
            && p.catalog.version == pending.version
            && p.catalog.next_tree == old.next_tree
            && p.build
                .as_ref()
                .is_some_and(|b| b.program_len() == pending.program);
        if !ok {
            return Err(CatalogError::Mismatch(
                "the pending migration is another schema's",
            ));
        }
        Ok(p)
    }

    fn next_from(
        old: &Catalog,
        old_s: &Schema<'_>,
        new: &Schema<'_>,
        first_tree: u32,
        budget: &Budget,
    ) -> Result<Self, CatalogError> {
        if !old.bound_to(old_s) {
            return Err(CatalogError::Mismatch("the catalog is another schema's"));
        }
        let mut m = Maps {
            tables: filled(budget, new.tables().len(), NEW)?,
            indexes: filled(budget, new.indexes().len(), NEW)?,
            columns: filled(budget, new.columns().len(), NEW)?,
            checks: filled(budget, new.checks().len(), NEW)?,
            foreign: filled(budget, new.foreign_keys().len(), NEW)?,
        };
        let changes = migrate::classify(
            old_s,
            &old.since,
            new,
            Map {
                tables: &mut m.tables,
                indexes: &mut m.indexes,
                columns: &mut m.columns,
                checks: &mut m.checks,
                foreign: &mut m.foreign,
            },
        )
        .map_err(CatalogError::Refused)?;
        let head = Head {
            version: new.version(),
            digest: digest(new.source()),
            source_len: u32::try_from(new.source().len()).map_err(|_| ALLOC)?,
            map_len: 0,
            next_role: old.next_role,
            next_statement: old.next_statement,
            next_tree: first_tree,
            pending: [0; 32],
            program: 0,
        };
        let counts = [
            new.tables().len(),
            new.columns().len(),
            new.indexes().len(),
            new.roles().len(),
            new.statements().len(),
        ];
        let mut c = Catalog::empty(&head, counts, budget)?;
        let bad = CatalogError::Mismatch("a map classify did not produce");
        for (ti, t) in new.tables().iter().enumerate() {
            let o = *m.tables.get(ti).ok_or(bad)?;
            let (tree, format) = if o == NEW {
                let tree = c.next_tree;
                c.next_tree = c.next_tree.checked_add(1).ok_or(TREES)?;
                (tree, 0)
            } else {
                let tree = *old.tables.get(o as usize).ok_or(bad)?;
                let format = *old.formats.get(o as usize).ok_or(bad)?;
                let grows = t
                    .columns
                    .ids()
                    .any(|col| m.columns.get(col as usize) == Some(&NEW));
                let format = if grows {
                    format
                        .checked_add(1)
                        .ok_or(CatalogError::Ids("row formats"))?
                } else {
                    format
                };
                (tree, format)
            };
            *c.tables.get_mut(ti).ok_or(bad)? = tree;
            *c.formats.get_mut(ti).ok_or(bad)? = format;
            for col in t.columns.ids() {
                let oc = *m.columns.get(col as usize).ok_or(bad)?;
                let since = if oc != NEW {
                    *old.since.get(oc as usize).ok_or(bad)?
                } else if o == NEW {
                    0
                } else {
                    format
                };
                *c.since.get_mut(col as usize).ok_or(bad)? = since;
            }
        }
        for (ii, ix) in new.indexes().iter().enumerate() {
            let o = *m.indexes.get(ii).ok_or(bad)?;
            let n = owns(ix.kind);
            let tree = if o == NEW {
                let tree = c.next_tree;
                c.next_tree = c.next_tree.checked_add(u32::from(n)).ok_or(TREES)?;
                tree
            } else {
                *old.indexes.get(o as usize).ok_or(bad)?
            };
            *c.indexes.get_mut(ii).ok_or(bad)? = tree;
            *c.owns.get_mut(ii).ok_or(bad)? = n;
        }
        for (i, r) in new.roles().iter().enumerate() {
            let id = match old_s.role(new.text(*r)) {
                Some(o) => *old.roles.get(usize::from(o)).ok_or(bad)?,
                None => take_role(&mut c.next_role)?,
            };
            *c.roles.get_mut(i).ok_or(bad)? = id;
        }
        for (i, st) in new.statements().iter().enumerate() {
            let id = match old_s.statement(new.text(st.name)) {
                Some(o) => *old.statements.get(usize::from(o)).ok_or(bad)?,
                None => take_statement(&mut c.next_statement)?,
            };
            *c.statements.get_mut(i).ok_or(bad)? = id;
        }
        // The trees of indexes the new source lacks or changes.
        let mut kept = filled(budget, old.indexes.len(), false)?;
        for &o in m.indexes.iter().filter(|&&o| o != NEW) {
            *kept.get_mut(o as usize).ok_or(bad)? = true;
        }
        let gone: usize = old
            .owns
            .iter()
            .zip(kept.iter())
            .filter(|(_, &k)| !k)
            .map(|(&n, _)| usize::from(n))
            .sum();
        let mut drops = td_alloc::BudgetVec::with_capacity(budget, gone).map_err(|_| ALLOC)?;
        for ((&tree, &n), &k) in old.indexes.iter().zip(old.owns.iter()).zip(kept.iter()) {
            if !k {
                for j in 0..u32::from(n) {
                    drops.try_push(tree.saturating_add(j)).map_err(|_| ALLOC)?;
                }
            }
        }
        let build = if changes.builds() || changes.program > 0 {
            Some(plan_build(
                old, old_s, new, &m, &kept, &c, first_tree, budget,
            )?)
        } else {
            None
        };
        drop((m, kept));
        let base = Base {
            version: old.version,
            digest: old.digest,
            source_len: old.source_len as usize,
            map_len: old.map_len(),
            next_tree: first_tree,
        };
        Self::finish(Some(base), c, new, changes, drops, build, budget)
    }

    fn finish(
        base: Option<Base>,
        mut c: Catalog,
        s: &Schema<'_>,
        changes: Changes,
        drops: BudgetVec<u32>,
        build: Option<Build>,
        budget: &Budget,
    ) -> Result<Self, CatalogError> {
        let trees = c
            .owns
            .iter()
            .fold(c.tables.len(), |n, &k| n.saturating_add(usize::from(k)));
        if trees.saturating_add(2) > td_db_client::schema::TREES {
            return Err(CatalogError::Trees);
        }
        c.bind(s, budget)?;
        let mut map = filled(budget, c.map_len(), 0)?;
        c.encode_map(&mut map)
            .ok_or(CatalogError::Mismatch("a map past its counts"))?;
        Ok(Self {
            base,
            catalog: c,
            changes,
            map,
            drops,
            build,
            ran: [0; 32],
        })
    }

    /// The catalog activating this makes the store's, bound to the new
    /// schema.
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Take the catalog, once activated.
    pub fn into_catalog(self) -> Catalog {
        self.catalog
    }

    /// The differences it makes.
    pub fn changes(&self) -> Changes {
        self.changes
    }

    /// What it builds and runs: present when it must be begun with
    /// [`Begin`] before it activates.
    pub fn build(&self) -> Option<&Build> {
        self.build.as_ref()
    }

    /// What its passes, over `s`, its schema, have still to read in
    /// `snap`, and what they may write.
    pub fn left<S: Storage, C: Clock>(
        &self,
        s: &Schema<'_>,
        snap: &Snapshot<'_, S, C>,
    ) -> Result<Left, Error> {
        let mut left = Left::default();
        let Some(b) = self.build() else {
            return Ok(left);
        };
        for t in b.pass_tables() {
            let (Some(&tree), Some(table)) = (
                self.catalog.tables().get(t as usize),
                s.tables().get(t as usize),
            ) else {
                continue;
            };
            let done = snap.get(CATALOG, &pass_key(tree), |v| v == [PASS_DONE])?;
            let Some(info) = snap.tree_info(tree)?.filter(|_| done != Some(true)) else {
                continue;
            };
            left.rows = left.rows.saturating_add(info.rows);
            for i in table.indexes.ids() {
                if let (Some(true), Some(ix)) =
                    (b.index.get(i as usize), s.indexes().get(i as usize))
                {
                    let room = index_room(ix, info.rows, info.bytes);
                    left.bytes = left.bytes.saturating_add(room);
                }
            }
        }
        Ok(left)
    }

    /// Its program's digest, which the ledger records: the one it runs,
    /// or an imported version's, run where it was exported; zeros for
    /// none.
    pub fn program(&self) -> &[u8; 32] {
        self.build.as_ref().map_or(&self.ran, |b| &b.program_digest)
    }

    /// The version and digest of the catalog it was prepared from,
    /// none for a first version.
    pub fn base(&self) -> Option<(u64, &[u8; 32])> {
        self.base.as_ref().map(|b| (b.version, &b.digest))
    }
}

/// What a migration builds and runs, from classify's maps: `kept`
/// marks the old indexes the new schema continues, `c` is the new
/// catalog and `first_tree` the first tree it creates.
#[allow(clippy::too_many_arguments)]
fn plan_build(
    old: &Catalog,
    old_s: &Schema<'_>,
    new: &Schema<'_>,
    m: &Maps,
    kept: &[bool],
    c: &Catalog,
    first_tree: u32,
    budget: &Budget,
) -> Result<Build, CatalogError> {
    let bad = CatalogError::Mismatch("a map classify did not produce");
    let nt = new.tables().len();
    let mut b = Build {
        index: filled(budget, new.indexes().len(), false)?,
        check: filled(budget, new.checks().len(), false)?,
        fk: filled(budget, new.foreign_keys().len(), false)?,
        pass: filled(budget, nt, false)?,
        frozen: filled(budget, nt, false)?,
        old_format: filled(budget, nt, 0)?,
        program: BudgetVec::new(budget).map_err(|_| ALLOC)?,
        program_digest: program_digest(new),
        first_tree,
    };
    let existing = |t: u32| m.tables.get(t as usize).is_some_and(|&o| o != NEW);
    for (ti, t) in new.tables().iter().enumerate() {
        let o = *m.tables.get(ti).ok_or(bad)?;
        let here = o != NEW;
        *b.old_format.get_mut(ti).ok_or(bad)? = if here {
            *old.formats.get(o as usize).ok_or(bad)?
        } else {
            *c.formats.get(ti).ok_or(bad)?
        };
        if here {
            // The program writes under the new schema: a table the
            // active schema holds to more than it, an index the new
            // one drops or changes, a check, or a foreign key it drops
            // or changes as child or parent, the program leaves alone,
            // so a cancel leaves the active schema's rules held.
            let ot = old_s.tables().get(o as usize).ok_or(bad)?;
            let lost_index = ot
                .indexes
                .ids()
                .any(|oi| !kept.get(oi as usize).copied().unwrap_or(false));
            let lost_check = ot.checks.ids().any(|ok| !m.checks.contains(&ok));
            let lost_fk = old_s.tables().iter().enumerate().any(|(oc, child)| {
                child.foreign.ids().any(|of| {
                    let gone = !m.foreign.contains(&of);
                    let parent = old_s.foreign_keys().get(of as usize).map(|fk| fk.table);
                    gone && (oc == o as usize || parent == Some(o))
                })
            });
            *b.frozen.get_mut(ti).ok_or(bad)? = lost_index || lost_check || lost_fk;
        }
        let mut pass = false;
        for i in t.indexes.ids() {
            if here && m.indexes.get(i as usize) == Some(&NEW) {
                *b.index.get_mut(i as usize).ok_or(bad)? = true;
                pass = true;
            }
        }
        for k in t.checks.ids() {
            if here && m.checks.get(k as usize) == Some(&NEW) {
                *b.check.get_mut(k as usize).ok_or(bad)? = true;
                pass = true;
            }
        }
        for f in t.foreign.ids() {
            if m.foreign.get(f as usize) != Some(&NEW) {
                continue;
            }
            let parent = new.foreign_keys().get(f as usize).ok_or(bad)?.table;
            if here || existing(parent) {
                *b.fk.get_mut(f as usize).ok_or(bad)? = true;
                pass |= here;
            }
        }
        *b.pass.get_mut(ti).ok_or(bad)? = pass;
    }
    let n = new.statements().iter().filter(|st| st.migration).count();
    b.program = td_alloc::BudgetVec::with_capacity(budget, n).map_err(|_| ALLOC)?;
    for (i, st) in new.statements().iter().enumerate() {
        if st.migration {
            let i = u16::try_from(i).map_err(|_| bad)?;
            b.program.try_push(i).map_err(|_| ALLOC)?;
        }
    }
    Ok(b)
}

const TREES: CatalogError = CatalogError::Ids("tree ids past u32");

/// What an activation needs of the catalog a migration was prepared
/// from: the head it must still find, and the chunks and trees past
/// it.
#[derive(Clone, Copy, Debug)]
struct Base {
    version: u64,
    digest: [u8; 32],
    source_len: usize,
    map_len: usize,
    next_tree: u32,
}

fn owns(kind: IndexKind) -> u8 {
    if kind == IndexKind::Trigram {
        TRIGRAM_TREES as u8
    } else {
        1
    }
}

fn take_role(next: &mut u16) -> Result<u16, CatalogError> {
    let id = *next;
    if id == 0 || id == ADMIN_ROLE {
        return Err(CatalogError::Ids("role ids"));
    }
    *next = id + 1;
    Ok(id)
}

fn take_statement(next: &mut u32) -> Result<u32, CatalogError> {
    let id = *next;
    *next = id
        .checked_add(1)
        .ok_or(CatalogError::Ids("statement ids"))?;
    Ok(id)
}

/// A pending migration as the store records it (DESIGN.md §15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pending {
    pub version: u64,
    pub digest: [u8; 32],
    /// Its program's commands, and those committed.
    pub program: u16,
    pub program_done: u16,
    /// The first tree it created.
    pub first_tree: u32,
    /// The first violation it met, which failed it.
    pub failed: Option<Violation>,
}

impl Pending {
    /// The migration `snap` has pending, its source copied into
    /// `source`; `None` if none is.
    pub fn read<S: Storage, C: Clock>(
        snap: &Snapshot<'_, S, C>,
        source: &mut BudgetVec<u8>,
    ) -> Result<Option<Self>, CatalogError> {
        if snap.tree_info(CATALOG)?.is_none() {
            return Err(CatalogError::Absent);
        }
        let head = snap
            .get(CATALOG, &HEAD, Head::decode)?
            .ok_or(CatalogError::Corrupt("no catalog head"))??;
        if head.pending == [0; 32] {
            return Ok(None);
        }
        let bad = CatalogError::Corrupt("a pending migration's record");
        let rec = snap
            .get(CATALOG, &PENDING, Record::decode)?
            .flatten()
            .ok_or(bad)?;
        if rec.digest != head.pending || rec.source_len as usize > td_db_client::schema::SOURCE_MAX
        {
            return Err(bad);
        }
        source.clear();
        read_chunks(snap, PENDING_SOURCE, rec.source_len as usize, &mut |b| {
            source.try_extend_from_slice(b).map_err(|_| ALLOC)
        })?;
        if digest(source) != rec.digest {
            return Err(CatalogError::Corrupt("the pending source's digest"));
        }
        Ok(Some(Self {
            version: rec.version,
            digest: rec.digest,
            program: rec.program,
            program_done: head.program,
            first_tree: rec.first_tree,
            failed: rec.failed,
        }))
    }
}

/// [`Activation::request`]'s and [`Begin::request`]'s length.
pub const REQUEST_LEN: usize = 1 + 8 + 32 + 32 + 32;

/// A migration's request bytes, which its digest covers: a tag, the new
/// version, its source's digest, the program's and the base source's
/// (zeros for a first version).
fn request(tag: u8, next: &Prepared) -> [u8; REQUEST_LEN] {
    let mut r = [0u8; REQUEST_LEN];
    let n = &next.catalog;
    let _ = put(&mut r, 0, &[tag]);
    let _ = put(&mut r, 1, &n.version.to_be_bytes());
    let _ = put(&mut r, 9, &n.digest);
    let _ = put(&mut r, 41, next.program());
    if let Some(b) = next.base {
        let _ = put(&mut r, 73, &b.digest);
    }
    r
}

/// Begin (DESIGN.md §15): the transaction that makes a prepared
/// migration with builds or a program pending. It checks the head is
/// still the one it was prepared from with nothing pending, creates
/// every tree the migration adds (new tables' and new indexes'), stores
/// the new source and the pending record, and marks the head pending
/// with the new source's digest, its tree ids taken. From its commit
/// the writer maintains the builds for every write, build steps and the
/// program run, and only an activation or a [`Cancel`] ends it. Run it
/// as the admin's, like an [`Activation`].
pub struct Begin<'a> {
    pub next: &'a Prepared,
    /// The new source, whose digest the prepared catalog holds.
    pub source: &'a [u8],
}

impl Begin<'_> {
    pub fn request(&self) -> [u8; REQUEST_LEN] {
        request(0xB6, self.next)
    }
}

impl Program for Begin<'_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let next = &self.next.catalog;
        let (Some(b), Some(build)) = (self.next.base, &self.next.build) else {
            return Err(Error::Invalid("a migration with nothing to build or run").into());
        };
        if digest(self.source) != next.digest {
            return Err(Error::Invalid("the source is not the prepared one's").into());
        }
        let head = Head::get(tx)?;
        if head.pending != [0; 32] {
            return Err(Error::Invalid("another migration is pending").into());
        }
        if head.version != b.version || head.digest != b.digest || head.next_tree != b.next_tree {
            return Err(Stop::Abort(Abort::SchemaChanged));
        }
        for (t, kind) in next.trees() {
            if t >= build.first_tree {
                tx.tree_new(t, kind)?;
            }
        }
        write_chunks(tx, PENDING_SOURCE, self.source, 0)?;
        let rec = Record {
            version: next.version,
            digest: next.digest,
            source_len: next.source_len,
            first_tree: build.first_tree,
            program: build.program_len(),
            built: false,
            failed: None,
        };
        rec.store(tx)?;
        let h = Head {
            next_tree: next.next_tree,
            pending: next.digest,
            program: 0,
            ..head
        };
        tx.put(Write::Entry, CATALOG, &HEAD, &h.encode())?;
        tx.result(&next.version.to_le_bytes())
    }
}

/// Cancel (DESIGN.md §15): the transaction that ends a pending
/// migration without activating it, failed or abandoned. It drops every
/// tree the migration created, deletes its source, record and passes'
/// progress, and clears the head's pending digest; the tree ids stay
/// taken. What its program committed to existing tables stays. Run it
/// as the admin's, like an [`Activation`]. The trees it drops are the
/// record's, which must lie past every tree of `active`, the store's
/// catalog, and from the first user tree: a damaged record is refused,
/// `Invalid`, nothing dropped.
pub struct Cancel<'a> {
    /// The digest of the pending migration's source.
    pub digest: [u8; 32],
    pub active: &'a Catalog,
}

impl Cancel<'_> {
    pub fn request(&self) -> [u8; 33] {
        let mut r = [0u8; 33];
        let _ = put(&mut r, 0, &[0xCA]);
        let _ = put(&mut r, 1, &self.digest);
        r
    }
}

impl Program for Cancel<'_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let head = Head::get(tx)?;
        if head.version != self.active.version || head.digest != self.active.digest {
            return Err(Stop::Abort(Abort::SchemaChanged));
        }
        if head.pending == [0; 32] || head.pending != self.digest {
            return Err(Error::Invalid("no such migration is pending").into());
        }
        let rec = Record::get(tx)?;
        if rec.digest != self.digest {
            return Err(Error::Invalid("a pending record of another migration").into());
        }
        let highest = self.active.trees().map(|(t, _)| t).max().unwrap_or(0);
        if rec.first_tree < FIRST_USER_TREE
            || rec.first_tree <= highest
            || rec.first_tree > head.next_tree
        {
            return Err(Error::Invalid("a pending record's trees are the active schema's").into());
        }
        for t in rec.first_tree..head.next_tree {
            tx.tree_drop(t)?;
        }
        write_chunks(tx, PENDING_SOURCE, &[], rec.source_len as usize)?;
        delete_passes(tx)?;
        tx.delete(Write::Entry, CATALOG, &PENDING)?;
        let h = Head {
            pending: [0; 32],
            program: 0,
            ..head
        };
        tx.put(Write::Entry, CATALOG, &HEAD, &h.encode())?;
        tx.result(&head.version.to_le_bytes())
    }
}

/// Delete every pass's row.
fn delete_passes(tx: &mut Tx<'_>) -> Result<(), Stop> {
    let mut c = tx.cursor(
        CATALOG,
        Direction::Forward,
        Start::Included(&[PASS]),
        Start::Excluded(&[PASS + 1]),
    )?;
    let r = (|| loop {
        let mut k = [0u8; 5];
        let got = tx.next(&mut c, |key, _| {
            (key.len() == k.len()).then(|| k.copy_from_slice(key))
        })?;
        match got {
            None => return Ok(()),
            Some(Some(())) => tx.delete(Write::Entry, CATALOG, &k)?,
            Some(None) => return Err(Error::Invalid("a pass row's key").into()),
        }
    })();
    tx.close(c);
    r
}

/// Activate (DESIGN.md §15): the one transaction that makes a prepared
/// catalog the store's. It checks the head is still the one the
/// migration was prepared from (a store with none, for a first
/// version), and for a begun migration that it is pending, its program
/// has run, no violation failed it and every pass is done; it refuses
/// otherwise, `Invalid`, nothing applied. It drops removed and changed
/// indexes' trees, creates the new trees (a begun migration created
/// them), writes the source, the map and the head, deletes what Begin
/// recorded, appends the ledger row with the program's digest, its
/// epoch the transaction's own, and answers the new version. Run it as
/// a [`TxnRequest`](td_db::engine::TxnRequest) under [`ADMIN_ROLE`]
/// with an operation id, its request [`Activation::request`], so that
/// an uncertain activation is resolved by `Resolve`.
pub struct Activation<'a> {
    pub next: &'a Prepared,
    /// The new source, whose digest the prepared catalog holds.
    pub source: &'a [u8],
}

impl Activation<'_> {
    /// The request's canonical bytes, which its digest covers: the new
    /// version, its source's digest, the program's and the base
    /// source's (zeros for a first version).
    pub fn request(&self) -> [u8; REQUEST_LEN] {
        request(0xAC, self.next)
    }
}

impl Program for Activation<'_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let next = &self.next.catalog;
        if digest(self.source) != next.digest {
            return Err(Error::Invalid("the source is not the prepared one's").into());
        }
        let (old_len, old_map, first_new) = match self.next.base {
            Some(b) => {
                let head = Head::get(tx)?;
                if head.version != b.version || head.digest != b.digest {
                    return Err(Stop::Abort(Abort::SchemaChanged));
                }
                match &self.next.build {
                    Some(build) => {
                        if head.pending != next.digest {
                            return Err(Error::Invalid("the migration is not begun").into());
                        }
                        // Begun from this preparation: its trees, no
                        // other's of the same source after a cancel.
                        if head.next_tree != next.next_tree {
                            return Err(Stop::Abort(Abort::SchemaChanged));
                        }
                        ready(tx, self.next, build, head.program)?;
                        // Begin created the new trees.
                        (b.source_len, b.map_len, u32::MAX)
                    }
                    None if head.pending != [0; 32] => {
                        return Err(Error::Invalid("another migration is pending").into());
                    }
                    // Trees taken since it was prepared, by a cancelled
                    // migration: its new trees' ids would be theirs.
                    None if head.next_tree != b.next_tree => {
                        return Err(Stop::Abort(Abort::SchemaChanged));
                    }
                    None => (b.source_len, b.map_len, b.next_tree),
                }
            }
            None => {
                tx.tree_new(CATALOG, KIND_CATALOG)?;
                tx.tree_new(SCHEMA_LEDGER, KIND_LEDGER)?;
                (0, 0, FIRST_USER_TREE)
            }
        };
        for &t in self.next.drops.iter() {
            tx.tree_drop(t)?;
        }
        for (t, kind) in next.trees() {
            if t >= first_new {
                tx.tree_new(t, kind)?;
            }
        }
        write_chunks(tx, SOURCE, self.source, old_len)?;
        write_chunks(tx, MAP, &self.next.map, old_map)?;
        let head = Head {
            map_len: u32::try_from(self.next.map.len()).map_err(|_| Error::Invalid("map"))?,
            ..next.head()
        };
        tx.put(Write::Entry, CATALOG, &HEAD, &head.encode())?;
        let row = LedgerRow {
            version: next.version,
            source: next.digest,
            program: *self.next.program(),
            store_epoch: tx.store_epoch(),
            commit_seq: tx.commit_seq(),
            now_ms: tx.now_ms(),
            next_role: next.next_role,
            next_statement: next.next_statement,
        };
        let key = next.version.to_be_bytes();
        if tx.get(SCHEMA_LEDGER, &key, |_| ())?.is_some() {
            return Err(Error::Invalid("the ledger holds this version").into());
        }
        tx.put(Write::Entry, SCHEMA_LEDGER, &key, &row.encode())?;
        tx.result(&next.version.to_le_bytes())
    }
}

/// Refuse a begun migration that is not ready to activate: its program
/// not run whole, a violation recorded, a pass not done. Then delete
/// what Begin recorded.
fn ready(tx: &mut Tx<'_>, next: &Prepared, build: &Build, program: u16) -> Result<(), Stop> {
    if program != build.program_len() {
        return Err(Error::Invalid("the migration's program has not run").into());
    }
    let rec = Record::get(tx)?;
    if rec.first_tree != build.first_tree {
        return Err(Stop::Abort(Abort::SchemaChanged));
    }
    if rec.failed.is_some() {
        return Err(Error::Invalid("the migration failed: cancel it").into());
    }
    if !rec.built {
        return Err(Error::Invalid("a build is pending").into());
    }
    for t in build.pass_tables() {
        let tree = *next
            .catalog
            .tables
            .get(t as usize)
            .ok_or(Error::Invalid("a pass of no table"))?;
        tx.delete(Write::Entry, CATALOG, &pass_key(tree))?;
    }
    write_chunks(tx, PENDING_SOURCE, &[], rec.source_len as usize)?;
    tx.delete(Write::Entry, CATALOG, &PENDING)
}

/// Put `bytes` as `kind`'s chunks, deleting those of an `old` length
/// past them.
fn write_chunks(tx: &mut Tx<'_>, kind: u8, bytes: &[u8], old: usize) -> Result<(), Stop> {
    let bad = Error::Invalid("chunk count");
    let n = chunks(bytes.len());
    for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
        let k = chunk_key(kind, u32::try_from(i).map_err(|_| bad)?);
        tx.put(Write::Entry, CATALOG, &k, chunk)?;
    }
    for i in n..chunks(old) {
        let k = chunk_key(kind, u32::try_from(i).map_err(|_| bad)?);
        tx.delete(Write::Entry, CATALOG, &k)?;
    }
    Ok(())
}
