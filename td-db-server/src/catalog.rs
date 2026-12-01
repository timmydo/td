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
use td_db::db::Snapshot;
use td_db::engine::{Abort, CATALOG, FIRST_USER_TREE, SCHEMA_LEDGER};
use td_db::error::Error;
use td_db::io::{Clock, Storage};
use td_db::txn::{Program, Stop, Tx, Write};
use td_db::types::{Type, Value};
use td_db_client::schema::migrate::{self, Changes, Map, Refused, NEW};
use td_db_client::schema::{ExprKind, IndexKind, Schema};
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
/// ```
pub const HEAD_LEN: usize = 60;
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
        v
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
    fn encode(&self) -> [u8; LEDGER_LEN] {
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

    fn decode(version: u64, v: &[u8]) -> Option<Self> {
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
            let mut last = 0;
            for c in t.columns.ids() {
                let since = *self.since.get(c as usize).ok_or(mismatch)?;
                if since > format || since < last {
                    return Err(CatalogError::Corrupt("a column's row format"));
                }
                last = since;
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
/// does: the map's bytes, and the trees removed indexes leave.
pub struct Prepared {
    /// The catalog it was prepared from, none for a first version.
    base: Option<Base>,
    catalog: Catalog,
    changes: Changes,
    map: BudgetVec<u8>,
    drops: BudgetVec<u32>,
}

/// The SHA-256 of a schema's source.
pub fn digest(source: &[u8]) -> [u8; 32] {
    Sha256::digest(source)
}

impl Prepared {
    /// A new store's catalog for `s`, its first version: every table's
    /// tree, then every index's, from the first user tree; role and
    /// statement ids from 1 in declaration order.
    pub fn first(s: &Schema<'_>, budget: &Budget) -> Result<Self, CatalogError> {
        if s.version() == 0 {
            return Err(CatalogError::Mismatch(
                "a store's first version is 1 or more",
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
        };
        let counts = [
            s.tables().len(),
            s.columns().len(),
            s.indexes().len(),
            s.roles().len(),
            s.statements().len(),
        ];
        let mut c = Catalog::empty(&head, counts, budget)?;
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
            budget,
        )
    }

    /// Prepare (DESIGN.md §15): `new`, validated, classified against
    /// `old`, the store's active catalog, and `old_s`, its schema. A
    /// table, index and column the old has keeps its tree and format;
    /// a role or statement keeps its id by name; what is new takes the
    /// next tree or id, and a removed one's is never taken again. A
    /// table gaining columns takes the next row format, which adds them.
    pub fn next(
        old: &Catalog,
        old_s: &Schema<'_>,
        new: &Schema<'_>,
        budget: &Budget,
    ) -> Result<Self, CatalogError> {
        if !old.bound_to(old_s) {
            return Err(CatalogError::Mismatch("the catalog is another schema's"));
        }
        let mut tmap = filled(budget, new.tables().len(), NEW)?;
        let mut imap = filled(budget, new.indexes().len(), NEW)?;
        let mut cmap = filled(budget, new.columns().len(), NEW)?;
        let changes = migrate::classify(
            old_s,
            &old.since,
            new,
            Map {
                tables: &mut tmap,
                indexes: &mut imap,
                columns: &mut cmap,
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
            next_tree: old.next_tree,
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
            let o = *tmap.get(ti).ok_or(bad)?;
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
                    .any(|col| cmap.get(col as usize) == Some(&NEW));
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
                let oc = *cmap.get(col as usize).ok_or(bad)?;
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
            let o = *imap.get(ii).ok_or(bad)?;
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
        // The trees of indexes the new source lacks.
        let mut kept = filled(budget, old.indexes.len(), false)?;
        for &o in imap.iter().filter(|&&o| o != NEW) {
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
        drop((tmap, imap, cmap, kept));
        let base = Base {
            version: old.version,
            digest: old.digest,
            source_len: old.source_len as usize,
            map_len: old.map_len(),
            next_tree: old.next_tree,
        };
        Self::finish(Some(base), c, new, changes, drops, budget)
    }

    fn finish(
        base: Option<Base>,
        mut c: Catalog,
        s: &Schema<'_>,
        changes: Changes,
        drops: BudgetVec<u32>,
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

    /// The instant differences it makes.
    pub fn changes(&self) -> Changes {
        self.changes
    }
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

/// Activate (DESIGN.md §15): the one transaction that makes a prepared
/// catalog the store's. It checks the head is still the one the
/// migration was prepared from (a store with none, for a first
/// version), drops removed indexes' trees, creates the new trees,
/// writes the source, the map and the head, appends the ledger row,
/// its epoch the transaction's own, and answers the new version. Run
/// it as a [`TxnRequest`](td_db::engine::TxnRequest) under
/// [`ADMIN_ROLE`] with an operation id, its request
/// [`Activation::request`], so that an uncertain activation is
/// resolved by `Resolve`.
pub struct Activation<'a> {
    pub next: &'a Prepared,
    /// The new source, whose digest the prepared catalog holds.
    pub source: &'a [u8],
    /// The migration program's SHA-256; zeros for none.
    pub program: [u8; 32],
}

/// [`Activation::request`]'s length.
pub const REQUEST_LEN: usize = 1 + 8 + 32 + 32 + 32;

impl Activation<'_> {
    /// The request's canonical bytes, which its digest covers: the new
    /// version, its source's digest, the program's and the base
    /// source's (zeros for a first version).
    pub fn request(&self) -> [u8; REQUEST_LEN] {
        let mut r = [0u8; REQUEST_LEN];
        let n = &self.next.catalog;
        let _ = put(&mut r, 0, &[0xAC]);
        let _ = put(&mut r, 1, &n.version.to_be_bytes());
        let _ = put(&mut r, 9, &n.digest);
        let _ = put(&mut r, 41, &self.program);
        if let Some(b) = self.next.base {
            let _ = put(&mut r, 73, &b.digest);
        }
        r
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
                let current = tx.get(CATALOG, &HEAD, |v| head_is(v, b.version, &b.digest))?;
                if current != Some(true) {
                    return Err(Stop::Abort(Abort::SchemaChanged));
                }
                (b.source_len, b.map_len, b.next_tree)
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
            program: self.program,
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
