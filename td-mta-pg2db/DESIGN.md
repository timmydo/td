# td-mta-pg2db

An offline converter: td-mta's PostgreSQL store, at exactly the schema
td-mta-schema maps (`td_mta_schema::SOURCE_VERSION`, 46), into a td-db
logical export (td-db `DESIGN.md` section 17), from which
`td-db-server import` builds the store td-mta will serve from. It is a
tool of the migration, not a second backend: it writes no mail, serves
nothing, and td-mta neither depends on it nor is depended on by it.
td-mta-schema's `map.rs` is the mapping; this document is how the
converter applies it and how its result is checked.

## Commands

```text
td-mta-pg2db convert --socket FILE --user NAME --database NAME
                     --password-file FILE --out FILE [--memory MIB]
td-mta-pg2db compare --socket FILE --user NAME --database NAME
                     --password-file FILE --store FILE [--memory MIB]
```

`--socket` is the PostgreSQL Unix socket file itself; the login is SCRAM
(td-postgres offers nothing else). The password file holds the password,
at most 4 KiB, one trailing newline dropped. `--memory` bounds the
process's td-alloc budget (default 1 GiB).

`convert` writes a new file (created exclusively, mode 0600) and ends
its PostgreSQL session before syncing the file and its directory; it
removes the file on any failure, the session's end included, so an
export that exists is whole. It prints each table's row count, the
blob count and bytes, and the export's state digest and SHA-256.

`compare` takes a store no server serves, typically the one `import`
just built, and exits non-zero naming the first difference.

## The source

The store is read in one `REPEATABLE READ READ ONLY` transaction, so
every statement of a run sees one snapshot; the session sets
`search_path` to `pg_catalog` and no timeouts. The source must be
quiescent for the result to be the store td-mta last wrote: a fenced
primary (td-mta-deploy's writer fence) or a restored copy. The snapshot
makes a run self-consistent either way.

Before reading rows, convert holds the store to the mapping:

- `td_mta.schema_migrations` holds versions 1 to 46 exactly, each with
  the SHA-256 td-mta records for its migration (`ledger::CHECKSUMS`,
  which the PostgreSQL test recomputes from td-mta's migrations as
  `postgres_schema.rs` lists them), under one store epoch. Another
  version, a changed migration or a second epoch is refused.
- Every column `map.rs` names exists with the PostgreSQL type the
  mapping expects, and no table carries a column the mapping does not
  account for (`plan::check_source`).
- The database encoding is UTF8.

`td_mta_service` (`material_bindings`, `certificate_bindings`) is made
by td-mta-deploy, not the migrations. When the schema is absent (as
td-mta tells, `to_regnamespace`) those two tables convert empty and
convert says so; a schema present without them is refused as
incomplete. A table of no columns is held to the mapping like any
other.

The converter checks all six column names and types of
`td_mta.route_owner_receipts`. It omits their rows from the export
and comparison. They resolve an uncertain lease grant for the
PostgreSQL claimant, which must stop at the writer fence. The
`route_owners` rows still carry owner, generation, lease and clock.
After import, a claimant resends its exact transaction with the same
role, nonzero operation, epoch, expires_ms and canonical calls to
recover the grant from td-db. To settle without retrying, or past
expiry, use Resolve with that role, operation, epoch and expiry.
A prior grant does not establish that the lease is still current.

## The export

convert writes through `td_db::export::Encoder`, td-db's one writer of
the format, which the server's own export also uses. Its header:

- `store_id` and `store_epoch` are SHA-256 derivations of the
  PostgreSQL store epoch with fixed tags (`ledger::identity`). The
  imported store takes a fresh epoch of its own, so every earlier
  operation id resolves as forgotten, as td-db's import intends.
- `commit_seq` and `now_ms` are 0: PostgreSQL has neither. The new
  store's clock floor is then the wall clock at import.
- The version and source digest are those of `td_mta_schema::SCHEMA`,
  which the export also carries; one ledger row, the row a store
  created at that version holds (`LedgerRow::encode`, with the
  schema's program digest and next role and statement ids).

Nothing else in the stream depends on when or how often it is made, so
one PostgreSQL state converts to the same bytes every time
(verified by the integration test).

### Two passes

The encoder needs the state digest in the header before the first row
and refuses at the blobs' end a stream whose digest differs, so convert
reads the snapshot twice:

1. The digest pass computes every row's canonical bytes and the state
   digest over them, and gathers every blob a value names: its SHA-256
   id from its bytes, its length, and where its bytes are found again
   (plan table, column and the row's key, at most 32 bytes). The blob
   list is then sorted by id, references counted, an id of two lengths
   refused, and of the values naming one id the least locator kept, so
   the write pass reads the same place every run.
2. The write pass encodes the same rows, then each blob's bytes in id
   order, read again from where the locator says and required to hash
   to the id and be its length.

A body read again whose bytes changed between passes, or rows that
differ between passes, stop the conversion: the first as a blob error,
the second as the encoder's state mismatch.

### Rows

Tables are written in byte order of their td-db names; rows in td-db key
order. Each statement orders by the key with text compared bytewise
(`COLLATE "C"`), and convert holds every key strictly above the last in
td-db's own key encoding, so a collation or ordering mistake is a
refusal, never a misordered export.

Each column follows its `map.rs` transform:

- `Same`: bytea, text and boolean unchanged.
- `Seq`: an 8-byte bytea big-endian to `u64`; another length is refused.
- `Int(w)`: refused below 0 or above `w`'s maximum.
- `Bool`: 0 or 1; anything else is refused.
- `Time`: bigint milliseconds unchanged.
- `Timestamptz`: PostgreSQL computes the exact microseconds since the
  epoch (`extract('epoch', …)`, numeric); convert rounds up to the
  millisecond, so a lease never ends earlier than it did.
- `ToBlob`: the value's bytes (text as its UTF-8) become a blob;
  `ToBlobOrNull` makes an empty value null.
- `Chunks`: the chunk rows of the parent's key in ordinal order. The
  ordinals run 0, 1, ... without a gap, each chunk is 1 to 65,536
  bytes, and their total is the row's `length`. For `blobs`, the
  concatenation's SHA-256 must equal `blobs.digest`; a mismatch is
  corruption in PostgreSQL and stops the conversion. `config_versions`
  and `config_materials` carry a `checksum` that is not a plain SHA-256
  of the content, so they are held to their length only, as `map.rs`
  states.
- `SourceRef`: `imports.source_ref`, SHA-256 of
  `map::source_ref_preimage(source_account, source_object)`. The
  statement orders by the same hash computed in SQL; convert holds the
  Rust-computed values ascending.
- `Elements`: `blob_summary_fields`, one row a `blob_summaries.fields`
  element, its 0-based place the ordinal.
- Collapsed: `store_identity`, the ledger's rows collapsed to one, which
  must agree.

### Derived tables

`mailbox_threads` and `mailbox_counts` have no PostgreSQL table; td-mta
computed them at each read (MAILBOXES in `postgres_mailboxes.rs`). They
are computed from the memberships, joined with their emails' threads and
the `$seen` and `$draft` keywords, streamed in (account, mailbox,
thread) order (`derived::Tally`), by `map::DERIVED`'s rules:

- one `mailbox_threads` row per (account, mailbox, thread): `total` the
  memberships, `unread` those whose email has neither `$seen` nor
  `$draft`;
- one `mailbox_counts` row per mailbox with a `mailbox_threads` row:
  `total` and `unread` their sums, `threads` their count,
  `unread_threads` the count with `unread` above 0. A mailbox with no
  membership has no row, which Mailbox/get reads as zeros.

A membership without its email, input out of order, or a count past
`u32` is refused, never clamped: td-mta's decrements require the rows
exact.

## Verification

1. `td-db-server verify-export` reads the export with td-db's reader:
   framing, links, packing, data split, references, index, trailer, the
   state digest and the ledger row against the carried source.
2. `td-db-server import` builds the store through its ordinary insert
   path, checking every key, constraint and index, and requires the
   state it built to be the header's; `td-db-server verify` audits the
   result. A second convert of the same source must produce the same
   bytes (`cmp`).
3. Every body is held to `blobs.digest` and its length in the digest
   pass, and every blob's bytes to its id in the write pass.
4. `compare`, a second code path. It opens PostgreSQL and holds its
   ledger first, then reads the store back through td-db-server's own
   exporter (`logical::export_store`, to a scratch file beside the
   store named for the process, created exclusively and removed
   afterwards only if this run made it) and td-db's reader, the store's
   schema required to be td-mta-schema's.
   PostgreSQL is read through `compare::QUERIES`, one statement per
   td-db table written apart from the mapping walk: PostgreSQL itself
   does each transform (a blob as `sha256` of its value or of its
   chunks' `string_agg`, a flag as a boolean, a lease as
   `ceil(extract(epoch) * 1000)`, the imports key hashed, summary
   fields by `unnest WITH ORDINALITY`). Each value is decoded by the
   td-db column's type alone and compared with the store's. The counts
   of tables and rows are printed, and the first difference names the
   table, row, column and both values.

   `mailbox_counts` is compared with MAILBOXES' own `counts`
   aggregates and joins (the PostgreSQL test holds `COUNTS_SQL` to the
   text in `postgres_mailboxes.rs`), grouped by account and mailbox
   instead of one account's selected mailboxes, and without its
   read-time `valid` column, which needs a snapshot's sequence no
   stored row carries. `mailbox_threads` is compared with the same
   joins grouped by thread. So the counters are checked against what
   td-mta computed, not against the converter's own rules.

## Memory

The converter's own allocations are under one td-alloc budget
(`--memory`): the schema parse, its plans and what the first version's
catalog fixes (the catalog itself dropped before the rows are read),
the frame, row and statement buffers (under 1 MiB, each taken once a
pass and reused), a 1 MiB write buffer, and the blob list at 88 bytes
a blob value until it is settled to one entry an id. td-postgres holds
a result under its own session limits (`source::LIMITS`: at most
256 MiB a result, a cursor batch being one), outside `--memory`, and
compare's read-back runs td-db-server's own exporter under that
exporter's budget (`logical::EXPORT_BUDGET`), outside it too. A body
is streamed a page of 64 chunks at a time and never held whole.

## Tests

- Unit tests (`src/tests/`): the plan covers every td-db table once in
  export order with key-ordered statements; every body reads its chunks
  by its row's key; one well-formed checksum for each of the 46
  migrations; the identity derivation; the derived counters at their
  boundaries (no membership, `$seen` and `$draft`, one thread in two
  mailboxes, two accounts sharing ids, disorder, a count at and past
  the limit); integer narrowing and lease rounding at their edges; blob
  settling; compare's statements cover every table.
- `tests/postgres.rs`, ignored by default and run by the post-landing
  `pg2db-integration` step (`INTEGRATION.md`): a PostgreSQL 17 cluster
  made with td-mta's own migrations (applied and recorded as td-mta's
  `initialize` does) and service schema, seeded by `tests/seed.sql`
  with every transform and the counters' boundaries. It converts twice
  and requires identical bytes, adds PostgreSQL claim receipts and
  requires the same export digest, verifies, imports, compares, then
  removes a membership (compare names `mailbox_counts` first), corrupts
  a body chunk in place (convert refuses and leaves no file), drops
  the service schema (its two tables convert empty, convert says so,
  and the import of that export compares the same), makes an empty
  service schema and then a stray table of no columns (convert refuses
  each), and drops ledger version 46 (convert refuses). Driving the
  td-mta executable would tie this crate's tests to td-mta's; the
  store is made through td-mta's SQL instead.
- What needs td-mta's own sources is checked there too, from the
  directory the step names in `TD_MTA_PG2DB_SOURCES` (td-mta's `src`, a
  relative path taken from this crate's directory): the migrations are
  read as `postgres_schema.rs`'s MIGRATIONS lists them and held to
  `ledger::CHECKSUMS`, and `COUNTS_SQL` to MAILBOXES' aggregates and
  joins, each a contiguous block in both texts. This crate's sources
  never spell td-mta's directory, and its manifest never names td-mta:
  either would make it a reader of td-mta in `td-builder
  affected-checks`, and every td-mta change would select this crate's
  checks. A change to td-mta's migrations still does, through
  td-mta-schema, which reads them and which this crate depends on.

## Cutover

The converter assumes, and the cutover procedure must provide:

- td-mta stopped or fenced so that nothing writes during the snapshot,
  and the conversion of the final state, not an earlier one;
- the PostgreSQL ledger at version 46: an older store is upgraded by
  td-mta first, a newer one needs this crate and td-mta-schema moved
  with it;
- `td-db-server import` without `--schema` (the export carries
  td-mta-schema's source), then `verify` and `compare`; import leaves
  td-db's store barrier (td-db `DESIGN.md` section 17) set, which the
  operator clears before td-mta serves from it;
- the service bindings (`td_mta_service`) present when the deployment
  uses them, since their absence converts as empty.
