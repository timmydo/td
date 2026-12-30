# td-db — a bounded relational store

This file is the normative specification for the crates `td-db` (the
embeddable engine), `td-db-client` (the wire codec and the blocking
client a service links), `td-db-plan` (the statement planner),
`td-db-server` (the process that owns a store's file and serves it over
Unix sockets) and `td-db-types` (the column types, their worst-case
widths and the tallest tree, which the others share). Where code and
this document disagree, one of them is a bug. A change to a format,
limit, protocol message or invariant stated here amends this file in
the same landing.

Status: this is a target contract. A passage binds code from the landing
that implements it. td-forge and td-mta keep their stores in td-db;
`td-mta/SERVER.md` says how the mail server uses it.

To set up a server and use it from a program, start with `README.md`,
the operator's guide; it explains and links here, and this file stays
the contract.

## 1. Scope

td-db is a single-host relational store for td services: tens of GiB,
tens of connections to a few hundred, tens of writes per second, every
operation bounded in time, memory and I/O. Its first intended consumer is
td-mta; section 21 maps what td-mta uses.

All five depend only on sibling crates. Three are `no_std` libraries
(`td-std/DESIGN.md`): `td-db-types`, over `core` alone, on nothing,
holding the types and the borrowed `Value` both sides use;
`td-db-client` on `td-alloc` and `td-db-types`, holding the schema
parser, the wire codec and the client; and `td-db-plan` on those and
`td-db-client`. They take what they need of the system from their
caller: their storage as a `td_alloc::Budget` (section 10, "Memory");
for the client, the schema's SHA-256 (section 13, "Validation") and
the connection, behind its `Transport` trait (section 16, "Protocol"),
which its caller dials and checks with `td-fs` (section 16, "Roles").
The other two are std:
`td-db` on `td-alloc` (all growth), `td-primitives` (SHA-256) and
`td-db-types`; `td-db-server` on `td-db` and those, `td-db-client`
and `td-db-plan`. Its executor runs td-db-plan's plans on `td-db`'s
snapshots and transactions, over arguments as the wire codec decoded
them, and tags a query's continuation with
`td-primitives`' SHA-256 and HMAC under a key the server process draws
from its random source when it starts; its catalog (section 15) hashes
the schema source with the same SHA-256; the process adds `td-fs`.
td-db-client's schema module also classifies a migration's
differences (section 15), pure over two validated trees, so an admin
tool can run it offline. A
consumer such as td-mta depends on `td-db-client`, and `td-primitives`
for the digest, and never links the engine. Tests use `td_fs::TempDir`.
`td-db`, `td-db-client`, `td-db-plan` and `td-db-types` are
`#![forbid(unsafe_code)]`. `td-db-server` `deny`s it and carries exactly
one recorded surface, the btrfs no-copy-on-write file flag (section 3,
`unsafe/td-db-server.md`); section 20 states what evidence would justify
proposing any other. The external object copier also calls td-fs's
safe directory publication wrapper (section 17).

Not goals: ad-hoc SQL, a query optimizer, interactive write transactions,
multi-writer concurrency, network transports, multi-store servers,
at-rest encryption (the disk layer owns it), triggers, user functions,
JSON, analytic scans, automatic repair of damaged data.

## 2. Architecture in one page

| Concern | Decision |
| --- | --- |
| File | One preallocated file: superblocks, log ring, grid; it grows only by appended, synced zeros that a checkpoint then publishes |
| Unit | 8,192-byte blocks; 4,096-byte log sectors |
| Integrity | SHA-256 truncated to 128 bits on every block, log entry and pointer |
| Tables, indexes | Copy-on-write B+trees of immutable sealed pages |
| Durability | Logical tree-operation log, group commit, one `sync_data` per group |
| Checkpoint | Write new pages to free blocks, then flip a superblock pair |
| Concurrency | One writer thread; readers on pinned immutable roots |
| Writes | One-shot guarded transactions of declared commands; no client round trip inside |
| Uncertainty | Operation receipts are engine state; `Resolve` fences |
| Blobs | Content-addressed refcounted extents in the grid, written before commit |
| Queries | Declared, planned at migration, statically bounded |
| Execution | Row-at-a-time over fixed arenas |
| Memory | Everything allocated at open, the free set for the largest size the store may reach; nothing grows on a request path |
| Server | Thread per connection slot; one socket directory per role |
| Backup | Physical checkpoint image, log archive, canonical logical export |

The shape is LMDB's copy-on-write tree and reader table, with
TigerBeetle's fixed file, checksummed pointers, log ring, static
allocation and simulation testing, restricted to a declared workload as
neither is.

Rejected as a whole:

- **Write-ahead log with in-place pages (PostgreSQL, InnoDB, SQLite
  WAL).** Needs full-page images or a doublewrite buffer against torn
  pages, undo or versioned tuples plus vacuum for snapshots, and physical
  redo tied to page layout. Copy-on-write gives torn-write immunity and
  snapshots from one mechanism.
- **LSM tree (RocksDB, WiredTiger LSM, TigerBeetle's forest).** Optimizes
  write throughput td does not need; costs compaction scheduling, write
  stalls, read amplification and space bounds that are hard to state.
  Only the trigram index, whose write pattern demands it, has a
  two-level form (section 14).
- **Bε-tree.** Same trade at smaller scale; message buffers complicate
  the node format and the bound on a read.
- **mmap (LMDB's I/O path).** Safe Rust cannot map a file; and CIDR'22's
  objections hold: I/O errors arrive as signals, page faults stall
  threads without a deadline, eviction is not ours to bound.
- **Variable-size pages and pointer swizzling (LeanStore, Umbra).**
  They win when data far exceeds memory under high concurrency; here
  they would add unsafe-shaped machinery for no measured need.
- **Pure LMDB commit (no log; sync tree pages per commit).** A commit
  would write a root-to-leaf path per touched key and there would be no
  shippable change stream. The log makes a commit one sequential write
  and is the unit of archive and replication.

## 3. The store file

A store is one regular file, exclusively locked (`File::try_lock`) by the
process that opens it. Its size is set at creation and changes only by
growth: zeros appended and synced, then a checkpoint that publishes the
larger block count. Layout, in blocks of 8,192 bytes:

```text
block 0..3            superblock copies A0, B0, A1, B1
block 4..4+L/2        log ring copy A
block 4+L/2..4+L      log ring copy B; L is even
block 4+L..N          grid: tree pages, free-set pages, blob extents
```

A block address is a `u64` block index; 0 is null. A **pointer** is 24
bytes: address `u64` LE, then the 16-byte checksum of the block it names.
A page is trusted only when its checksum equals the one in the pointer
that led to it; the superblock anchors the chain. This detects lost and
misdirected writes as well as damage (ZFS, TigerBeetle).

Block size 8,192: with the 1,120-byte key limit a full internal node
holds at least 7 separators (eight 32-byte cell overheads plus seven
maximal suffixes fit the 8,144 bytes after the header), and with suffix
truncation typically hundreds. A midpoint split leaves each half at
least 3 and deletes may thin nodes further, so height 8 is a limit, not
a consequence: with maximal separators a tree reaches it at a few
thousand leaves, and a write that would grow it past 8 is refused
(section 8); a tree that filled a 1 TiB grid with leaves, 2^27 of
them, stays within it at an average internal fan-out of 15 (15^7 =
170,859,375), which a half-full node gives with separators of up to
239 bytes. A block is a whole number of 4 KiB device sectors. 4 KiB forces a key
limit near 500 bytes, below td-mta's thread-anchor key (a 16-byte
account, a 1,004-byte message id and its terminator, a 16-byte email id:
1,037 bytes, the same for its email index); 16 KiB or more multiplies
copy-on-write volume for no gain here.

Creation writes zeros over the whole file in 1 MiB writes, `sync_all`s
the file and its directory, then writes the first checkpoint. This is
what preallocation means with std alone. Compared with `fallocate` it is
slow (minutes at tens of GiB) and, like `fallocate`, it guarantees
nothing on a copy-on-write filesystem.

On btrfs, td's default, an overwrite of a copy-on-write file allocates
new extents and can fail with `ENOSPC` however full the store is.
`td-db-server create` therefore makes the file no-copy-on-write before
its first byte is written, since btrfs honours the flag only on an
empty file: `fstatfs` on the new descriptor; if `f_type` is
`BTRFS_SUPER_MAGIC`, `FS_IOC_GETFLAGS`, set `FS_NOCOW_FL`,
`FS_IOC_SETFLAGS`, then `FS_IOC_GETFLAGS` again and require the bit.
Any failure refuses creation and removes the empty file. Every open
repeats the `fstatfs` and the read-only check and refuses a btrfs store
without the bit. Other filesystems overwrite in place and are accepted
as they are. The flag also disables btrfs data checksums and
compression for the file, which td-db's own checksums replace; a btrfs
snapshot of the subvolume still makes the next write to each shared
extent copy once, so a store must not live in a subvolume that is
snapshotted while it serves. These four value-pinned calls are
`td-db-server`'s only local raw calls (`unsafe/td-db-server.md`).
Section 17 uses td-fs's existing safe rename operation, and the statistics
its safe `td_fs::space` for the disk's free room. The engine
receives an opened `File` and never makes these calls. A later `ENOSPC` is an
I/O failure (section 7).

`td-db-server create --store FILE [--size N] [--log N] [--schema
FILE]` makes the file with mode 0600 (`create_new`, never over an
existing one), locks it, runs the sequence above, writes the store and
its first checkpoint and syncs the directory. Given a schema source it
activates that source as the store's first version in the same run,
one activation from no catalog (section 15); without one the store
holds no catalog, every role's `Hello` is answered `SchemaChanged`,
and the admin prepares and activates a first version online (section
16). Bootstrapping at create keeps a freshly created store servable
without an admin step; the online path is the same `Prepare` and
`Activate` every later version takes.

The file never grows on a request path, and a store never shrinks.
Growth has two phases, both run by the engine on the writer's thread
between groups. The fill appends zeros toward a target in slices of at
most 8 MiB, smaller on a slow disk (section 16, "Growth"): each written
from the storage's size on, then `sync_all`ed under
the sync gate (section 7), and only then counted in the size. The
publish is a checkpoint whose superblock carries the larger block count
(section 6). Nothing writes zeros over a range the store counts, and
nothing in the engine or the server shortens the file.

Two rules make this sound. Every byte a storage holds is preallocated:
a storage's size is the selected superblock's block count, whatever the
file's length, and rises only by zeros written past it and synced. The
server's file layer reads the superblock copies, selects as an open
selects, and makes the storage at that count; a file shorter than it is
`Corrupt` ("store truncated"), and every open of the storage states the
count, which the engine compares with the superblock it selects before
anything else, so that a copy read for one and not the other is
selected and opened again, never taken for damage. What a file holds
past that size, left by a growth that did not finish, is not the
store's: nothing reads it, a start logs its length, and the next growth
writes zeros over it and syncs them like any other bytes it appends. It
is never cut, so a start that selected an older checkpoint because a
newer pair could not be read destroys nothing. And the free set's block
count rises only inside the checkpoint that makes it durable, so
nothing allocates, reserves or logs a block the durable superblock does
not count. A crash before that checkpoint's pair is durable leaves the
old count and a longer file; after it, the new count over bytes already
synced. Growth is not logged (section 5).

An append of zeros that the filesystem refuses for space (`ENOSPC`,
`EDQUOT`, `EFBIG`) is the one storage failure that is not fatal: it
lies past the storage's size, and the growth ends there with the store
live: up to three checkpoints publish what was filled when it amounts
to the least growth, and the rest is a tail for the next growth. A
short append is not a verdict, since a filesystem near full shortens
one too: appending goes on while each write makes progress, and the
error that ends it decides, so space running out part way is the soft
refusal above; a write of nothing that reports no error is a fatal
`Short`. A fill's failed sync is fatal like any other (section 7). A
write past
the process's file-size limit is a signal that kills the process,
which handles none; the store is as after any crash.

`td-db-server grow --store FILE --to N` grows a store no process
serves: it takes the lock, recovers the store, and grows it by the two
phases, publishing every 1 GiB filled and at the end, so that a long
growth cut short keeps all but one step of what it filled. A step
publishes only when what remains of the target after it is at least
`MIN_GROW`, so no remainder is left under it; the end checkpoints up
to three times, the first of which may only reclaim release-queue room
(section 6). A size not past the store's, off a block, or less than
the least growth past it (`MIN_GROW`, section 6) is refused against
the selected superblock before the store is recovered, and `restore`
and `recover` refuse such a `--size`, or one past the ceiling, at the
backup's superblock frame, before anything is copied. A served store
grows online by the same two phases, between the writer's groups
(section 16, "Growth"); the admin socket's `Grow` sets that growth's
target. Shrinking is export and import. Sizes: 4 MiB to
1 TiB, default 8 GiB; log area 1 MiB to 4 GiB, an even number of
blocks and at most a quarter of the file at creation, default 256 MiB;
the ring's capacity is half the area. The small minimums serve tests
and tiny stores.

All I/O is `FileExt::read_exact_at` and one `write_at` per write on
whole sectors or blocks, `sync_data` for durability. A write that
transfers fewer bytes is `Short` and fatal (section 7), never continued;
only a call interrupted before writing anything is made again. There is
no `O_DIRECT`: the kernel page cache double-buffers and section 7's
fsync rule compensates.

### Superblock

A checkpoint with sequence `n` writes its superblock to pair A (`n`
even) or B (`n` odd): both copies, then one `sync_data`. The other pair
still holds `n-1`, whose pages and log stay untouched until `n` is
durable, so a torn superblock write falls back to a complete older
checkpoint. Two copies per pair cover later damage to one.

Only the first 4,096 bytes are used; the rest is zero.

```text
off  len  field
0    16   checksum        H128 of bytes 16..4096
16   8    magic           "TDDBSUP1"
24   4    format          u32, 2
28   4    copy            u32, 0..3
32   16   store_id        random at creation, never changes
48   16   store_epoch     random; replaced by restore, import, promotion
64   8    sequence        checkpoint number
72   16   parent          H128 of bytes 32..4096 of sequence-1
88   8    block_count     file size in blocks
96   8    log_first       first ring block (4)
104  8    log_blocks      L
112  8    commit_seq      last commit this checkpoint contains
120  8    log_lsn         LSN where replay starts
128  16   log_chain       checksum of the last entry up to commit_seq
144  8    now_ms          clock floor (section 16)
152  24   directory_root  pointer to the tree directory's root
176  24   free_set_root   pointer to the free set's root page
200  8    blocks_used
208  8    flags           bit 0 barrier, bit 2 archive (section 17)
216  8    archived_lsn    the LSN the archive has copied to; zero
                          without bit 2
224  ..   zero
```

`archived_lsn` is written zero without bit 2, whatever the caller
holds. A copy without the magic, whose checksum does not verify or
whose `copy` names another slot is no copy, as a torn write leaves.
One whose checksum verifies was written so, and what this build would
not write refuses it, and with it the open, whatever the other copies
hold: an unknown format, or a flag bit other than these two (bit 1 is
unused), is `Format`; a non-zero `archived_lsn` without bit 2, or any
byte from 224 on not zero, is `Corrupt`. The format is judged before the slot and the slot before
the rest: an unknown format refuses whatever slot it names, and a copy
of this format naming another slot is no copy, whatever else it holds.
With bit 2, an LSN off a
sector, past `log_lsn` or more than a ring behind it refuses the copy
`Corrupt`. With or without it, a `log_lsn` off a sector, or one with
less than a ring's bytes and a sector more below 2^64, refuses the
copy `Corrupt`, and no checkpoint writes one (`Invalid`): every LSN
the log reaches from a checkpoint, an entry's end, the probe past the
last and the ring's end, is then a `u64`, and the log's scan and
replay check each addition besides. Where the archive ends in
commits, chain and clock is the archive's own to say (section 17).
The schema's version and digest are the catalog head's (section 15),
not the superblock's.

A build opens a store of its own format only, and any change to what a
store may hold that an earlier build would misread bumps the format: the
earlier build then refuses the store `Format` at open, before it reads
anything else, rather than failing later on what it cannot read, and a
rollback to a retained deployment (AGENTS.md, principle 6) is refused
cleanly. Format 2 lets a receipt list a statement a call, up to 520
(section 12), which format 1 reads as corrupt. Format 3 stores a value
past the inline limit in overflow pages (section 8) and counts a
tree's overflow pages in its directory entry (section 12), which
format 2 reads as corrupt. A build refuses a store of an earlier
format, and there is no upgrade in place: export and import carry a
store across (section 17). A bound a transaction's
record or a schema may now reach is not a format change when an
earlier build reads what reaches it: a record of more blob changes is
ops it replays whatever their number, and a stored schema it does not
plan, as one with a statement past its blob changes, it refuses at
start (`planning the stored schema`), before it serves.

Integers are little endian in every format here except inside keys.
Open reads all four copies and takes the highest valid sequence, even
when only one of its copies is valid: that checkpoint is complete,
since its pages were synced before either copy was written. A twin
that is damaged or older is rewritten, alone, and synced before
serving; the valid copy is never written, so a crash during repair
leaves it. Open refuses a file whose valid copies disagree on
`store_id`, twins of one sequence that differ, and a file whose copies
carry the magic but none is valid (`Corrupt`, not "not a store").

## 4. Checksums

One function everywhere: `H128(x)` = the first 16 bytes of SHA-256(x),
from td-primitives, which already uses SHA-NI where a runtime check
finds it. Blob identity is the full 32 bytes.

CRC32C was rejected: 32 bits are too few for a pointer that must
identify its target, td has no shared implementation, and its hardware
form would need a new instruction-family proof in td-primitives. An
AES-based MAC (TigerBeetle's Aegis) is a new primitive. SHA-256 costs
about 5 µs per block with SHA-NI and 25 µs without; a page is hashed
once when sealed and once per cache miss. Section 20 measures whether
that is ever a bottleneck.

Checksums are unkeyed. They defend against the storage stack, not
against a writer of the file; a role's data cannot forge structure
because every structural check is a pointer chain from the superblock.

## 5. Commit log

The log is a ring of 4,096-byte sectors, kept twice: copy A in the first
half of the log area, copy B in the second. Its capacity `C` is one
copy, `L * 8192 / 2` bytes. An LSN is a byte offset in the unbounded
log; its position in each copy is `lsn mod C`. One entry is one commit
group, written to both copies at the same position. It starts on a
sector boundary and is zero-padded to one, so no durable sector is ever
rewritten. An entry crossing a copy's end continues at its start.

The second copy is the log's redundancy. A synced entry whose sector
later rots, or whose write was lost or misdirected, looks to recovery
exactly like the torn tail of a group never acknowledged, and nothing
written in the same sync can prove that the sync completed; a twin
written separately can still be read (section 7).

```text
off  len  field
0    16   checksum     H128 of bytes 16..96+len
16   8    magic        "TDDBLOG1"
24   8    lsn          this entry's own LSN
32   16   prev         checksum of the previous entry
48   16   store_epoch
64   8    first_seq    commit sequence of the first transaction
72   4    count        transactions, 1..64
76   4    len          payload bytes, at most 8 MiB
80   8    now_ms       the group's clock reading
88   8    zero
96   len  payload      count transaction records
```

```text
transaction := n_ops:u32 op*
op := 1 put       tree:u32 klen:u16 vlen:u32 key value
    | 2 delete    tree:u32 klen:u16 key
    | 3 blob_link id[32] length:u64 n:u16 (start:u64 blocks:u32)*n
                  hash[16]*chunks
    | 4 blob_ref  id[32] delta:i32
    | 5 tree_new  tree:u32 kind:u8
    | 6 tree_drop tree:u32
```

The log is **logical at tree level**: an operation names a tree, a key
and a value, never a block. Replay needs the B+tree, the free set and
this decoder, and no schema compiler, planner or expression evaluator:
index entries, cascades, counters and receipts are already in the
record. Page allocation during replay is free to differ from the
original run.

Rejected: physical page redo (ties the stream to layout, so followers
and point-in-time recovery would need byte-identical files, and needs
page images); row-level redo that re-derives index entries (smaller,
but recovery would depend on the evaluator behaving identically across
builds); statement-level redo (replay would need the planner and
deterministic execution of every expression).

`blob_link` carries extents so local recovery can re-reserve them, and
one hash per 64 KiB chunk of `length`, so replay rebuilds the manifest
from the log alone. Its runs must cover `length` in whole blocks
exactly, at most 64 and none empty; a `blob_ref` moves by +1 or -1.
Anything else is `Corrupt`. A link enters the blobs tree with no
references; the `blob_ref` after it in the same record gives the
first. Point-in-time recovery's replay allocates its own extents and
takes the bytes from the archive (section 17).

A transaction record is its ops alone. Its receipt is puts among them
(section 12), so the op id, digest, expiry and result are not repeated
in a header: replay, followers and point-in-time recovery see the
receipt as rows, and the record carries nothing replay ignores.

The decoder borrows every key and value from the entry it reads and
validates a whole transaction, every op of it, before returning it;
the payload must be exactly `count` transactions. A transaction
carries at most 32,768 ops and 4 MiB of payload, its receipt included;
a group at most 64 transactions and 8 MiB.

### Group commit

The writer thread loops: take up to 64 queued transactions (or 8 MiB of
payload); validate and apply each to the in-memory tree (section 12);
seal the group's pages; write its entry to copy A, then to copy B as
separate writes; `sync_data`; publish the new root; answer every
waiter. It never waits to fill a group: transactions
that arrive during a sync form the next one. One call may also close a
group early and continue in the next (section 12). Commit sequences are
dense `u64`s; a group's transactions take consecutive ones; a snapshot
is a group boundary. Readers never observe state that is not durable.

Log space in use is the next entry's LSN minus the durable checkpoint's
`log_lsn` or, under the archive flag, minus the smaller of that
`log_lsn` and the `archived_lsn` the same checkpoint recorded (section
3). Space is reclaimed only behind both, so log the archive has not
copied stays intact. That smaller LSN is where the live log begins,
and recovery bounds its scan by a ring from there (section 7), not
from `log_lsn`: a full ring under a lagging archive ends a ring past
the archived LSN. An entry fits when the space in
use plus its padded size is at most the capacity `C`. A transaction that
does not fit behind the open group closes it first; one that does not
fit an empty ring is refused with `Busy("log full")`, one larger than
`C` with `Invalid`, both before anything is applied. A checkpoint starts
when 25% of `C` is used. Only a capacity of at least 8 MiB + 4 KiB, a
log area of 16 MiB + 8 KiB, takes the largest group.

## 6. Checkpoints and free space

### Free set

One bit per block, held in memory (16 KiB a GiB for each of six
bitmaps, section 10), allocating lowest
address first for pages and highest first for blob extents. An upload
takes the top of the highest free run that holds it whole. If none does,
it takes some of the 64 largest runs, of equal ones the higher: each
time the highest that holds what is left, else the highest of at least
an equal share of it for every run still allowed, 1/64 for the first.
Tiny runs at the top thus use up none of the 64 while larger ones below
are needed, and it is refused `Space` only when the 64 largest together
do not hold it: the runs not yet taken, as many as are still allowed,
hold what is left after any such run if they held it before. The store
then grows for it (section 16, "Growth"). The search is one pass over
the bitmap (section 20 has its cost). The free set is one mutex
in `Db`, shared by the writer and uploading threads; nothing is locked
under it. Three in-memory states refine it:

- **live**: reachable from the newest root;
- **released at commit f**: superseded or unlinked by commit `f`, still
  needed by an older snapshot or by the durable superblock;
- **reserved**: an upload in progress or a ticket not yet linked
  (section 11). Neither live nor free and never persisted, so a restart
  forgets it; only recovery's own reservations (section 7) live through
  replay, which links each.

A released block becomes free when `f` is at most the durable
checkpoint's `commit_seq` and at most every pinned snapshot. It is
reclaimed only by a checkpoint, after that checkpoint wrote every dirty
frame (section 10), so a block born and released between checkpoints is
written once although nothing reads it; dropping such frames instead is
a possible later optimization. The release queue holds at most 65,536
runs; an operation that would need more is refused `Busy` until a
checkpoint reclaims. Revoking the oldest snapshots under that pressure
is not built: the age limit (section 10) bounds how long a pin holds
releases back.

A writer group marks the free set. Until the group ends, every block
allocated is logged, at most 65,536 per group, persisting and growing
are refused and reclaiming waits. Discarding the group rolls back to
the mark: every run released since is live again and every block
allocated since is free again, so the free set is exactly as it was at
the group's start (section 8, "Writer failure"). Blob runs are logged
too, at most 1,024 per group, which 16 tickets of 64 runs each taken
once cannot pass: a link turns reserved runs live and a duplicate's
runs, given back, stay busy until the group ends; rollback returns
both to reserved, for the group's re-applied members (section 11).

A dropped tree's pages do not enter the queue. They go to a bulk
bitmap of two generations, each freed as one release once the newest
commit that added to it qualifies (it delays older members, never frees
one early), so a drop needs no queue room and any tree that fits the
store can be dropped. Drops join the open generation; a reclaim that
finds the closed one empty closes the open one, fixing the commit it
waits for. So drops that keep coming under a pin that keeps moving
never postpone a closed generation, which frees once every snapshot
older than its newest drop has ended. A group's bulk additions are kept
apart until it ends and are live again if it is discarded.

The bitmaps, the page pointers and the dirty-page bits are reserved at
open for the largest block count the store may reach (section 10), and
growth sets their length within that capacity under a zero allowance.

The persisted free set is the live bitmap as of the checkpoint, in
bitmap pages of 65,152 bits. Index pages of level 0 name them, up to
339 each, and one root page of level 1, which the superblock names,
names the index pages, up to 339: 55.8 TiB in this format, of which
1 TiB is allowed, a policy (section 18) that 96 MiB of bitmaps,
whole-bitmap passes of 16 MiB and the tree height set. Every store has the three levels. Only changed
bitmap pages, the index pages over them and the root are rewritten.
The bitmap marks the root and the index pages as it marks its own
pages, and load requires it. `verify` rebuilds the bitmap by
reachability, these pages included, and requires equality.

Rejected: a free list stored in the tree it describes (LMDB; reentrant
and historically fragile); rebuilding by reachability at every open
(start time proportional to data); extent trees (the bitmap is a
megabyte).

Blob extents follow the same rule: the commit that drops a blob's last
reference deletes its manifest and releases its runs at that commit, so
a snapshot pinned before reads it until the pin ends, and the runs are
reused only after the next durable checkpoint with no older pin. The
archive holds nothing back here: it has a blob's bytes before the
upload's ticket is answered (sections 11, 17), so no extent waits for
it.

A **space reserve** is withheld from ordinary transactions so that
deletes, which also consume blocks under copy-on-write, and checkpoints
always proceed. Every operation already requires a floor of free
blocks: `need`, one per bitmap page and index page and the root at the
largest block count the store may reach, which no checkpoint at any
size it reaches exceeds; it is fixed at open and is also the room every
writer leaves in the release queue; 17 per directory update the group
owes, this operation's included, each a root-to-leaf path rewrite; and
the operation's own 17, with a put's overflow pages beside them, at
most 8 more (section 8). For a grid of `G` blocks the reserve beyond that
floor is

    R = min(max(floor(G / 50), min(1,024, floor(G / 16)),
                min(68, floor(G / 4))), 335,544)

2% of the grid, at least 1,024 blocks, or a sixteenth in a grid too
small for that, never under 68 blocks unless that is over a quarter
of the grid, and never over 335,544 blocks, 2.56 GiB: past 128 GiB a
fixed reserve serves deletes and maintenance as well as 2% would. The
cap is 2% of a grid of 16,777,200 blocks, which no 128 GiB store's
grid reaches, so it binds only past 128 GiB; at 1 TiB it is a quarter
of a percent, beside a floor `need` of 2,069 blocks. Rising by at
most 1 block in 4 of the grid, and 1 in 50 from 51,200 blocks, and
`need` by 1 in 65,152, what a
request must find (twice the reserve at most, and the floor) rises
slower than any growth adds, which the growth's target search relies
on (section 16, "Growth"). `R` is that of the published block count: the engine
derives it, and the uploads' floor, again after a checkpoint that
raised the count. `need` does not change. The 68 is what a one-receipt
maintenance step needs beyond
the floor the last insert left: its last operation owes a directory
update for each of the two receipt trees beyond an insert's one tree,
and before it the step has copied a path in each, 4 × 17 blocks. So
even the smallest store maintains receipts once inserts are refused.
A transaction that has operations or blob changes and only deletes
rows, drops trees or drops blob references may use all of it without a
receipt. With one, whose puts (a head and up to 16 KiB of result) take
blocks no delete frees, it must leave max(ceil(R / 2), 68) blocks of
it, all of it when R is smaller; receipt maintenance (section 12) may
use all of it. So when R is at most 68 a receipted delete gets none:
a just-full small store admits no receipted delete until a receipt-less
delete or maintenance, and a checkpoint, free space. Commands declared
`reclaim` and admin operations will use it too when they land. An
ordinary transaction that would enter it aborts with
`Space`, or `Busy` while releases made before it began wait for a
checkpoint that may free blocks; its own go with it. So receipted
transactions never take the half, nor the 68 blocks, that receipt-less
deletes and maintenance need: a full store still deletes, maintains
receipts and checkpoints, and inserts succeed again once a checkpoint
reclaims what the deletes released.

An upload reserves only while the free blocks it leaves cover the
floor, all of R, and 17 for each of its manifest rows, its reference,
one client row and three directory updates, and 8 for that row's
overflow pages. Short of it, an upload is
refused as a transaction is: `Busy` while the open writer group's claim
(below; `Busy("a commit holds the room")`), uploads' reservations
(`Busy("the uploads hold the room")`, the caller's own unlinked
uploads and tickets among them) or releases awaiting a checkpoint
(`Busy("space awaits a checkpoint")`) hold enough of it, and `Space`
only when nothing held would cover it. A refusal for releases presses
the writer, as a transaction's does: its next look makes a checkpoint
due when one would reclaim any ("Checkpoint" below), and a checkpoint
reclaims what it releases of its own at its end, so a retry never
waits on room checkpoints only move. Under refusals that keep coming
while commits keep releasing, that is about one checkpoint per writer
pass, each reclaiming what it finds; it never spins on none. A claim
ends with its group and presses nothing. Uploads never eat the reserve,
and the largest admitted links beside a row. A link
with a receipt or more rows may still be refused `Space`. A 0-byte
upload reserves nothing and needs no room.

The writer's checks and uploads run on different threads. Each check
of an operation records, under the free-set mutex, the free blocks it
counted on plus the blocks the group then held (allocated, less those
of them it freed) as the group's **claim**, the largest so far; an
upload must leave the claim less what the group holds now, and the
group's end clears it in the same hold, so no upload sees an ended
group's claim. So the blocks an operation was promised are
still free when it allocates, the check and the allocation being two
lock holds, and a group re-applied after a discard (section 12) finds
every block its first pass found, even past pages it freed: the first
pass's allocations come back, and no upload took what any of its
checks counted on.

### Checkpoint

Triggers: ring 25% used (counting log kept for the archive) while
commits or archive progress since the last checkpoint can free at least
a sixteenth of it; a write refused `Busy("log full")` and no
checkpoint since that freed ring, while one now would free any of it,
however little the archive's step (a checkpoint that frees none, as
one before the archive moves, leaves the refusal waiting); half the
cache dirty; releases a checkpoint could
reclaim now filling half the release queue; free blocks under a quarter
of the grid, or after a write or an upload was refused for room, while
any such release waits; 1 GiB of blob bytes linked;
60 s since the last one with commits pending; a growth to publish
(below) whose fill has reached its target or has ended in a wait, or
that leaves at least `MIN_GROW` to fill and has filled a step since
the last publish or may serve a request refused for blocks (section 16,
"Growth"); from idle, a need told to wait for a checkpoint, until one has
completed since, so that the growth judges it though a snapshot pins all
the releases;
admin request. A release
a snapshot or a hold (section 17) pins counts for neither release
trigger: a checkpoint would reclaim none of it, and counting it made
every commit under a backup's hold a checkpoint. A checkpoint may carry
no new commit, to record a newer archived LSN. The engine reports the
triggers it can see (`needs_checkpoint`) and checkpoints when told; it
never starts one itself, and never inside a writer group. The server's
writer, when a checkpoint it ran reclaimed nothing, runs the
maintenance step that was due as well, so that what pins releases
never leaves it checkpointing in place of maintaining. The free set's
own replaced pages do not count as reclaimed: every checkpoint frees
those.

**Space pressure under a hold.** While a hold pins releases and the
release queue is three quarters full, or an op was refused for queue
room while releases waited (`Busy("release queue full")`), the writer
revokes every hold rather than refuse writes. Once free blocks fall
under twice the space reserve, or an op or an upload was refused for
space while releases waited (`Busy("space awaits a checkpoint")`), a
store that can grow first takes a checkpoint and then grows by what is
still short (section 16, "Growth"), and no hold is revoked for space
while it fills and a slice or its start is at most 60 s old, nor while
a filled growth awaits the checkpoint that publishes it, with room in
the release queue for one. Filling, the pressure makes no checkpoint
due on its own. It revokes as before when the store cannot grow (at
its maximum, or with no growth step), when a growth is waiting on the
filesystem or has not moved for 60 s, as when `grow_to` started it and
nothing calls the step, or when the checkpoint has been taken and no
growth was started, as when nothing calls the growth's step.
`needs_checkpoint` decides this and then reports a checkpoint due,
which reclaims what revoked holds kept; their backup or verify ends
refused, `revoked: space` with the blocks then free. The writer never
waits on a reader.
The cost falls on a nearly full store that cannot grow: with free
blocks already under twice the reserve, about 4% of a large store's
grid, the first commit under a hold revokes it. So a nearly full store
is backed up and verified online while it has room to grow, and at its
maximum as before: the refusal names the free blocks, and an offline
verify, which takes no hold, still runs.

1. At a group boundary the writer records commit `C`, its root, the
   log position and chain checksum, and a copy of the live bitmap. The
   log position is the LSN after `C`'s entry, where replay starts.
2. The checkpoint thread writes every page reachable from that root
   that is not yet on disk, paced, then the changed bitmap pages, the
   index pages over them and the root. Pages are sealed and immutable
   (section 8), so this races nothing.
3. `sync_data`.
4. It writes both copies of the next superblock pair, then `sync_data`.
5. Blocks released at or before `C` and ring space before `log_lsn`
   become reclaimable under the rules above.

**Publishing a growth.** A checkpoint's superblock carries the
storage's size in blocks, in place of the count before, when the size
exceeds that count by at least `MIN_GROW`, `need` rounded up to whole
slices (8 MiB up to a maximum of 507 GiB, 16 MiB to 1,014 GiB, 24 MiB
at 1 TiB), and the release queue has room for
`need` runs; the store decides under the free-set mutex. Otherwise it
carries the count before and the growth waits for a later checkpoint;
a queue that full is past the three quarters at which holds are
revoked, so it does not wait long. The checkpoint lengthens the
bitmaps under the free-set mutex and the sync gate and holds both
until the pair is durable.

No checkpoint is refused for a growth. One that does not publish finds
what every writer left, `need` blocks and `need` queue slots, as
before. One that publishes has at least the `MIN_GROW` blocks it adds,
and checked the queue first; `need` covers its pages at any size. An
error of any kind after the bitmaps begin to lengthen and before the
pair is durable fails the store, before the free-set mutex is
released (section 7): a free set longer than its superblock never
serves, and no upload reserves in one, since an upload judges the
store's failure again under that mutex.

A crash anywhere leaves the previous superblock pair, its pages and its
log intact. A dirty page may also be written to its own address early,
at any time, to make its frame evictable: nothing durable references
that address yet.

That holds only while the engine that sealed it is attached, and only
then is a frame dirty or unsealed. An engine detaches as it drops, one
whose open failed among them: it revokes its snapshots, then drops
every dirty and unsealed frame unwritten. What they held its log
holds, and their blocks are free to whatever comes next, a blob's
extent among them, whose bytes the cache does not hold. The cache
writes a frame only at eviction and at a checkpoint's write-out, so
neither a view's reads (section 17) nor a later engine's checkpoint
writes a page of an engine gone. A failure to drop them stops the
cache, which then writes nothing.

**Written first.** A checkpoint writes the dirty pages there are, up to
half the cache, and one on the writer's thread holds every commit until
they are on the device. So the server lets a checkpoint that is due wait
while its checkpoint thread writes them (`Db::write_part`), in parts of
which each is synced by itself (section 7, "Written in parts") and
followed by a pause of an eighth of its time, for the writer to have the
sync gate. Groups run meanwhile. The checkpoint goes on, on the writer's
thread, once

- the pages and bytes left are at most one part;
- the thread went through the cache and left more than half of what it
  found: commits dirty pages about as fast as the disk takes them;
- the ring is half full (`may_write_first`): it must not run full
  meanwhile, and commits would be refused.

What such a checkpoint waits for is written once: a page changed since is
another page. The thread starts by itself when a quarter of the cache is
dirty. `Stats` counts the parts (`checkpoint_parts`). A backup, an export
and a verify have the pages of their checkpoint written the same way
before they are queued. A stop's checkpoint, those of an admin's
`Checkpoint` and `SetBarrier`, and every offline one write their pages at
once.

Who waits and the thread meet in `early.rs`: a checkpoint is asked for,
a pass over the cache begins, and it ends. Only a pass that began after
the request lets the checkpoint go on. Any other checkpoint meanwhile,
which the superblock's sequence shows, wrote the pages too and ends the
request. So does a generation's end, which stops a pass.

The engine writes every dirty
frame left and checkpoints on the writer's thread between groups, which is
where the server calls it. As it begins it takes the oldest pin over
the reader slots, revoking slots past the age limit first (section
10), and reclaims against it. A snapshot begun after that pins the
published state, the one being checkpointed, so nothing it can reach is
reclaimed. A pinned snapshot's cursors stay valid across any number of
groups and checkpoints.

## 7. Recovery and I/O failure

### Recovery

1. Select the superblock (section 3), checkpoint `N`. Load the free
   set. The storage's size is the selected superblock's block count: a
   longer file's excess is not read (section 3), and a shorter file is
   `Corrupt`.
2. Before anything else is written, rewrite each copy of `N`'s pair
   with its own bytes, one at a time, each followed by `sync_data`.
3. Pass one: from `log_lsn`, read entries. Ring room counts from where
   the live log begins, `K`: `log_lsn`, or under the archive flag the
   smaller of it and `archived_lsn` (section 5). A copy of the entry at
   `L` verifies when its magic, its `lsn` equal to `L`, `store_epoch`,
   an end within one ring of `K`, zero padding and checksum hold;
   the entry is valid when either copy verifies, and two verified
   copies that differ are `Corrupt`. A read error in one copy counts
   only when the other does not verify. A valid entry must hold the
   `prev` chain (starting at `log_chain`), dense `first_seq` and a
   `now_ms` not below its predecessor's; one that fails them was
   written in this lap after its predecessor was synced, so it is
   `Corrupt`. So is a valid entry whose payload does not decode,
   damage no crash explains. Reserve every `blob_link` extent,
   requiring each to be free in the checkpoint bitmap and in no other
   link (`Corrupt` otherwise), before replay allocates anything; replay
   of the link makes it live. The log ends without a read when the
   entries fill the ring: the next position is `K`'s own.
4. At the first `L` where neither copy is valid, probe both copies at
   each following sector boundary through one largest entry (8 MiB +
   4 KiB) on, inclusive, and before the ring comes round to `K`, for
   an entry valid there. Finding one means a durable entry is
   damaged in the middle of the log: refuse with `Corrupt` and require
   restore. Otherwise the failure is the torn tail of an unacknowledged
   group and the log ends there. A stale entry from an earlier lap
   fails the `lsn` test. In the probe a read error in one copy, where
   the other reads cleanly and holds no valid entry, counts as no
   successor there, so one bad sector of idle log space does not make
   the store unopenable; a position neither copy can read refuses.
   The scan of step 3 stays strict. The probe can only cause refusal;
   nothing it finds is applied.
5. Pass two: read each entry again and apply its operations through
   the commit path (section 12), consecutive entries in one group.
   Pass one keeps each entry's checksum (section 10), and an entry
   applies only when its checksum is the one pass one kept for it.
   Any other entry there, or none, or a copy B that verifies and then
   differs when read again, means the storage changed under recovery,
   as a doomed tail lost between the passes would: the open fails
   `LogChanged`, its open group discarded, and an open again judges
   the log afresh. So nothing of a log other than pass one's is ever
   applied, in memory or otherwise. A group ends, sealed and
   published, before an entry once its unsealed pages pin a quarter of
   the cache, as a writer group closes, or half the trees,
   allocations or blob runs a group may take are taken. Before it
   seals anything a group checks for the room its directory updates
   take, as a writer group's guard keeps it. A group of several
   entries that fails before it seals is discarded and its entries
   applied again one to a group, as they were committed; nothing of it
   was dirty, so nothing of it was written. Once it seals, its pages
   may be written out early, and no block is written twice between
   syncs (section 19), so a failure from then on fails the open, as an
   entry alone that fails does; the next open's step 2 syncs before it
   writes anything. Nothing is rewritten: a copy that
   failed while its twin verified is left as it is, behind step 6's
   `log_lsn`. The caller opens again at most three times
   (`RECOVERY_RETRIES`), then treats the store as damaged and
   restores; it is not `Corrupt` on the first sight.
6. Take a checkpoint of the replayed state: its pages in blocks free in
   `N`, `sync_data`, then the other pair, `sync_data`. Serve only
   after both succeed.

Nothing durable is rewritten in place but `N`'s pair, one copy at a
time, so a crash anywhere in recovery leaves `N`, its pages, its free
set and its log, and recovery from it is repeatable.

A failed attempt's pages are dropped unwritten as its engine detaches
(section 6), but one evicted under pressure during it was written at
once, to a block free in `N` and outside every extent the log it read
links, which pass one reserved before replay allocated anything.
Between attempts storage changes only by losing writes no sync
acknowledged, and recovery writes no log, so a later attempt reads a
prefix of an earlier one's log, entry for entry, and links no extent
the earlier did not; a blob uploaded once a recovery completes writes
its bytes after them. So nothing an attempt wrote lies under a blob a
later one links. A log that gained or changed an entry between
attempts, which no fault here explains (another writer on the file,
say), could link such a block; that blob then answers `BlobCorrupt` by
its chunk hashes, never wrong bytes.

Replay holds an entry's group whole in the cache, alone where entries
together do not fit, and a primary with a larger cache may have
committed one the default does not hold. The server's
offline commands that open a store (`verify --store`, `export`,
`grow`, `archive-enable`, `archive-disable`, and the verify ending an
import, a restore or a recovery) open it through one path: recovery in
the default cache and, on `Busy("cache")` or `Busy("cache table")`,
again in one twice the size, up to the default plus a group's 65,536
allocations, which any group fits. An open that fails so has
rewritten `N`'s own pair and may have written pages evicted early,
each to a block free in `N` and outside every extent its log links,
and the next open syncs before it writes, so trying again is safe, as
above. A server opens with the cache its configuration names.

An entry with one verifying copy is applied whether or not its group
was acknowledged: an unacknowledged group is `Unknown` to its clients,
so committing it is consistent. The mirror makes one damaged, lost or
misdirected copy of an acknowledged entry harmless. The residual is
both copies of the last acknowledged entry damaged or lost, by two
faults or by one that spans both writes: that still reads as a torn
tail and loses the group, its transactions and their receipts. Both
copies of an earlier entry damaged is `Corrupt`, since a valid entry
follows it.

Steps 2 and 6 are the answer std allows to "fsyncgate": after a failed
`fsync` Linux may mark dirty pages clean, so a restarted process can
read from the page cache bytes that never reached the device (Rebello
et al., "Can Applications Recover from fsync Failures?"). A failed sync
ends every write of its process (section 7, "I/O failure"), and a pair
is written only after the sync covering its pages and free set
succeeded, so what a restart can read without a successful sync behind
it is one of three things:

- A log tail. Replay derives its effect into blocks free in `N`, and
  step 6 makes that durable before anything is acknowledged on top.
  Losing the doomed sectors before step 6 completes is the torn tail of
  a group never acknowledged; after it, they are behind `log_lsn`.
- Pages and free-set pages of a checkpoint whose page sync failed. No
  pair names them; they are free in `N` and replay may reuse them.
- Dirty frames a group evicted to their addresses (section 10) before
  its log sync failed. They are born after `N`, so free in `N`; no
  pair names them, and only a durable entry of theirs refers to them,
  through replay, which rebuilds its pages into blocks free in `N`.
- `N`'s pair itself, when its sync failed. Step 2 makes it durable
  before step 6 overwrites the previous pair and before replay reuses
  blocks free in `N` that the previous checkpoint still needs; without
  it a crash there could leave neither checkpoint. Its pages, free set
  and log entries were synced before it was written.

The residual exposure is a pair of which one copy is durable and the
other was read back after a failed sync (a twin repair whose sync
failed), with a crash garbling the durable copy while step 2 rewrites
it first: two faults. A crash at any other point of step 2 leaves a
durable copy.

Every thread syncs the store through one open file description, and
Linux reports a writeback error once per description: to the first
sync after it, whoever wrote the lost pages. An upload's failed sync
can so take the report for the writer's dirty pages, and the writer's
own sync then succeeds; the other way round, a writer's failed sync
can take an upload's. So one **sync gate**, a mutex in `Db`, is held
across every sync of the file (the group's, the checkpoint's whole
write, recovery's, an upload's, an open's and a fill slice's) and the
failure it
reports: the syncer that sees an error fails the store before the gate
opens, and every syncer checks the store under the gate before and
after its own sync, so none publishes, acknowledges or issues a ticket
once any sync failed.

**Written in parts.** A sync writes whatever the file has dirty, whoever
wrote it, and holds the gate for all of that. What is written apart from
any commit, an upload's bytes and the pages before a checkpoint, is
therefore synced before it comes to more than one part, by the thread
that writes it. The cache counts the bytes written and those a sync that
began later has covered. A commit so waits behind at most one part, and
its own sync has at most another to write with its own. A part is sized
like a growth's slice (section 16, "Growth"), by what the last ones took:
128 KiB at first, 8 MiB at most, for 0.5 s of the disk's time. After 10 s
without one the size starts anew, since the disk may be slower by then.
Uploads that write at the same time may each pass a part by one frame of
64 KiB. What this does not bound is as for a slice: a disk under
256 KiB/s and a sync that stalls. Nor are the pages counted that a
checkpoint writes of the free set, one for each 509 MiB of the store in
which blocks were taken or given back.

Blob bytes have their own defence, since an in-place rewrite is none.
An upload's `end` syncs the bytes under the gate before it yields a
ticket, and a failed sync fails the store like any other. So a ticket
exists only for bytes a sync acknowledged, and every extent a log
entry links was durable before the entry was written. Recovery
reserves those extents without reading them. A read verifies each
chunk it touches, so a device that loses acknowledged bytes yields
`BlobCorrupt` naming the blob, never wrong bytes. Bytes whose sync
failed were never linked or recorded, so a restart finds them free.
`O_DIRECT` would remove the problem at its root and is the first
candidate in section 20.

Replay applies without the writer's cache guard (section 12), so a store
opened with fewer cache frames than wrote its log may answer `Busy`. A
replayed operation that does not apply (an unknown tree, an argument
over a limit) is `Corrupt`. The probe reads client data: a payload
shaped as a verifying entry at a sector boundary inside a torn entry
makes recovery refuse, never answer wrongly.

Recovery reads nothing for the archive. The ring keeps what the
archive has not copied (section 5), and the checkpoint's
`archived_lsn` stands until the archiver reports more; no extent is
held for it (section 6). A store whose archive flag is set opens,
offline or served, as any other.

Recovery work is bounded by the log area, each entry read in both
copies by each pass, again by pass two where a group of several is
applied again one to a group, and two superblock writes.
Replayed transactions were acknowledged or were `Unknown` to their
clients; both are consistent with being committed.

### I/O failure

Any error from a write or sync, and any short write, is fatal, with
one exception: an append of zeros past the storage's size that the
filesystem refuses for space (section 3). And one addition: any error
in a checkpoint between lengthening the free set and its durable pair
(section 6). Otherwise the engine enters `Failed`, performs no further
write or sync, answers every caller `Fatal`, and the server exits
non-zero. It never retries, never
calls sync again, and never acknowledges a commit whose sync did not
return success. A read error or checksum mismatch on a page fails that
operation with `Corrupt` and marks the store degraded in `Stats`; it is
not fatal, since snapshots of undamaged data remain servable, and a
failed read is not retried at another address because there is no second
copy. Detection is the contract; repair is restore, point-in-time
recovery or a follower.

A reader's cache miss may write a dirty victim (section 10), so the
failure can begin on any thread, and a write another thread started
just before it may still complete. The cache's stop is the store's one
failure state: a failed frame write stops the cache itself, whichever
caller's miss or flush made it (a snapshot read, the writer's own point
read, sealing, a checkpoint), so no caller can see the error and go on
writing. Each frame write first checks that the store has not failed,
so at most those in flight follow it. Such a
write puts a sealed page at its own address, a block born after the
durable checkpoint that nothing durable names, as early write-out does
(section 6), and no sync follows it; the next open treats the block as
free.

Torn writes: a log entry is validated as a whole; a page is never
overwritten in place while referenced; a superblock pair is never the
only valid one while being written. Sector atomicity is not assumed.

A scrub slice, paced by the checkpoint thread, verifies every reachable
page and blob chunk in a cycle (default seven days) to find latent
sector errors while a backup that predates them still exists.

## 8. B+tree

Every table, index and system relation is a tree identified by a `u32`.
The **directory** tree maps tree id to root pointer, height, row count,
page count, byte count and overflow page count; its root is the
snapshot. Reserved ids:
0 directory, 1 catalog, 2 schema ledger, 3 receipts, 4 blobs,
5 statistics, 6 receipt expiry. Height is at most 8.

A page is an immutable serialized node. It is **sealed** (checksums of
its children filled in, then its own computed) bottom-up when its group
publishes, and never changes afterwards. Within one group the writer
may rebuild a page it created in that group. Every modification
rewrites the whole node compactly: there is no in-page free space,
slot reuse or fragmentation.

```text
off  len  field
0    16   checksum     H128 of bytes 16..8192
16   8    address      this block
24   8    birth_seq    first commit sequence of the creating group
32   4    tree
36   1    kind         1 leaf, 2 internal, 3 overflow, 4 bitmap,
                       5 bitmap index, 6 blob manifest
37   1    level        0 for a leaf; a bitmap index 1 for the free
                       set's root, 0 for an index page
38   2    count        n
40   2    prefix_len   p, bytes shared by every key in the node
42   2    cells_start
44   4    zero
48   p    prefix       then zero padding to a multiple of 4
     4n   heads        u32 LE each: key bytes p..p+4 read big endian,
                       zero padded
     2n   ends         u16 LE each: end offset of cell i from cells_start
     ..   cells        packed, in key order
```

Leaf cell: `klen:u16 flags:u8 suffix[klen] value`. Flags 0 hold the
value inline, key plus value at most 4,000 bytes, the inline limit. A
value past it, up to 64 KiB, sets flag bit 0 and the cell holds its
descriptor instead: `total:u32`, a pointer to each of its `n` overflow
pages, then the value's first `4,000 - klen - 196` bytes, its head (196
is the descriptor's fixed part at its largest, 4 + 8 × 24), so key and
descriptor stay within the inline limit whatever `n`. An overflow page
(kind 3, level 0, no prefix, `cells_start` 48) holds `count` bytes of
what follows the head right after its header, then zeros: 8,144 a page
but the last, which holds the rest, so `n` is that rest over 8,144
rounded up, at most 8, which a 64 KiB value under a 1,120-byte key
takes. Other flag bits read as `Corrupt`. This is the simplest layout
that keeps a cell within the inline limit and a read bounded: the
descriptor names every page, so no page names another, a read fetches
a value's pages in order with nothing to follow, and a damaged page
loses only its own bytes. The pages are the group's like its other
pages: written as the put builds its cell, unsealed and pinned, the
descriptor naming each by a zero checksum, until sealing seals each
just before the leaf that names it and writes its checksum there; they
never change after. So no overflow page is written before its group
seals, a discard drops them unwritten, and a put that replaces a value
in overflow pages of its own group, or a delete of one, frees them at
once; sealed ones are released after the commit, in contiguous runs,
as a dropped tree's go with its leaves. A split or merge moves the
cell and never its pages. A get or cursor step with no buffer for the
value (the inline `get` and `next`) refuses every value in overflow
pages `Invalid`, whatever its length; given one, it refuses a value
longer than the buffer before it reads or charges any of its pages.
The engine's reads pass 64 KiB. The server's executor reads a
statement's row into its register of the table's `row_max`, which the
schema bounds by `ROW_MAX`, and its other reads (its row scratch, an
audit, an export, an index build) into buffers of `ROW_MAX`, 64 KiB.
Internal cell:
`klen:u16 suffix[klen] pointer[24]`; child `i` holds keys at or above
separator `i` and below separator `i+1`; separator 0 is minus infinity,
stored with an empty suffix and head 0; separators are the shortest
prefix that separates (suffix truncation). `klen` counts suffix bytes.
The prefix is exactly the longest common prefix of the node's keys
(separators 1.. in an internal node). A node holds at least one cell.
There are no sibling links, which copy-on-write cannot maintain; a
cursor keeps the path of internal (page, index, count) triples, at
most 7, and a copy of its current leaf, so its callbacks run with no
frame locked. It scans forward or in reverse from the first row or
from a key, inclusive or exclusive, and stops when its caller's row or
page-read budget is spent, resumable; a seek or leaf transition reads
up to the tree's height at once and may overrun the page budget by
height - 1. A row whose value is in overflow pages is read with them,
a page of the budget each: with none left the cursor pauses before the
row, and otherwise may overrun by its pages less one. A call that fails
moves no position: the next call retries the same step, so no row is
lost or repeated.

A page read from storage is verified against its pointer (section 3)
and then checked in full once, when it enters the cache: every offset
and length in bounds, the key and inline limits, each head equal to its
suffix's, keys strictly ascending, the prefix canonical, padding and
the block's tail zero, and each overflow descriptor canonical: a total
past the inline limit and at most 64 KiB, exactly the pointers and head
that total takes, each pointer sealed, since a page read from storage
never names one of an open group. An overflow page is verified
against its pointer and checked as it enters the cache too, its shape
as above; a read holds its `count` to what the descriptor gives it.
Every accessor is also bounds checked, so a damaged page yields
`Corrupt`, never a panic.

Search is in two steps. Let `h` be the probe's head. `lo` is the count
of heads below `h` and `hi` the count at or below it, each a branch-free
loop over a contiguous `u32` array that the compiler vectorizes; the
answer lies in `lo..hi` and is resolved by comparing full suffixes,
which for composite keys led by a shared account prefix is usually zero
or one comparison. A probe that does not share the node's prefix
compares against it first and falls before or after every key. This
is the k-ary idea of FAST restricted to what safe Rust expresses;
explicit SIMD is a section 20 candidate.

The directory records each root with its height; height 0 is the empty
tree and its null root. Every page's kind and level are checked against
its depth on the way down.

Writer pages. A page the writer creates in a group is unsealed: pinned
in the cache, named by a pointer whose checksum is zero, and rebuilt in
place by later changes in the group. A sealed page the writer changes
is rebuilt at a new block, the lowest free, and the old block is
released after the group's commit. An unsealed page dropped in its
group is freed at once and never written. Readers refuse zero-checksum
pointers. Sealing at the group boundary walks the unsealed pages
children first, writing each child's pointer into its parent before
the parent's own checksum. A writer group may span several trees and
ends once all are sealed.

Writer failure. A put or delete refuses before changing anything: a bad
argument (`Invalid`: key over 1,120 bytes, value over 64 KiB, an
invalid root, no group in progress), and too little room for a
worst-case operation, which takes at most 17 blocks, pinned frames
and group allocations (two per level and a new root) and a put's
overflow pages beside them, 8 at most, and 32 release runs, three per
level and the old value's 8 (`Space`, `Busy`). A delete of a missing key, and a failed
read on the way down, change nothing either. Past that point path and
sibling reads, evictions and installs can still fail (I/O, `Corrupt`,
`Busy` for frames), and a root split at height 8 is refused with
`Discard`: any error a writer call returns after its refusals leaves
the group to be discarded. The writer then answers `Discard` to every
call until the caller discards the group, which frees every block the
group allocated and drops its frames unwritten, makes every block the
group released live again, and leaves no frame unsealed; the caller
resumes from its sealed roots of before the group. Before each
operation the engine checks room for its worst case in blocks,
frames, releases and group log (section 12), so in service a discard
follows only a failed read, damage, a cache pinned full or a tree at
its height limit; the engine then rejects the transaction that
caused it and re-applies the group's others.

Split: a node that does not fit is split at the byte midpoint, by
uncompressed cell sizes, into two pages; if a half does not fit, the
other split points are tried nearest first. The left half keeps an
unsealed node's address. A leaf split's separator is the right half's
first key cut just past its common prefix with the left half's last;
an internal split moves the right half's first separator up and leaves
minus infinity in its place. A root split at height 8 is refused with
`Discard`. Merge, on a delete only: a node using under 25% of its
block, header included, joins its right sibling under the same parent,
or its left if it is the rightmost, when the result uses at most 50%;
the two nodes' cell bytes bound the result from below, so a merge that
cannot fit is not built. An internal merge pulls the parent's
separator down as the right node's first. An empty
node is removed, and a root with one child is replaced by that child,
repeatedly. No other rebalancing.

A leaf holds at least two cells: key at most 1,120 bytes, key plus
inline value or descriptor at most 4,000. A larger value, up to 64 KiB,
is in overflow pages. Anything larger is a blob.

## 9. Key and row encoding

Keys compare with `memcmp`. A composite key is the concatenation of its
columns:

| Type | Key bytes |
| --- | --- |
| `bool`, `u8`..`u64` | big endian |
| `i64`, `time` | big endian, sign bit flipped |
| `bytes(N)` | the N bytes |
| `text(N)` | the bytes, then `00`; text never contains NUL |
| `bytes(..N)` | `00` escaped as `00 FF`, then `00 00` |
| nullable column | `00` for null (sorts first), else `01` then the value |
| descending column | bitwise complement of the above |

A secondary index key is its columns followed by the primary key columns
not already present; its value is empty. A unique index omits the
primary key suffix unless an indexed column is null, so nulls are
distinct as in SQL. An entry whose indexed columns are all non-null has
no suffix and holds the primary key columns its key lacks, key-encoded,
as its value, so a lookup reaches its row; an entry with a null indexed
column has the suffix and an empty value, so a reader tells the two
apart by the key. The compiler bounds that value as a key, at most 1,120
bytes, so key plus value stays within the inline limit. A partial index
holds only rows whose `where` predicate is true. The schema compiler
computes each key's worst-case length from declared bounds and rejects
one over 1,120. A key has at most 16 columns: an index's 8 and its
primary key suffix. A `bool` is `00` or `01`. Decoding refuses any byte
no value encodes to, so a key that decodes re-encodes to the same bytes.

A row value is: `format:u16` (the table's row format number), a null
bitmap, fixed-width columns at fixed offsets, a `u16` offset per
variable column, then the variable bytes. The bitmap has one bit per
stored column, least significant first, and its unused bits are clear;
a null fixed column is zeros and a null variable column is empty. Each
offset is its column's end, counted from the first variable byte; the
last ends the value, at most 64 KiB. Primary-key columns are not
repeated in the value. A `blob` column is the 32-byte blob id. Each
column records the format that added it, and a row of format f stores,
in order, the columns added at or before f; an added column is absent
from older formats and decodes as its default. Decoding validates every
byte, as for keys.

## 10. Snapshots, cache and memory

### Snapshots

An open store is two parts. The shared part (`Db`), `Sync`, holds the
page cache, the clock, the published state and the reader slots; any
thread takes snapshots from it. The writer part (`Engine`) borrows it,
is owned by one thread, and commits, checkpoints and recovers.

The published state is `(commit_seq, directory root, now_ms, tree
count)` under a mutex, replaced once after each durable group. A fixed
table of reader slots, one per connection (default 128, ceiling 1,024),
is allocated at open. A slot holds an atomic word of generation and
state (free, active, revoked), a pinned sequence and a start time.

To begin, a reader claims a free slot by compare-and-swap, then under
the mutex copies the published state and stores its start and pin; no
free slot is `Busy`. The checkpoint scans the slots under the same
mutex: it skips a slot not active or not yet pinned, moves one older
than `snapshot_max` (default 30 s, ceiling 300 s, by the clock's
monotonic time) from active to revoked by compare-and-swap and ignores
its pin, and takes the oldest of the rest. A snapshot's drop clears
its pin, then frees the slot under the next generation, so a later
owner's pin is never undone and a stale compare-and-swap never revokes
the later owner. Readers take the mutex only to begin; the writer takes
it to publish and to scan.

Each read through a snapshot first checks that the slot still holds
the snapshot's word and its age is within the limit, else it ends
`SnapshotExpired`. Revocation needs no acknowledgement, and a read that
passed the check and is revoked during it is still safe: it follows only
pointers carrying checksums (section 3), and a page is accepted only
when its frame's sealed checksum and kind, or the bytes read, equal the
pointer's. A block reused after a reclaim that ignored the pin holds
another page or one being written, so the read gets exactly the page it
named, correct for its state, or a mismatch. Any error of a read is
reported as `SnapshotExpired` when the snapshot is invalid by the time
the read returns. So a revoked reader never returns wrong data, never
reports `Corrupt` for reuse, and one stuck reader costs at most
`snapshot_max` of deferred reclamation and bounded space. An engine
revokes its snapshots as it detaches, its unwritten pages going with
it (section 6), and one attaching to the same `Db` every snapshot
still held, a view's among them, since recovery may reuse their
blocks; it admits new ones only after recovery's checkpoint. Revoking
the oldest slots under release-queue pressure is not built.

The age takes a clock reading, a system call on some clock sources
(1.35 µs on `hpet`, section 20), more than a cached row costs. So a
caller that bounds its own run may judge the snapshot whole once and
then read with the word alone (`Snapshot::within`): a query's page does
(section 13), so its reads take no reading. Such a page may read past
the age limit by its own running time, which its plan's bounds and its
deadline hold (sections 13, 16); revocation still ends it at its next
read, and its reads are as safe as a revoked reader's. Every other
reader, a hold's stream among them (section 17), judges the age at
each read.

A snapshot reads trees by id: `get`, `tree_info`, and resumable
cursors that stay valid across groups and checkpoints for as long as
the snapshot is. A `Reader` (`Snapshot::reader`, or `within`) reads a
tree by a handle holding its root, read once from the directory and
refused by any other snapshot, of its store or another's (each store
open in the process numbered apart), so a get descends that tree
alone; its cursor is refused when opened as its reads would be. A
reader's miss may write a dirty victim; a failure of that write fails
the store, as any write does (section 7). This is
MVCC by root versioning: no per-row versions, no vacuum, no visibility
checks.

### Page cache

A fixed array of frames allocated at open: at least 1,024, default
8,192 (64 MiB). A frame is a block of bytes under an `RwLock` with its
address, an atomic pin stamp beside it in what was padding, so that a
hit reads it on the line it reads the address from, and its state
(free, loading, clean, dirty, unsealed), and an atomic reference bit.
A fixed-capacity open-addressed table in 64
mutex shards maps address to frame: Fibonacci hashing, linear probing,
backward-shift deletion, per shard the power of two at or above 4
slots per frame / 64, at least 16, one slot always empty. A shard that
fills answers `Busy`. A frame (8,232 bytes) and its four table slots
(48) come to 8,280 bytes.

A hit is trusted when, under the frame's read lock, the frame still
holds the address, is sealed, and its stored checksum and kind equal
the pointer's; a frame found reused is looked up again, and an
unsealed frame or another checksum is a mismatch, `Corrupt` (a revoked
reader's `SnapshotExpired`). Readers hold a frame's read lock only
while searching or copying out of it: a cursor copies its leaf and a
point lookup its value, and no caller code runs under a frame lock. A
read that fails changes nothing the reader holds. A miss takes a
victim, maps the
address to it under the shard lock and keeps it write-locked while it
reads the block, verifies it against the pointer that named it and
checks it (section 8), so concurrent misses of one address wait on one
frame instead of loading two; a failed load unmaps it. Eviction is a
clock sweep using `try_write`: locked, loading, unsealed and pinned
frames are skipped, a referenced one gets a second chance, and a dirty
one is written to its address before it is unmapped. After four full
sweeps without a victim the caller gets `Busy`.

A pinned frame holds a page the writer's running program has reached
(section 12, the resend contract). Each run takes a fresh `u32` stamp,
which the cache holds as live while it runs and a frame takes when the
run first reaches its page, under the frame's lock: a hit stamps it
under the read lock, a load under the write lock. An eviction reads
the live stamp only once it holds a frame's write lock, never at the
start of its sweep: the lock orders a stamp, and the start of the run
that made it, before the look, so a sweep begun before a run cannot
evict what the run stamped since. The live stamp is published with
release and read with acquire. A frame whose stamp is the live
one is not evicted, and a run counts each frame it stamps, so a page
counts once however often it is read: a stamped frame keeps its
address while the run lasts, and a miss is always a page not yet
reached. Ending the run clears the live stamp, which releases every
pin at once whatever ended it; a guard clears it on unwinding too. The
stamp that comes round after 2^32 runs first clears every frame's,
and a frame the clock hands out for a load is cleared too, so no page
inherits a stamp from a frame freed while a run was live. Nothing but
the live stamp's run is pinned: readers, queries and a re-run's reads
stamp nothing, and a hit that stamps nothing costs one branch.

The writer installs an unsealed page at an address it allocated,
replacing any frame for that address, mutates it in place, and seals
it, which fills its checksum and makes it dirty; it may also discard
one, and forget the frame of any address without writing it. For a
checkpoint the writer writes every dirty frame to its address and
marks it clean, without syncing.

A released page's frame may stay cached, dirty or clean, after its
block left the tree. A released block is reclaimed only by a checkpoint
after it wrote every dirty frame (section 6), so a frame of a reclaimed
block is clean, is never written again, and is replaced by an install
at its address; a block reused for a blob extent is therefore never
overwritten from the cache. A discarded group's blocks are freed at
once, and their frames are forgotten first. Locks are taken frame,
then shard; no thread waits for a frame while it holds a shard and
eviction only tries frame locks, so the cache cannot deadlock.

Rejected: the kernel page cache alone via `pread` per access (a syscall
and a copy per node visit, and unwritten pages need a home anyway);
`Arc` per page (an allocation per load).

### Memory

Everything is allocated at open through td-alloc under one `Budget`
whose limit is computed from the configuration and the schema limits
(section 13); a child budget per subsystem. After open no request path
reserves: per-connection arenas, the writer's overlay, the group
buffer, the release queue, reader slots and plan storage are fixed. The
schema's child holds room for two schemas, their sources, catalogs
and plans, so a migration (section 15) builds the new beside the
active one; at open the server reads the stored source and parses and
plans it there again (plans are not stored). An
exhausted arena is a typed error (`Busy`, `Budget`, `TooLarge`), never
growth. Steady-state tests share one finite setup allowance between the
cache and execution machinery. They exhaust its remaining attempts before
running the workload. Simulated storage has eight setup attempts for the
two images, write order and five bitmaps.

| Region | Size |
| --- | --- |
| Page frames | `cache_frames` × 8,280 B |
| Connection slot | 768 KiB: request, response and execution arenas of 256 KiB |
| Thread stacks | 1 MiB per connection thread |
| Free set | 6 bitmaps of `max_blocks` / 8 B, 40 B a bitmap or index page of it, 512 KiB group log, 512 KiB of release births |
| Reader slots | 24 B each |
| Writer overlay and group buffer | 16 MiB + 8 MiB, and 66 KiB for a transaction's blob changes |
| Writer values | 1,088 KiB: 64 KiB for a get's and each of 16 cursors' value |
| Recovery's entry checksums | 16 B per log sector while recovery runs: 512 KiB for the default ring, 8 MiB at most |
| Schema sources | 2 × 1 MiB |
| Schema trees | 2 × 20.5 MiB, and 4.5 MiB while one parses |
| Plans and catalog | 2 × 4 MiB |
| Release queue, blob reservations | 2 MiB |
| Upload trigram sets | 352 KiB per upload or ticket the roles may hold |
| Answered results, maintenance | 1 MiB + 32 KiB |

`max_blocks` is the larger of the engine's maximum
(`DbConfig::max_blocks`) and the store's size, in blocks: the server
opens a store for its `max-size`, 64 GiB by default (its own size under
`max-size 0`), an offline growth for its target, a recovery for its
store's size, and at each reopening to grow twice it, or the growth's
target when larger (section 17). The
six bitmaps come to 96 KiB a GiB of it: 768 KiB for an 8 GiB store,
6 MiB for the server's default maximum, 12 MiB at 128 GiB, 96 MiB at
the ceiling, 1 TiB. A verify, backup or export holds one bit a block
more, 16 KiB a GiB of the maximum.
Capacity past the store's size is reserved at open and untouched until
growth uses it. Tests state a small maximum.

With defaults (8,192 frames, 128 slots) that is about 280 MiB. The
execution arena holds a statement's working memory, which planning
bounds (section 13). The schema module and the planner take their
arenas from the schema's child budget and return their scratch when
they finish. A validated tree keeps an entry per source token of each
node kind, about 450 bytes a token (1.2 MiB for td-mta's schema), at
most 20.5 MiB at the 65,536-entry cap; its parse holds 72 bytes a token
more, at most 4.5 MiB, until it ends. Plans keep at most 4 MiB, their
scratch included while they are made.

As built (section 16) a slot holds three 260 KiB frame buffers and 1,024
blob handles, 821 KiB. Beside them, outside the budget with the slot
tables the service root admits, each slot keeps its `Txn`'s persistent
statement ids, 520 of 4 bytes: 264 KiB over the default 130 slots,
1.0 MiB at the most, 510. Executors are not per slot but a pool:
`executors` of them (default the connections, at most 16) that the
connections' queries share, each role within its share and a query
finding none waiting for one at most 100 ms and then answered `Busy`
(section 16), and the writer's own, which runs every group's commands
and the trigram steps. One is about 2.2 MiB for a small schema (its
arena, row and key scratch, foreign key queue and continuation state,
which section 13 sizes) and is held to 8 MiB: a `Prepare` whose
schema's executor does not fit is refused, so that no activation
leaves a server that cannot start its pool. The budget's ceiling is

```text
(connections + 2) × 821 KiB      every slot's buffers, the admin's two
+ 3 × 1 MiB                      the admin's sources and the writer's
+ 2 × 32 MiB                     the active schema and a prepared one
+ (executors + 2) × 8 MiB        the pool, the writer's and a builder's
+ 11,723 KiB                     an audit's executor and buffers
+ max(8 MiB, V(max_blocks))      its bitmap and pages, for the largest
                                 size; V is `verify::budget_for`
+ 8,196 KiB                      the archiver's entry, with `archive`
+ sets × 352 KiB                 the uploads' trigram sets
```

The audit's two terms come to 19,915 KiB up to 481 GiB (63,111,168
blocks, which the 8 MiB covers) and 28,595 KiB at 1 TiB. The server
makes its budget once the store is open, for the larger of `max-size`
and the size its selected superblock counts, the engine's
`max_blocks`; the offline commands' is for the ceiling, since
`restore`, `recover` and `import` may make a store of it. With the
defaults (128 connections, 16 executors, no role) that is 335 MiB, and
343 MiB with an archive, 344 MiB under `max-size 1T`, rounded up; each role adds its
`uploads`' sets, 1.4 MiB at its default four;
`the_budget_is_the_documented_one` holds these figures to the code's
(`server::budget_limit`). The service root also admits reservations for
slot tables, the writer queue, both socket handoffs, the uploads' trigram
sets (taken after recovery) and each generation's executor and slot
tables. It allows unlimited attempts at startup. These
plain vectors spend attempts only when they acquire backing storage.
The service creates that root before opening its page cache. The frames,
shard tables, reader slots, upload buffers and B+tree writer scratch use
its reservation allowance. Offline opens reuse the command allowance when
recovery needs a larger cache. The simulator uses its run allowance.
The same allowance admits free-set bitmaps, group and transaction tables,
maintenance scratch, the recovery log buffer and recovery's entry
checksums. Creating a store admits
these structures, the free set at its largest, before extending empty
storage, and growth admits nothing. Reopening admits them
before repairing a superblock twin or installing the free set. Group processing only
writes within the capacities reserved at startup.
An upload's copy into the archive takes no
memory: it writes the frame it was sent. An upload's trigram set
(section 14) is a buffer of the server's: `sets` is every role's
`uploads` summed, at most `connections` × `uploads-per-connection`,
one for each upload or unlinked ticket the connections may hold at
once, since a role's connections hold at most its `uploads` together
and each connection its `uploads-per-connection` (section 16); so a
`BlobBegin` the shares admit always finds one. A buffer is the set,
65,536 trigrams of 4 bytes; the piece of 8,192 gathered before it is
sorted into the set; and the 16,384 trigrams last gathered, by a hash
of each, one found there again not gathered twice. It goes back to
the pool when its upload or ticket is dropped, refused or linked, and
at once when its set passes 65,536. Measured
with the defaults and a small schema the budget holds 148 MB, 115 MB
with one executor (2.2 MB each); the process is a few MB resident at
start, a buffer's pages touched as it is used. A connection thread's
stack is 1 MiB of address space, of which it touches what it uses,
and the writer's 8 MiB, of which a group takes about 97 KiB: one
table of 520 decoded calls of 184 bytes, which each member fills as
it runs, its requests' calls decoded again in order. The slots'
buffers are most of it and the first place to look for memory.

## 11. Blobs

A blob is an immutable byte string identified by its SHA-256, stored in
grid extents and referenced from `blob` columns. The blobs tree maps id
to `length:u64 refs:u64 chunk:u32` and a manifest: the extent list
(at most 64 runs of `start:u64 blocks:u32`) and one H128 per 64 KiB
chunk. The manifest is rows of the blobs tree (id 4), keyed id and a
part byte: part 0 holds the fields, the runs and as many hashes as fit
inline; parts 1 on hold 247 hashes each, 66 parts for 1 GiB. Rows,
not a page chain, so the tree's copy-on-write, sealing, discard,
replay and verification cover the manifest unchanged. Size limit:
`blob_max`, default 64 MiB, ceiling 1 GiB.

Write path, entirely on the connection thread, through the shared `Db`
(`begin_upload`, `Upload::write`, `Upload::end`):

1. `BlobBegin(length, sha256, timeout)`: reserve extents (contiguous
   when possible, section 6) under the free-set mutex, into one of 24
   slots allocated at open, 2 GiB reserved in total (`Busy`; short of
   room, `Busy` while the open group's claim, reservations, the
   caller's own included, or releases hold it and `Space` when nothing
   would free it, or `Space` if the blocks are available but the
   manifest cannot hold the extents, section 6), each
   with a deadline of at most 1 h. A dropped or expired upload or ticket
   gives its extents back. Expired slots are swept before each group
   and by each `BlobBegin`, never one writing or held by the open
   group. Uploads begin only while an engine serves; one detaching
   forgets them all, after any write in flight ends.
2. `BlobData` frames of at most 64 KiB are written in order at their
   extents (`Storage::write_at`), what is not synced before it comes to
   more than one part (section 7, "Written in parts"), so a frame waits
   for at most one part's sync; the thread hashes as it goes and,
   while the active schema has a trigram index on a blob column,
   extracts the blob's trigram set from the bytes written (section
   14), which its ticket carries to the writer. Each
   write first marks its slot writing under the uploads' mutex, if the
   slot is still its own, at its generation, and within its deadline,
   and clears the mark after: nothing frees the extents of a write in
   flight, so no write lands on blocks another upload or the writer
   took. A write error fails the store.
3. `BlobEnd`: length and SHA-256 must match (`Invalid`, extents given
   back); the thread syncs what is left, so the writer's later group sync
   does not pay for these bytes, and a failed sync fails the store
   (section 7);
   the reply is a ticket valid on this connection. Under an archive
   (section 17) each `BlobData` is also written to `upload-SLOT.tmp`
   in the archive's directory, and at `BlobEnd`, the store's upload
   ended, that file is synced, hard-linked as `blob-SHA256` (a link
   never replaces a name) and its temporary name removed, and the
   directory synced, before the ticket is answered. A file of the name
   there already, as the client always uploads, is read back: kept,
   its inode unchanged, when its length and SHA-256 are the upload's,
   so a recovery or verify reading it beside the server is never
   refused for the copy changing; replaced by a rename only when
   damaged, which a reader would refuse anyway. Kept or replaced, its
   bytes are synced and then the directory, as for a new name, before
   the ticket is answered: the upload that made it may not have synced
   it yet, or had its sync fail. A duplicate upload so
   costs its bytes read back too, and only a duplicate does; the
   archive's filesystem must take hard links. Its failure at any step
   drops the ticket, giving its extents back, and answers `Busy`; the
   archive's failure never fails the store.
4. A transaction passes the ticket as a `blob` parameter; the engine
   takes `BlobChange::Add` or `Remove(id)`, at most 1,024 (section
   12), applied before its tree operations, gains first. A ticket that
   is spent, released or expired, or removes beyond the references held
   plus gained, are `Invalid` before anything applies: every ticket is
   checked first, then each id's balance once, the changes' positions
   sorted by id, so each manifest is read once and in key order. The
   writer emits `blob_link` if
   the id is new, or gives the duplicate's extents back if not, and
   `blob_ref` for each reference gained or lost. One ticket named twice
   links once. At zero references the manifest is deleted and the
   extents released at that commit. Linking happens inside the writer's
   group, so a discarded group must undo it: the free set's group log
   records each link and give-back, and rollback returns those runs to
   reserved. A re-applied member must find what its first pass found
   (section 12), so nothing that can change while the group runs
   decides it: a ticket a discarded member took is **held** by the
   group, past its deadline and its ticket's drop, until the group
   ends; deadlines are judged at the time the group began; and the
   free set's claim (section 6) keeps uploads off the blocks the group
   counted on. When the group ends, committed or discarded, the tickets
   it linked are spent and those it holds are unlinked again, or
   released if dropped.

A blob column is set only from a `blob` parameter, the call's own
upload, or to null: a schema copying one from a stored row, through a
let or an expression, is refused (section 13), so a reference is
gained only with a ticket for its bytes.

The client always uploads; whether the bytes already existed is not
revealed, so a role cannot probe for another's content. Rejected: blobs
as chunk rows in a tree (PostgreSQL's shape in td-mta: every byte
passes through the log and the writer); a file per blob (a second
durability domain with directory syncs, not covered by snapshot or
backup atomically).

Read path: a query that returns a `blob` column yields a handle bound to
the connection's snapshot (`Snapshot::blob`, a `BlobReader`).
In a `Begin` snapshot, a successful page grants its handles until
the snapshot ends. A page that would take the snapshot past 1,024
distinct handles aborts `Handles`. A refused page grants none and
preserves earlier grants while the snapshot lasts. Repeated ids cost
no slot. A query outside `Begin` grants no handles and has no such
limit. To read more, open a new snapshot and check the application
state again.
`BlobRead(handle, offset, length ≤ 256 KiB)` verifies each touched
chunk against the manifest before sending; a mismatch is
`BlobCorrupt` naming the blob and chunk, and no byte of the read is
returned. A
role cannot read a blob by id; reach is whatever its granted queries
return. Extents released by later commits stay intact while the
snapshot is pinned.

## 12. Transactions

There are no interactive write transactions. A client sends one `Txn`
message: an operation id, the store epoch, an expiry, a deadline, and
1 to 520 calls of declared commands with their parameters. The writer
runs the calls in order against the newest state and commits all or
none. Write transactions are therefore strictly serializable, and the
writer never waits on a client.

The call count is sized for td-mta's largest Email/set flag batch, 256
updates over 256 affected mailboxes, which must publish as one
transaction with one sequence advance: a split batch would advance the
sequence per part, show readers its parts' states and hold its
`ifInState` for the first part only. A `for` walks one array (section
13), so a call is what pairs a mailbox with its emails, one a mailbox
gained and one a mailbox left beside eight other calls: 8 + 2 × 256 =
520. A call's own cost is fixed and small: its frame's two-byte
statement, the eight bytes of id and length it adds to the canonical
bytes the digest covers, a four-byte statement id in its connection's
slot and in the receipt and a decoded call in the writer's one table
(section 10). Every bound on work (visits, row writes, tree operations,
log payload, storage reads, foreign key checks, the result, the
deadline) is the transaction's, whatever its calls; a call index is a
`u16`.

Blob changes are sized for td-mta's largest destroy: its batch of 256
emails, whose bodies each retire with three derived blobs (the part
table, the search row's fields and its text), 4 × 256 = 1,024 changes
in one transaction for the same reasons. A change's own cost is fixed
and small: 64 bytes in the engine's one table of changes and a
two-byte position in its validation scratch, 66 KiB allocated at open
(section 10), and nothing per group member, connection or receipt; and
its log bytes, 37 for a reference lost and a link's for one gained,
counted in the 4 MiB as it is made (1,024 losses log 37 KiB).
Validation sorts the positions by id (section 11), so 1,024 changes
take some 10,000 comparisons. The manifests the losses name are read
there, part 0 of each, outside the 256 storage reads: those reads are
bounded by the cap alone, at most 1,024 leaf reads in the writer, in
key order. Two costs of a last reference are not reserved but guarded,
as application is ("Execution in the writer"): its manifest rows, 1 to
67, deleted outside the tree-operation count under the cache guard;
and its extents, at most 64, queued for release under the
release-queue guard, checked before the manifest's deletes and again
after them, since the pages they replace may have taken the room. A
transaction losing the last reference to 1,024 blobs of 64 extents
each would need the whole 65,536-run queue and leave no room for
the checkpoint. A transaction refused during application as the
first member of a group for exceeding the release queue (empty at
its start), the group's allocation limit or the unsealed half of the
cache aborts `Footprint` at call 0. A prior group member or, for the
queue, earlier queued releases could account for that pressure, so
those refusals stay `Busy`. Bulk releases occupy no queue slots. A blob
has 64 extents only when its upload found no larger free run; one
uploaded into contiguous free blocks has one. Replay and the archive
apply a record's ops without counting them.

Table-row writes are sized for replacing one email whole, which
must fit one transaction for the same reasons: its 256
memberships and 1,024 keywords replaced by 256 memberships and 1,022
keywords (leaving room for `$seen` and `$flagged`), the 512 mailboxes
touched, and the mailbox counts each membership gained or
lost moves (two or three rows) and each it holds when its email turns
read (two), some 5,400 rows: 8,192 a transaction. Planning holds a
statement's own to 4,096 (section 13), so only several calls reach the
transaction's. A row write's own cost is a count: its tree operations,
log bytes and pinned pages are bounded and guarded as any write's, and
nothing is allocated for it.

Read-modify-write is a snapshot read, client computation, then a
transaction whose commands begin with `require` guards on what was
read, typically an account's sequence. A failed guard aborts with the
command's declared code and the client starts over from a new snapshot.
This is optimistic concurrency with the application's own version
column as the serialization point; a command can also do the whole
step server-side (`update .. set sequence = sequence + 1 .. returning`).

This is the store owner's decision, taken knowing that every td-mta
publication flow is restructured by it. Rejected: interactive
transactions with a deadline (the single writer
would idle for up to that deadline per slow or dead client, a
head-of-line stall PostgreSQL only avoids with multi-writer row locks);
row locks and multiple writers (a lock manager, deadlock handling, and
write-write MVCC, for throughput td does not need).

### Execution in the writer

Each transaction runs against an **overlay**: an ordered write set of
tree operations (table rows and the index entries, blob reference
changes and cascades they imply) consulted before the tree by every
read in the transaction. Constraints are checked against the overlay:
`check` and uniqueness per row, foreign keys once at the end. Only a
transaction that passed everything is applied. The overlay is then the
log record. A failed transaction leaves no trace and does not disturb
its group.

A transaction is a **program** (`txn::Program`) the writer runs with a
`Tx`: `get` by tree and key; up to 16 cursors, forward or reverse
between two bounds (an edge, or a key included or excluded); `put` and
`delete`, each a table row or another entry (`Write`); `tree_new` and
`tree_drop`; blob reference changes; and `result`, appended into the
request's 16 KiB answer slot, which the receipt stores. Reads see the
group's newest state, unsealed pages included, under the overlay: a
put replaces the tree's row, a second put the first, a delete hides
it, and a tree dropped or created again hides every earlier row. A
cursor seeks the overlay afresh past its last key each step, so it
sees a write made ahead of it and not one behind. It reads the tree's
next leaf when asked for the row there, never ahead. A cursor that
returned its end stays ended, whatever is written after, and so does
one whose tree is created or dropped since it opened. Tree operations
decided before the request are the built-in program `txn::Ops`, not a
second path.

The overlay is preallocated at open for the bounds below: 32,768
entries sorted by tree and key over a 4 MiB arena of keys and values
(a rewrite appends only its value), 8,192 distinct trees created or
dropped, the cursors' key and value buffers. Nothing grows on the
request path.

Each call is checked against the group's state under the overlay: the
tree exists (or, for `tree_new`, does not), id 0 is the engine's own,
ids 6 to 15 cannot be created, the engine's trees (blobs, receipts,
receipt expiry) take no client operation, at most 4,096 trees of which
the client may hold 4,093, room for the engine's three kept until they
exist, and the key and value limits. A refusal stops the program
with `Stop::Error`; the program stops itself with `Stop::Abort`, a
declared constraint (`Constraint(call, code)`, the schema's
`abort NAME = N`, code 0 for an undeclared one), and the engine's
bounds stop it with `Budget`, `ReadBudget`, `Footprint` or `Deadline`.
During execution each names the call last set by `Tx::set_call`.
The first stop sticks: every later call
returns it and the engine answers it whatever the program returns, an
abort `Aborted` and a refusal `Rejected`, with nothing applied and the
group going on; a fatal error fails the store.

When the program returns, the engine checks its record's size against
the payload bound, the receipt included, then its blob changes
(section 11), then room in the group: one that does not fit the open
group closes it and runs again in the next. Applying is canonical:
blob changes, drops of trees the group held, creations, rows in key
order (a delete in a tree the transaction created is left out), then
the receipt.

A program must be deterministic given what it reads through `Tx` and its
parameters. Its only clock is `Tx::now_ms`, the group's clock, fixed for
the group and kept when it is applied again; no counter or other state
may outlive a run: a pending migration's hook (section 15) reads its
passes' cursors afresh each run, and a build step its cursor and the
counters it limits rows by. Between client groups the writer runs
maintenance, merges and vacuums, and a pending migration's work in the
order `Builder::work` names. `Tx::commit_seq` is the sequence it
commits at if it commits, one past the last commit before it, the same
when applied again; an activation's ledger row records it.
Re-applying a discarded
group (below) runs each member's program again from scratch against the
same state, without the deadline and storage-read bounds, which it
passed once. The engine keeps a digest of each member's record and
result from the first pass; a re-run that writes or answers otherwise
fails the store, since the members judged after it saw the first.

Application is guarded, not reserved for the worst case. Before each
transaction, if unsealed pages pin more than a quarter of the cache, or
the group is full, the engine closes the group (seal, log, sync,
publish) and starts the next. Before each put, delete, `tree_new` and
`tree_drop` it requires that the group's pinned frames plus 17, and a
put's overflow pages, stay
within half the cache, and that blocks, release-queue room and group
allocations remain for the operation (none for a drop's pages, section
6), for one directory update per tree the group changed, this one
included, and for a checkpoint after it, and beyond those the part of
the space reserve the transaction may not use (section 6). A write
exceeding a fresh group's allocation or cache allowance, or its
initially empty release queue, aborts `Footprint` at call 0. An empty
queue refusal does not press for a checkpoint or revocation of a hold.
A block shortage with no releases pending before the transaction
answers `Space`. Other pressure answers `Busy`.
A transaction refused before it changed anything is
rejected alone and its group continues. On a refusal part way through,
or any other discard-class error mid-transaction, the engine discards
the group (section 8, "Writer failure") and applies the group's earlier
transactions again, so they still commit with dense sequences and the
failing one alone is refused. They applied once against the same
state, and what uploads may change meanwhile cannot decide them again
(section 11); readers pinning the cache still can, so only for room.
Nothing of a group is durable or published before it closes, so a
re-applied member refused again `Busy` or `Space` does not fail the
store: the engine discards the group whole, leaving the trees, the
free set, the claim, the blob bytes linked and the tickets as at its start,
and answers every request from the group's first on
`Busy("group abandoned, retry")`, but for answers no group state
decided (a request's own size, another epoch, an expiry over 24 hours
ahead), which stand; groups the call closed before stand.
Any other refusal on re-apply means the engine decided otherwise than
it did, and a retry could loop for ever: like a re-applied member's
I/O error or damage, and any write or sync error, it enters `Failed`.
A failed page read on a first pass aborts its transaction only.

Sealing writes the directory updates the group owes after sealing its
trees, whose frames are then evictable. When unsealed pages pin a
quarter of the cache it seals the directory between updates; a later
update copies what was sealed, within the blocks and releases reserved
per owed update. So no transaction a client sends can make sealing
fail: only an I/O error, damage read during sealing or a poisoned lock
enters `Failed`.

A group's pages are born at, and the pages it supersedes released after,
the group's first commit sequence: the last is not known when the group
begins, and since every snapshot and checkpoint is a group boundary any
sequence of the group is equivalent there.

Sealing writes each changed tree's entry into the directory, key the
tree id `u32` big endian:

```text
0   24  root     pointer, null for the empty tree
24  1   height   0 for the empty tree
25  1   kind     tree_new's tag, opaque to the engine
26  8   rows
34  8   pages    exact: the free set's net change per operation
42  8   bytes    key plus value bytes of every row
50  8   overflow of pages, those holding values (section 8)
```

A drop reads a tree's leaves, for their overflow pages, only when its
`overflow` is not zero; otherwise its internal pages name every block.

Bounds per transaction, counted as the program calls, so its record's
receipt and blob-link operations are outside the counts and within the
payload: 65,536 row visits; 256 storage reads, the directory's pages
and values' overflow pages included; 8,192 table-row writes; 32,768
tree operations (every put,
delete, creation and drop, a rewrite counted again); 4 MiB of log
payload, counted per call from the record's fixed cost and once more
exactly when the program returns; 16 cursors open at once; 8,192
distinct trees created or dropped; 1,024 blob changes; a 16 KiB result. One
past the storage reads aborts `ReadBudget`, past the others `Budget`.
A visit is one each: a get; a row of the tree
a cursor reads within its range; an overlay entry a cursor passes or
yields (a row only the overlay holds, a delete, a dropped tree's stale
row); a cursor's end, and each step after it. So an index entry and the
row it leads to, read by the planner, are two. A cache miss in the
writer stalls every commit, so the 257th aborts before it reads; the
pages loaded stay cached and a retry proceeds. Only `ReadBudget`
permits a bounded resend to warm the cache. A `Budget` abort,
including the count and byte limits on queued foreign key checks,
requires a change to the request or state.

That is the resend contract, and it binds every operation: every
transaction td-db admits commits within a bounded number of sends or
is refused deterministically, never aborts `ReadBudget` at every send.
Each send reads at most 256 pages the cache lacks, so sends converge
only while the pages earlier sends read are still cached. Two rules
hold that:

- A send's program pins every distinct page it reaches, a hit or a
  load, sealed or unsealed, the directory's and overflow pages
  included (section 10, "Page cache"). Nothing evicts a pinned page
  while the run lasts, neither the run's own loads nor a reader's, so a
  send never evicts what it read before, and the next send, reading
  the same pages in the same order, hits all of them before its first
  miss. Without the pins the clock evicts a send's first pages to load
  its last once its pages near the frames, and every send after misses
  them again, for ever.
- A program may reach at most half the cache's frames in distinct
  pages, `Cache::txn_pages`, 4,096 at the default 8,192 frames and 512
  at the least, 1,024. The next distinct page aborts it `Footprint`,
  naming its call, before the page is read or a storage read taken, so
  the refusal falls at the same page of the program's reads whatever
  the cache holds and is the answer at every send that reaches it.
  What a run reads is the state's, its group's earlier members
  included: a tree one of them looked up is found without the
  directory's pages, so within those few pages of the bound one send
  may be refused and another, grouped otherwise, commit.
  Half leaves, beside the quarter an open group's unsealed pages may
  pin when a transaction starts, a quarter of the frames for readers
  and the program's own loads. After `Footprint`, the same
  request at the same cache size ends the same way, and a client sends
  a smaller one, or a larger cache serves it.

So a transaction whose program reads P distinct pages, P at most
`txn_pages`, commits by its ceil(P / 256)th send, and one reaching more
is refused by the send that reads past them, which needs no storage
read of its own: at most ceil(`txn_pages` / 256) sends either way, 16
at the default cache and 2 at 1,024 frames, while other work evicts
none of its pages between sends. Between its sends a transaction's
pages are unpinned, each with the clock's second chance, and other
work's loads (readers' misses, other transactions, application) can
evict them; each one evicted costs a later send a read, so sends still
progress while others evict fewer of its pages between two sends than
its 256 reads. Pinning across sends, which would hold the bound under
any load, is not built: it needs state per operation that outlives a
send, and a release for a client that never sends again.

The pins are the run's alone. They are taken when a program's first
pass starts and released when it returns, however it ends: committed
(application, which may evict them, comes after), aborted, refused, an
error that fails the store, or unwinding. Nothing outlives the run, so
a lost connection holds no pin and needs no release. A re-run of a
discarded group's member, which passed both bounds once against the
same state, pins and counts nothing. `Engine::pages` gives the
distinct pages the last first pass reached, what a client measures a
shape by; a server reports `txn_pages` in `Ready`'s limits (section
16), so a client learns the bound of the configuration it talks to.

No command's reads may grow with what one row holds, since a refusal
grows with it too. A trigram row's delete reads at most three of its
pending parts however many it has (section 14): one reading all 69, 69
leaves, would put a destroy of 256 fully pending rows at some 17,700
pages, refused below 35,400 frames. Application reads the rest outside
the 256 storage reads and the pinned pages, as it reads a lost blob's
manifest rows (above), within the tree operations the program
counted. The planner's bounds do not hold a transaction's pages: its
65,536 visits may each reach another leaf. Whether a command's pages
fit is a matter of the data it reads, so such a transaction is refused
`Footprint` at run time, deterministically, rather than at planning.

A transaction whose
deadline, on the monotonic clock, passed in the queue is dropped unrun
(`Deadline`, call 0); one passing while it runs aborts `Deadline` at its
next call. Each call of a transaction with a deadline reads the clock
for it; one without (`u64::MAX`: the writer's merge, vacuum and build
steps, the admin's requests, a discarded group's members run again)
reads it at none, since on some clock sources a read is a system call
and a vacuum step makes some 65,000 calls.

### Outcomes

The engine's own answer per request is `Committed(commit_seq)`;
`Aborted` with `EpochChanged`, `Expired`, `Mismatch`, `Abandoned`, or
the transaction's `Constraint`, `Budget`, `ReadBudget`, `Footprint` or `Deadline` and its
call (0 for application), or its `SchemaChanged` (section 15);
`Rejected` with an engine refusal, nothing applied (`Invalid`, `Space`,
`Busy`); and, for `Resolve`, `Absent` or `Forgotten`.

The server answers a `Txn` `Committed(commit_seq, results)`;
`Aborted(reason, call, code)`, the reason one of `Constraint` (with
its declared code, or 0), `Budget`, `ReadBudget`, `Deadline`, `Space`, `Invalid`,
`Expired`, `Abandoned`, `Mismatch`, `EpochChanged` or `Footprint`;
`SchemaChanged`, a frame of its own; or a refusal such as `Busy`.
Section 16,
"Protocol", gives the frames and the one table of what the client
makes of each answer: `Committed`, `Aborted`, `Refused`, `NotSent`
(not wholly written) or `Unknown` (sent, and its fate not known), each
classified committed, not applied, retry or resolve, by whether the
send repeats an operation an earlier send left unknown.

`Resolve` turns `Unknown` into `Committed` or `Aborted`, into `Absent`
(never applied, and now fenced), or into `Forgotten`: no proof either
way, to be reconciled from application state. A `Resolve` answered
`Aborted(Mismatch)` is definite about the other operation's receipt it
found only: it neither proves nor fences the asked one.

### Receipts

Uncertainty is resolved by the engine, not by application tables. The
receipts tree maps (role id `u16`, `op_id`) to the request digest,
`commit_seq`, `expires_ms`, the schema version, the persistent ids of
the statements called, one a call, and the transaction's result (at most
16 KiB). Its head is one row of at most 2,141 bytes, a list format 1
stores could not hold (section 3). The
receipt is an ordinary put among the transaction's own operations, so it
commits, replays and ships with them.

```text
receipts (3)  key role:u16be op_id[16] part:u8
  part 0      status:u8 (0 committed, 1 abandoned) digest[32]
              commit_seq:u64 expires_ms:u64 schema_version:u64
              result_len:u16 n:u16 statement:u32*n
  part 1..5   result, 3,968 bytes each but the last
  (0, 0, 0)   the receipt horizon, u64
expiry (6)    key expires_ms:u64be role:u16be op_id[16], empty value
```

Values are little endian; a fence's digest is the fenced expiry,
`u64`, then zeros. A result is split into rows of at most 4,000 bytes,
each inline (section 8). The engine creates both trees within the
first transaction that writes a receipt, and refuses every client
operation on them, as on the directory.

The engine takes role and statement ids from the server as opaque
persistent ids and stores and compares them; grants are the server's.
`run_group` takes transactions and `Resolve`s in one queue, so a fence
commits in its group like a transaction. For a `Txn` it checks, in
order: the request's own bounds (a role, at most 520 statements), the
epoch, the 24-hour bound, the receipt, the expiry (past when below the
group's clock), the deadline, room in the log for its fixed record, then
runs the program (above); a `Resolve` needs room only for a fence. So a
resend is answered from its receipt while the log is full, without
running its program. A stored outcome comes back with the receipt's
result, copied into a buffer of 16 KiB per request allocated at open,
where a fresh commit's program wrote its own. The engine and every
snapshot also look up a receipt's head by role and `op_id` alone
(`receipt`), so that the server answers a resend before it executes the
statements again; `run_group` decides again against the newest state.

Role and statement ids are assigned by the catalog when a version
declaring them activates, from counters in the catalog head that each
ledger row records, and are never reused within a store. A role or
statement is the same one across versions by name: declared in both, it
keeps its id, whatever its body, parameters or grants became; a new name
takes the next id; a removed one's id is dead, and a role or statement
removed and declared again gets a new id. A first version numbers its
roles and statements from 1 in declaration order. They are not
declaration indexes, so a migration cannot move one role onto another's
receipts. At most 16 roles are live; ids are `u16` (role 0 is never
assigned, and 65,535 is the admin's, under which activations' receipts
are filed) and `u32`, and a store that exhausts them is exported and
imported, which renumbers them and drops receipts. Two roles presenting
one `op_id` name two operations, and neither can read, replay or fence
the other's.

The request digest is computed by the engine: SHA-256 over the role id
(`u16` big endian), the store epoch, `expires_ms` (`u64` big endian) and
the server's canonical encoding of each call's statement id and
parameters; the client sends none. The expiry is part of an operation's
identity: a resend must carry the original's. One under another expiry
is another operation, `Mismatch` while the receipt lasts and applied
again once maintenance has deleted it.

- A `Txn` carries the store epoch the client read at `Hello`; another
  epoch aborts it with `EpochChanged`, definitely not applied. It is
  then authorized as any other: its role must hold each called
  statement. If (role, `op_id`) has a receipt with the same digest it
  returns the stored outcome and applies nothing, even past its expiry
  (the receipt is looked up before the expiry is checked); with a
  different digest it aborts with `Mismatch`. The digest covers the
  calls and the expiry, so a replay names exactly the statements the
  original called and must hold all of them. A fence for its `op_id`
  aborts it `Abandoned` if it fenced the `Txn`'s expiry, else
  `Mismatch`.
- An answer to a resent `Txn` is definite about that request only. A
  resend of an `Unknown` operation answered `Expired`, `Mismatch`,
  `EpochChanged` or `SchemaChanged` says nothing about the original,
  whose receipt may be gone or whose statements may have new ids or
  parameters after a migration: the client resolves it with
  `Resolve`.
- `Resolve(op_id, epoch, expires_ms)`, with the epoch and expiry the
  original `Txn` carried, goes through the writer queue and looks under
  the caller's role only. Another epoch answers `Forgotten`. A receipt
  found is returned with its outcome and `commit_seq` (a fence as
  `Aborted(Abandoned)`, so a second `Resolve` agrees); its result is
  included only while the role holds every statement the receipt lists.
  A receipt for another expiry (a committed one's own, a fence's the
  one it fenced) is another operation's: the asked one's receipt was
  deleted and its `op_id` reused, `Forgotten` at or below the horizon,
  or the caller passed a wrong expiry, `Aborted(Mismatch)` above it.
  That answer neither proves nor fences the asked operation: once the
  other receipt is deleted, a delayed `Txn` under the asked expiry can
  still commit. That is client misuse, as reusing the `op_id` is.
  With no receipt and `expires_ms` above the **receipt horizon** it
  commits an `Abandoned` receipt expiring 24 hours after the `Resolve`,
  later than any original could, and returns `Absent`: the original, if
  still in flight anywhere, will abort with `Abandoned` when it arrives,
  whatever its digest, so absence is proven, not sampled. The fence
  lists no statement, and its digest holds the expiry it fences. With
  `expires_ms` at or below the horizon it returns `Forgotten`: a
  receipt may have existed and been deleted, so neither outcome is
  proven.
- `expires_ms`, on `Txn` and `Resolve` alike, is at most 24 hours ahead
  (`Invalid` otherwise). The writer aborts a transaction past its expiry
  (`Expired`). A second tree, keyed by (`expires_ms`, role id, `op_id`),
  orders receipts by expiry: maintenance transactions between client
  groups delete in that order, at most 1,024 per transaction, receipts
  an hour past their expiry, and record in the same commit the horizon,
  the largest expiry deleted so far, under the receipts tree's reserved
  key (role id 0). A step is an explicit engine call (`maintain`), a
  group of one transaction that may use the space reserve. A step too
  large for the cache, the release queue, the group's allocations or
  the free blocks (`Space`) is halved, the rest left for the next: a
  smaller step needs fewer blocks, and it is what frees receipt space.
  One short of blocks a checkpoint would free returns `Busy` at once.
  Every receipt above the horizon is present. A caller that passes
  another expiry than the original's misleads only itself: a later one
  can turn `Forgotten` into a false `Absent` for its own operation; the
  fence's expiry does not depend on it.
- A removed role's id is dead; maintenance deletes its receipts in the
  same bounded slices, the caller naming the dead ids. They do not move
  the horizon, so a `Resolve` under a dead role could prove a committed
  operation `Absent`. That is safe only because a dead id is never
  reused and the server admits no session under it: the caller names
  only such ids.

The epoch changes only at restore, point-in-time recovery, import and
promotion (section 17); the first three also set the barrier. After one,
an operation issued before resolves as `Forgotten` and is reconciled by
the application, since the new store may hold its effects without its
receipt (import) or lack effects whose receipt the client saw (restore,
or a promoted follower behind its primary).

An all-zero `op_id` requests no receipt and is for operations that are
idempotent by construction.

## 13. Schema, statements and planning

A store has one schema: a source file that declares everything a client
can do. The server compiles it at migration, stores the source in the
catalog, and serves only what it declares. Clients compile the same
file into their binary, present its SHA-256 in `Hello`, and call
statements by declaration index with typed parameters.
`td-db-client/src/schema/tests/example.tdb` holds a copy of this
example, which the schema's and the planner's tests both read; a change
here updates it.

```text
store mail version 47;

role frontend; role relay;
channel relay_wake;
abort stale = 1;

table accounts {
    id        bytes(16),
    sequence  u64,
    floor     u64,
    primary key (id),
    check (floor <= sequence),
}

table mailboxes {
    account   bytes(16),
    id        bytes(16),
    name      text(1024),
    parent    bytes(16)?,
    role      text(64)?,
    changed   u64,
    primary key (account, id),
    foreign key (account) references accounts,
    foreign key (account, parent) references mailboxes,
    index by_parent (account, parent),
    unique index by_role (account, role) where role is not null,
}

table changes {
    account bytes(16), sequence u64, operation u32,
    kind u8, object bytes(16),
    primary key (account, sequence, operation),
    foreign key (account) references accounts on delete cascade(4096),
}

query changes_page(account bytes(16), seq u64, op u32) for frontend {
    select sequence, operation, kind, object from changes
    where account = $account and (sequence, operation) > ($seq, $op)
    order by key limit 128
}

command rename(account bytes(16), expect u64, ids [bytes(16); 256],
               name text(1024)) for frontend notify relay_wake {
    require one accounts where id = $account and sequence = $expect
        else stale;
    let seq = update accounts set sequence = sequence + 1
        where id = $account returning sequence;
    for box, n in $ids {
        update mailboxes set name = $name, changed = seq
            where account = $account and id = box;
        insert changes (account, sequence, operation, kind, object)
            values ($account, seq, n, 3, box) on conflict ignore;
    }
    return seq;
}
```

### Types and constraints

Column types: `bool`, `u8`, `u16`, `u32`, `u64`, `i64`, `time` (`i64`
milliseconds since the Unix epoch), `bytes(N)` (exactly N, N ≤ 1,024),
`bytes(..N)`, `text(N)` (at most N bytes of UTF-8 without NUL, ordered
bytewise), `blob`; N ≥ 1, and a variable bound N ≤ 65,535. A trailing
`?` admits null. A column may declare `default <literal>`, which an
insert omitting it stores and an older row format reads (section 15).
Parameters add arrays `[T; N]` of 1 to N ≤ 1,024 non-null elements.
There is no implicit conversion; arithmetic is checked and overflow
aborts.

Constraints: `primary key`; `unique index`; `check (expr)` over the
row; `foreign key (..) references table [on delete cascade(N)]`. Every
foreign key is checked at the end of the transaction, which subsumes
PostgreSQL's deferred and immediate modes for a one-shot transaction.
The referencing columns must be an index prefix, so a parent delete
checks or cascades by a bounded range; a cascade past N rows aborts.

Expressions: column and parameter references, literals, comparison
(including row comparison for keyset pages), `and or not`,
`+ -`, `is null`, `in (..)` and `in $array`, `len()`, `coalesce`,
`case`, `now()`, `caller()` (the role name), `exists(select ..)`,
`contains` (section 14), which stands only as a top-level `and`
conjunct of a `query`'s own `where`: not in an `exists`, a join's
`on`, or anywhere in a command, since only a query's caller verifies
its candidates. `now()` is the group's `now_ms`, one value per
transaction. Logic is SQL's three-valued logic.

### Statements

A `query` is one `select`. A `command` is a sequence of steps:
`require one|none <table> [using I] [where ..] [scan M] else <code>`;
`let name = <select or returning step>` (at most 1,024 rows); `for x[,
ordinal] in <array or let>`; `insert .. [on conflict ignore | on
conflict update set ..]`; `update .. set .. where ..`; `delete from ..
where ..`; `return`.
There is no loop but `for` over a bounded sequence and no recursion.
`for <roles>` is the whole privilege model: a role may call exactly
the statements that name it. There are no table or column grants;
a statement's projection and fixed predicates are the view.

- `using I` names the index a `select` source, `update`, `delete` or
  `require` reads by; without it the access path is the primary key.
  A trigram index is not an access path. A join is `join U [as b]
  [using I] [limit N] [scan M] on ..`: its own bounds, for each inner
  lookup, precede its `on`, so bounds after the last `on` are the
  select's.
- `require one` holds when at least one row matches: a lookup with
  `limit 1`, which a full unique key makes exactly one. `require none`
  holds when no row matches.
- `exists(select ..)` is a lookup with `limit 1`; it takes no `count`,
  `order by` or `limit`.
- A `let` used as a value projects one column (or is a `count`) and
  planning holds it to one row; if it has none the command aborts with
  `Constraint`. `name.field` reads a column of its row by item name:
  the item's `as` alias, else the column or parameter it is.
- A write's `returning` is read only through a let: a bare `insert`,
  `update` or `delete` step takes none.
- `for x, n in $array` binds each non-null element; over a let, each
  row, whose fields read as above. The ordinal `n` is a `u32` from 0.
- `return e, ..;` returns one row; `return name;` of a let returns its
  rows. `return` is the command's last top-level step.
- An insert names each column once; an omitted column is nullable,
  stored null, or has a default. `on conflict` is a primary key
  conflict; a unique index violation still aborts with `Constraint`.
  An insert's values do not see its row: they are read, an `exists`
  among them too, before its row's register is bound; `on conflict
  update set` and `returning` read the stored row. `on conflict
  ignore` returns before any check of the row it does not insert
  runs. `set` cannot change a
  primary key column. A blob column takes a `blob` parameter or null
  (section 11).
- A foreign key whose referencing columns include a null is not
  checked, as SQL's `MATCH SIMPLE`.

### Grammar

The schema source is UTF-8, at most 1 MiB, and holds no control
character but tab and line feed. `--` comments to the end of the
line. A name is an ASCII letter or `_` followed by letters, digits and
`_`, at most 64 bytes, case-sensitive; a parameter is `$` and a name.
An integer is decimal and fits `u64`. A string is `'..'`
with `''` for a quote, on one line; bytes are `x'..'` with an even
number of hex digits; each at most 65,535 bytes. Keywords are
lowercase. These cannot be names: `and as by case check contains desc
else end exists false foreign from in index is join limit not null on
or order primary returning scan select set then trigram true unique
values when where`; every other keyword is read only where the grammar
expects it, so `role`, `name`, `key` and `kind` remain column names.

```text
schema   = "store" name "version" int ";" { decl } ;
decl     = "role" name ";" | "channel" name ";"
         | "abort" name "=" int ";" | table | query | command ;
table    = "table" name "{" item { "," item } [ "," ] "}" ;
item     = name type [ "?" ] [ "default" literal ]
         | "primary" "key" keys
         | "foreign" "key" "(" names ")" "references" name
           [ "on" "delete" "cascade" "(" int ")" ]
         | [ "unique" ] "index" name keys [ "where" expr ]
         | "trigram" "index" name "(" names ";" name ")"
         | "check" "(" expr ")" ;
keys     = "(" name [ "desc" ] { "," name [ "desc" ] } ")" ;
names    = name { "," name } ;
type     = "bool" | "u8" | "u16" | "u32" | "u64" | "i64" | "time"
         | "blob" | "bytes" "(" [ ".." ] int ")" | "text" "(" int ")" ;
query    = "query" name params "for" names
           "{" "select" select [ ";" ] "}" ;
command  = "command" name params "for" ( names | "migration" )
           [ "notify" names ] "{" { step } [ "return" items ";" ] "}" ;
params   = "(" [ name ptype { "," name ptype } [ "," ] ] ")" ;
ptype    = type [ "?" ] | "[" type ";" int "]" ;
step     = "require" ( "one" | "none" ) name [ using ] [ "where" expr ]
           [ "scan" int ] "else" name ";"
         | "let" name "=" ( "select" select | write ) ";"
         | "for" name [ "," name ] "in" ( param | name )
           "{" step { step } "}"
         | write ";" ;
write    = "insert" name "(" names ")" "values" "(" exprs ")"
           [ "on" "conflict" ( "ignore" | "update" "set" sets ) ]
           [ "returning" items ]
         | "update" name [ using ] "set" sets bounds
           [ "returning" items ]
         | "delete" "from" name [ using ] bounds [ "returning" items ] ;
sets     = name "=" expr { "," name "=" expr } ;
select   = ( "count" "(" "*" ")" | items ) "from" source
           { "join" source [ "limit" int ] [ "scan" int ] "on" expr }
           bounds ;
source   = name [ "as" name ] [ using ] ;
using    = "using" name ;
items    = expr [ "as" name ] { "," expr [ "as" name ] } ;
bounds   = [ "where" expr ] [ "order" "by" "key" [ "desc" ] ]
           [ "limit" int ] [ "scan" int ] ;
expr     = conj { "or" conj } ;
conj     = neg { "and" neg } ;
neg      = "not" neg | test ;
test     = sum [ cmp sum | "contains" sum | "is" [ "not" ] "null"
               | [ "not" ] "in" ( param | "(" exprs ")" ) ] ;
cmp      = "=" | "!=" | "<>" | "<" | "<=" | ">" | ">=" ;
sum      = term { ( "+" | "-" ) term } ;
term     = literal | param | name [ "." name ] | "(" exprs ")"
         | "len" "(" expr ")" | "coalesce" "(" expr "," exprs ")"
         | "now" "(" ")" | "caller" "(" ")"
         | "exists" "(" "select" select ")"
         | "case" "when" expr "then" expr
           { "when" expr "then" expr } [ "else" expr ] "end" ;
exprs    = expr { "," expr } ;
literal  = int | "-" int | string | bytes | "true" | "false" | "null" ;
```

A command `for migration` is its migration's program (section 15): it
takes no parameters, no role may be named `migration`, and only the
admin runs it.

A block holds at least one step. A parenthesized list of 2 to 16
values is a row, which appears only as both sides of a comparison.
A flat chain of `and`, `or` or `+ -` has at most 64 operands; one
inside a comparison reaches the expression height limit of 64
(Validation, below) first, as `v + .. + v = w` is a level taller
than its chain.

### Validation

`td-db-client`'s schema module parses and validates, taking its arenas
from the caller's `Budget`; a client runs it to resolve statement names
to declaration indexes, and the server runs the same code before
planning (section 16). It checks, with no access to a store:

- Names: tables, statements (queries and commands, one namespace
  whose declaration order is the index), roles, channels and aborts
  (names and codes) are unique, as are a table's columns and indexes,
  a statement's parameters, and a command's bound names (lets, loop
  variables, ordinals; no shadowing), and so are the item names of a
  let's projection or `returning`. Every name resolves. A bare name
  is a column of the innermost lookup that has one, else a bound
  name; a column match in two sources of one lookup, or a name both a
  column in scope and bound, is refused. `q.name` is a column of the
  source named or aliased `q`, else a field of a let or loop row; a
  source name is unique among the lookups enclosing it and is not
  also a bound name. A join's `on` sees the sources up to its own; an
  insert's values see no source. `using` names an index of its table.
  `return name;` takes no alias.
- Types, with no implicit conversion: a comparison takes one integer
  type, `bool`, `blob` (`=` and `!=` only), `bytes(N)` of one N, or
  `bytes(..)` or `text` of any bounds; `+ -` take one integer type. A
  literal takes the type its context gives (the other operand, the
  assigned column, the other values of a `case` or `coalesce`) and
  must fit it, its bound included even where nothing is stored (`s =
  'x'` against `text(N)` holds the string to N bytes); a literal with
  no such context is refused. `null` is only a value for a nullable
  column (assigned or its default) or of a `case` or `coalesce`, never
  a condition, operand or `in` member; compare with `is null`. A
  value assigned to a column is non-null if the column is, and its
  bound no wider. `len` is a `u32` of text, bytes or an array;
  `now()` is `time`; `caller()` is `text(64)`. `contains` takes a
  text column and a text term, or a blob column and a text or bytes
  term, since candidates are byte-exact (section 14). A `check` or
  partial index predicate reads its row alone: no parameter, `now()`,
  `caller()` or `exists`.
- Keys: primary key columns are distinct and non-null. Each key's
  worst-case length is computed from declared bounds by section 9's
  table (text N + 1, `bytes(..N)` 2N + 2, a nullable column one more,
  a descending one the same): the primary key; each index with its
  primary key suffix; each unique index with the suffix when a column
  is nullable, and its value; each at most 16 columns and 1,120 bytes.
  A table's worst-case row value, `format` and bitmap and its non-key
  columns (a variable one as its bound and offset), is at most 64 KiB.
  A foreign key names as many columns as the referenced primary key,
  of identical types, and they lead, in order, the primary key or a
  plain or unique index without `where`.
- Trees: a table, each plain or unique index one tree, each trigram
  index five (section 14); a schema creates at most 4,093.
- Lookups: along any nesting chain, the first table, its joins and
  the tables of `exists` subselects inside are at most 5, so a lookup
  is at most 4 deep. A let holds at most 1,024 rows. A
  `select count(*)` in a let holds one row and accepts the ordinary
  input limit of 4,096.

The column type, its bounds and the worst-case widths (`Type`,
`validate`, `key_width`, `row_width`, `key_max_len`, `row_max_len`)
and the limits they meet (`BYTES_MAX`, `KEY_MAX`, `KEY_COLUMNS`,
`ROW_MAX`, `BLOB_ID`, `TABLE_COLUMNS`) are defined once, in
`td-db-types`. The compiler applies them to declarations; the engine's
codec stays in td-db, encodes the same `Type`, and its `key::max_len`
and `RowSchema::max_len` are those functions, which its encoder tests
hold to the bytes written.

Section 15's Prepare runs this validation on the new source and then
checks it against the catalog: a table's row bound and column count
are recomputed over the columns its row format stores, dropped ones
included, so a source that validates alone can still be refused there.

Parsing is bounded. The source is checked and tokenized once; every
arena is then allocated with an entry per token, since every node
consumes one, capped at 65,536; parsing and validation allocate
nothing more. Syntactic nesting (each expression, `not` and block) is
at most 64, a flat chain at most 64 operands, and every expression
records its height, subselects included, also at most 64, which bounds
the validator's recursion. Work is linear in the source: name
resolution compares a reference with at most 5 sources of 64 columns
and 64 names in scope, and every walk is counted against 512 units a
source byte. A refusal is a typed error: its kind (syntax, limit,
name, type, key, allocation), byte offset, line, column in characters
(an allocation refusal at line 1, column 1), and a static message; no
input panics.

The digest a client presents is the SHA-256 of the source bytes, not
of a canonical form: the ledger records the same hash of the source it
stores (section 15), so the two compare with no canonicalizer both
sides must agree on, and a client compiles the very file the server
stores. Any byte changed, whitespace or a comment included, is
therefore a new schema and needs a new version number; it activates at
once when Prepare finds no other difference. Line ends are line feeds
alone, so a checkout's line-end conversion cannot change the digest
unseen: it is refused. The schema module hashes nothing: each side
computes the digest with td-primitives over the bytes it parses.

Validation writes into the tree what it resolved: each reference's
column, parameter, let or loop variable and each expression's type;
each source's table and access path, key part's column and
statement's role and channel sets; each index's and table's worst-case
key, value and row. It plans nothing. Planning reads the validated
tree, never the source: it holds each access path to the rules below
and derives the bounds.

### Boundedness rules

The compiler rejects any statement it cannot bound. For each `select`,
`update` and `delete`:

1. The access path is the primary key, or the index `using` names. The
   `where` clause must fix, by equality with parameters, outer values
   (a column of a row bound before the lookup opens: an earlier source
   of its select, or under an `exists` any lookup enclosing it, a
   write's row among them), let and loop values or literals, a prefix
   of it, possibly empty, optionally followed by a range or row
   comparison on the next columns against such values; there is no
   choice to make and no statistics: each column takes the
   first conjunct that fixes it, the range the first lower and the first
   upper bound. `c in (..)` or `c in $array` on a path column counts as
   equality: the lookup is one probe a value, sorted and deduplicated by
   encoded key, so results come in key order, and the lookup's `limit`
   bounds the rows of all probes together; each probe of several is a
   cursor whose end is a visit, but for the one the limit stops in,
   and a lookup makes at most 1,024, its lists multiplied. A row `=`
   naming the next path columns, in any order, fixes them as that many
   equalities. A row comparison is a range only
   over non-null columns of one direction and values that cannot be
   null. An equality or bound whose value is null at run time matches
   nothing. A partial index is a path only when the `where` holds its
   predicate as a conjunct, structurally identical, which may also fix a
   column (`k = 3` under `where k = 3`). Each conjunct of a `where` or
   `on` filters the innermost lookup of its select whose columns it
   reads; one reading none is a guard, tested once before them.
2. `order by` is `key` or `key desc`: the access path's order, probes
   included. A trigram path has none, so a `contains` query takes no
   `order by`.
3. A full unique key yields at most one row: every column of the
   primary key, of a unique index, or of a plain index's key with its
   primary key suffix, fixed by equality in one probe. Anything else
   needs `limit N`, N ≤ 4,096.
4. Predicates beyond the access path are residual filters and require
   `scan M`, but on a full unique key. M bounds the visits of each
   walk (an inner lookup's for each outer row, a query's on each
   page), not its rows, as section 12 counts them: a row read by the
   primary key is one, whether its residuals keep it or not, an index
   entry and the row it names two, and each probe's cursor end one.
   A probe whose encoded bounds cross, or meet with either excluded
   (`b > 10 and b < 5`, `b >= 5 and b < 5`, or over integers
   `b > 11 and b < 12`, whose lower bound encodes as 12's key) opens
   no cursor and spends nothing. Any other probe spends its end
   though no row lies within its bounds, even one whose bounds admit
   no key only by its type's
   encoding (`b > 255 and b < 256` over `u32` spends one); a plan's
   visits are an upper bound either way. So a walk that reads its N rows
   to the end through P probes is whole at M = N + P by the primary key
   and 2N + P by an index (2,049 for 1,024 rows by an index, 32 for 16
   probes of a row each by the primary key); one its `limit` stops at
   its Nth row reads no end of that probe and at most the P - 1 ends
   before it, opening no probe after it. A full unique key's get is
   never cut by a scan. The passes over the statement's own deletes are
   outside M (Execution, below), and a `contains` search counts section
   14's units. A query whose walk reaches M before its limit returns its
   rows marked `partial` with a continuation key; a command aborts with
   `Budget`.
5. A join is a nested lookup of an inner table under rules 1 to 4,
   with its own `limit` and `scan` for each lookup (a full unique key
   needs neither), at most 4 deep; a select's own are its first
   source's. `exists` and `require` are lookups with `limit 1`: they
   stop at the first row, so only a residual needs `scan`, and an
   `exists` over a join reads its first source with `scan M` unless
   that is a full unique key.
6. `contains` (section 14) requires a trigram index on its column
   whose scope the `where` fixes by equality, and `scan M`. It
   searches only a query's first source, never a join's, and that
   source takes no `using`. A `count` takes none: its rows are
   candidates the caller verifies. Its term reads no column and holds
   no `exists`: the search reads the term once, as it opens, before
   any row, and no continuation resumes an `exists` cut inside it.
7. `count` counts at most its `limit`.

From these the planner derives each statement's worst case per call: row
visits as section 12 counts them (a get, a row, a cursor's end; an index
entry and the row it names are two; a cursor passes each delete its
statement made in its tree, two visits, which a first planning pass over
the command learns), row writes, tree operations, log bytes, blob
changes, foreign key checks, result rows and bytes, and working memory.
It multiplies through `for` (an array's length or a let's rows) and
joins (each lookup's rows times the next one's visits), and refuses,
located at the construct whose sum crosses one, a statement over a
section 18 limit: 65,536 visits (a command's 65,535, the catalog
head's get beside them; a migration command's 65,534, the pending
record's get too), 4,096 row writes, 32,768 tree operations (a
migration command's 32,767, the head's put beside them), 4 MiB of log
(a migration command's less 256 bytes), 1,024 blob changes, 256 KiB of
working memory, a let over
1,024 rows, a query's row over a frame, a command's result over
16 KiB, a query walking more than 8 lookups that are not a full unique
key (each a place in its continuation), or one walking none whose gets,
at 8 pages each and the overflow pages of the widest row of a table it
looks up (section 8), could pass its 4,096 storage reads, never to be
cut: 512 gets of rows within the inline limit, 256 of 64 KiB rows. A
let used as a value must be one row: a full unique key, a
`count`, `limit 1`, or an insert. A receipt is its transaction's and
outside these; storage reads are not derived. The derived bounds are
stored in the catalog, shown by `explain`, and enforced again at run
time, over the transaction's sum and with the receipt, together with the
deadline and the storage-read budget. Planning happens once, at
migration.

A write's bounds count, per row: for an insert, a probe for a primary
key conflict, the row, every index entry (a partial index's when its
predicate holds), a probe per unique index, a parent check per foreign
key at the transaction's end (two visits: the parent's get, and the
child row's, which may have gone), and a blob link per blob column; for
an update, the row, a delete and a put for each index whose columns or
predicate read a column `set` changes, a parent check per foreign key
whose columns it changes, and an unlink and a link per changed blob
column; for `on conflict update`, the larger of the insert and the
conflict's update; for a delete, the row, every entry, an unlink per
blob column, and for each foreign key referencing the table either a
child check at the end (two visits: the parent's get, the child path's
first step) or, with `cascade(N)`, up to N children by range on the path
its columns lead, each an entry and its row on an index, read once more
to refuse an N+1th, each child's delete counted the same way. A cascade
that comes back to its own table, or nests past 4 deep, is refused. An
update cannot `set` a column of the index it reads by, whose cursor
would meet the moved rows again. A trigram index's row put is 72 tree
operations and a get, its delete 72 and 6 visits; a `contains`
search's visits its term's counts, its `scan` and its candidates'
rows (section 14). Log
bytes are a put's 11 and a delete's 7 beside key and value; a blob
link's record is the engine's to admit against log room at run time.

Working memory is the statement's peak in the execution arena (section
10), not multiplied by `for`: the rows of every let made so far, which
stay until the statement ends and are held over the step that fills them
too; for each lookup bound at once (an `exists` above the one it
filters), its row's key and value by the table's declared bounds, three
key buffers of its path (prefix and two range bounds), its sorted
probe keys and, for a `contains` search, its sorted term trigrams, one
pending part and its scope, all under its residuals' `exists`; a
write's new row and its largest index entry or trigram pending part; a
delete's cascades' rows and keys, level below level; and an
expression's stack at 32 bytes a value, as values are numbers or borrow
their bytes. A command's `return name` is its let's rows after a `u32`
count.

### Plans

`td-db-plan` compiles each statement into a plan: a small fixed program
over cursors, in arenas sized once from the validated tree's counts,
taken from the caller's `Budget` and filled without allocating: one
lookup a source, one select plan a select, one program slot an item and
an assignment, one node a step, at most one program, condition or key
part an expression, and three instructions; a schema's plans take at
most 4 MiB (section 10), computed from the counts before any is
reserved. Plans refer to the schema's own nodes by index, so the catalog
stores them beside the source they came from.

- A **lookup** names its table, its path, its row's register (one a
  lookup along a nesting chain, and one more for the row image a
  `check` or partial index predicate reads), its fixed prefix (a value,
  an `in` list or an array a column), its range as bounds on encoded
  keys (a descending column swaps the sides; a range over a nullable
  column starts past its nulls), its residual programs, and its rows
  and visits per execution.
- A **select** nests its lookups, the first outermost, after its
  guards; its items are programs.
- A command's **nodes** follow its steps in order: `require`, a let of
  a select or of a write, `for` over an array or a let's rows, a
  write, `return`. A **write** names its table, its lookup, its value
  programs, its conflict action, the columns it changes and so the
  indexes it maintains. Each table's plan holds its `check` programs
  and the foreign keys referencing it; each index's, its predicate's
  program and the columns it reads; each foreign key's, its columns,
  the path its child is read by, and its cascade.
- An expression compiles to a **program** of postfix instructions over
  a value stack at most 128 deep: references to parameters, register
  columns, let, loop and ordinal values; literals decoded once into a
  pool; operators; `exists` as a planned lookup; and jumps, so that a
  `case` or `coalesce` branch not taken is not evaluated, nor the
  right operand of `false and` or `true or`, under three-valued logic
  too, so it cannot abort.

`explain` renders a statement's plan: each lookup's path, fixed
columns, probes, range and residuals, an `exists`'s own lookups under
the expression holding it, each write's duties (an insert's conflict
probe, entries, unique probes, checks, parent checks and blob links;
an update's columns and maintained indexes), and the bounds of the
statement and of each step.

Execution is row at a time: every plan touches a few to a few thousand
rows by index. Vectorized batches (DuckDB) pay off on scans the rules
forbid. The vectorizable work is inside node search, checksums and
trigram intersection.

### Execution

td-db-server's `exec` module runs plans. An `Executor` is made once a
connection from the schema, its plans and the store's `Catalog`
(section 15), read from the store and bound to that schema: each
table's and index's tree (a trigram index takes five consecutive ids),
each table's row format and the column defaults. It takes from the
caller's `Budget` all it uses: the 256 KiB arena, registers,
let and loop slots, the continuation, the foreign key queue, and,
with a trigram index, six slots of 1,024 numbers for the posting
blocks a search or merge holds; it
takes the server's continuation key, one for every connection. A
query runs on a `Snapshot`, handing each result row to the caller's
sink; its page judges the snapshot's age once, as it begins, and reads
by the slot's word after (`Snapshot::within`, section 10); a command
is a `txn::Program` the writer runs over `Tx`, its clock `Tx::now_ms`
and `caller()` the role it was called as, reading nothing else, so a
re-applied group decides the same. A query first
reads its snapshot's catalog head and a command's program the
writer's: another version or digest than the executor's is
`SchemaChanged`, nothing run; a command whose hook is not the pending
migration's builder, none while none is pending, is `Busy` (section
15). Grants are the
server's to check before either runs.

- Arguments are checked against their parameters' types and bounds
  before anything runs.
- A lookup encodes its fixed prefix, sorts and deduplicates its probes
  by encoded key, and for each gets a full unique key or opens a cursor
  between its range's bounds; residuals filter each row; a join binds
  its inner lookup per outer row; `exists` and `require` stop at the
  first row.
- Writes maintain every index entry: a unique index's is its key with
  the primary key as value, or, with a null key column, a plain entry;
  a partial index's only while its predicate holds. Unique probes and
  `check`s run per row; they, overflowing arithmetic, a let read as a
  value without its row, and an N+1th cascade child abort code 0;
  `require` aborts its declared code. `on conflict ignore` returns no
  row; `update` reads the stored row and returns what it wrote.
- Foreign key checks queue, each distinct one once, and run in order
  after the last call, naming the call that queued the first to fail:
  a parent check passes if the parent exists or the child row no
  longer references it, a child check if the parent exists again or no
  row is under the child path's prefix. A check is its parent, its
  child path, child table and foreign key, and its keys; the queue's
  hash is seeded by a key drawn per connection and the group's clock,
  so slots vary and outcomes do not. The queue holds 16,384 checks in
  512 KiB; past either aborts `Budget`.
- A text's trigram set is sorted in a buffer sized by the widest text
  a trigram index of the schema reads; an upload's, which its
  connection sorted, goes into pending parts as it is, never copied
  whole. A search keeps its scope in a buffer of its own.
- Each call's spending, by the executor's own count (a get, a row, a
  cursor's end; an index entry and its row two), is held to its
  statement's derived bounds: one past aborts `Budget` naming the
  call, and fails a query. The engine counts more: a cursor's passes
  over the transaction's own deletes, which planning adds to the
  bounds, the calls together, the end's foreign key checks and the
  catalog head's get (section 15); its per transaction `Budget` holds
  those. While a migration is pending it also counts the hook's
  maintenance of each row a pass covers (section 15): the old row's
  get, the pass cursor's get once a table, the record's once, the new
  indexes' entries, probes, checks and parent checks, at most the new
  schema's insert and delete bounds of the row's table, and at the
  end each deferred row's get and its judging again. That work is the
  transaction's, not the statement's: a command its statement filled
  to an engine bound may abort `Budget` until the migration ends. A
  statement's buffers come
  from the arena up to its plan's working memory and no further. A
  query meeting a constraint, arithmetic that overflows, fails
  `Constraint`.
- A query stops, `partial`, when a lookup reaches its `scan` or the
  query its 4,096 storage reads, which a cursor's pages and each get's
  tree height spend. Its continuation holds a position a place: each
  lookup of the query that is not a full unique key, joins and
  `exists` alike, at most 8, numbered as planned. Each other walk open
  at the cut restarts at its current row's key; the cut walk resumes
  past the last key it read whole (rows its residuals refused
  included), from a probe's end after a probe of several whose cursor
  ended, past a unique probe that found nothing, or from its given
  position if it has read nothing since; an `exists` decided under the
  rows restarted holds its verdict at its first source's place; a
  given position or verdict not yet reached is kept; any other place
  holds none. A walk of one full
  unique key cut at the storage reads holds none and runs again under
  the rows restarted. Each position names its lookup and the rows it
  yielded before, so a lookup's `limit` holds across pages (one with
  none, an `exists`'s, counts none: over a join its first source
  yields a row for each its join refuses), and a
  partial `count` carries its running count and emits it once, on the
  last page. An `exists` that cannot decide within its scan so leaves
  its outer row pending and resumes past its last key on the next
  page; an outer row judged again keeps a join's place below it and
  one `exists`'s beside another, and an `exists` it decided is not
  judged again. On resuming, a place's position applies to the first
  walk of its lookup, and its verdict to its `exists`; a walk that
  took one and then reads another row, or ends a probe, spends those
  not yet reached of the places under its rows (those planned from
  its own to its select's end: its residual's `exists`, its select's
  later sources and items), taken under the row it left, and a walk
  on a new row forgets the verdicts it holds beneath. A select's guard
  is planned before its sources, its `exists` outside every source's
  range, so its verdict holds across their rows. A probe wholly
  before a position is skipped, as is any whose encoded bounds cross,
  or meet with either excluded (rule 4). A position narrows its
  walk's range and never widens it, so a walk whose prefix or bounds
  an outer row's columns give resumes within those that row gives on
  the page. A page that
  yields no row and returns the continuation it was given (with none
  given, one of no position) would be this page again: it fails
  `Budget`, a row needing more than a page's scans or storage reads. No
  two pages can alternate: an `exists` decided keeps its verdict for as
  long as the rows it was decided under, a guard's for the whole select,
  and a cut walk drops the verdicts beneath it only once it has moved
  past their row, so each page's continuation is the one given or past
  it in the walk's order, every position or verdict at or after its
  given one.
- A continuation is the server's token: its payload closed by a tag,
  HMAC-SHA-256 under the 32-byte key the server draws when it starts,
  its first 16 bytes, over a format byte, the schema's digest (a
  statement of the same index in another version may read
  otherwise), the statement, the caller
  (refused past a `u16` length), a SHA-256 of the arguments (each
  value tagged by kind, a variable one by its length) and the
  payload. One whose tag does not verify, compared in constant time,
  is refused: another call's, altered, or another key's, as after a
  restart. A client cannot forge one,
  so a lookup's `limit` holds across pages. Behind the tag its shape
  is still checked against the query: more positions than the
  query's places, a mode out of range, a lookup not the query's at
  its place, a verdict at a place no `exists` keeps one, a row's key
  not a whole key of its path (a plain index's with its primary key
  suffix) or another past its bound, rows past the lookup's `limit`,
  a count for a query without one, or any for a query without
  places, never cut.
- A row, of a result or a let, is a null bitmap of a bit an item, then
  each non-null value: a fixed one little endian at its width, a
  variable one a `u16` length and its bytes; a `count` is a `u32`.

## 14. Trigram index

`trigram index name (scope columns; column)` supports
`column contains $term` for byte-exact substring candidates within a
scope fixed by equality (for mail, the account), in a query's own
`where` (section 13); the term is text, or for a blob also bytes. The
indexed column is `text` or `blob` and not in the scope; the scope is
one to eight columns that encode in at most 128 bytes, which the
compiler checks; the index counts among the table's 16. So every
pending, postings and counts key stays under 160 bytes and each
pending part or posting block fits inline. A blob's scope is primary
key columns, which no `set` changes: its set comes only with its
upload, so its row can be indexed anew only when the blob is assigned,
and the compiler refuses any other scope. For mail the scope is the
account, and a message's mailboxes are rows of their own, so moving
one rewrites no body. Results are candidates:
every row containing the term is returned, some rows may not contain
it, and the caller verifies.

Each indexed row gets a `u32` document number, never reused within an
index. Trees, consecutive from the catalog's: (scope, number) to
primary key; primary key to number and the lists a merge puts the row
in, and under the empty key the **counter**: the next number, the rows
pending, the numbers posting blocks hold and how many of those are
counted stale, four big-endian `u32`s; **pending**, keyed by
(scope, number, part `u8`), holding the row's sorted distinct trigrams
as packed `u32`s, at most 960 per part (3,840 bytes, so key and value
fit inline) and so at most 69 parts; **postings**, keyed by (scope,
list, first number), a list being a trigram or the overflow list
2^24 past them all, holding blocks of up to 960 ascending `u32`
numbers, inline for the same reason; **counts**, by (scope, list),
the numbers the list's blocks hold, under the empty key a merge's
progress and under the key `00` a vacuum pass's cursor. A merge
(starting a slice, reading its parts or finishing it), a delete and a
search alike refuse, `Invalid`, a pending entry they read of another
shape: a key not exactly (scope, number, part), a part not whole
trigrams or of more than 960, or an overflow part (below) holding any.
A delete reads its row's first and last entries, and in a slice under
way the part its next list starts in; those it deletes unread may be
damaged unseen (below). A search
reads a part into a buffer of 960 trigrams, so it refuses a longer one
as a row past its buffer. A slice's first key gives the scope by its
length, which a get of its number's mapping, present for every
pending row, confirms; each later row's key must be as long. A merge
step reads each slice row's parts only as far as the lists it merges
need, so it refuses a damaged entry at the step that first reads it, not
at the slice's first: the slice's lists read every entry of its rows
before they are done, and finishing checks each key's shape again as it
deletes it. Earlier steps may have committed lists; a later step that
reaches the entry, as any retry with that `slice` or a larger one does,
is refused, the row's parts kept, while a smaller `slice` may still
commit lists below it, until the entry is repaired. A check of every
part at each step would read up to 64 rows of 69 parts, some 17 MiB,
against a step's 256 storage reads.

- Insert: a blob's trigram set is extracted by the connection thread that
  uploads it, before any transaction names it, and travels with the ticket;
  a text's by the writer's executor from the parameter as it puts the row
  (section 13). The writer stores the set as pending parts. A trigram is
  three bytes, a text's of its UTF-8 and a blob's of its bytes alike, with
  no folding or normalisation: `contains` is byte-exact either way. A row
  with more than 65,536 distinct trigrams is stored as `overflow`, one empty
  part 255, and is always a candidate; an empty set, a value of fewer than
  3 bytes, is one empty part 0. The threshold is a count, and every set
  below it encodes in bounded parts. A row written is at most 72 tree
  operations, the counter, the number mapped both ways and 69 pending
  parts, and a get, the counter's; a row deleted 72 and 6 visits, which
  planning counts (section 13).
- An upload's set: while the active schema has a trigram index on a blob
  column, `BlobBegin` takes a buffer of the server's (section 10) and each
  `BlobData` frame's windows are gathered, the frame's own and the two
  that start in the bytes before it, so a trigram across a frame's edge is
  the blob's as any other; 8,192 at a time they are sorted, made distinct
  and merged into the set from the back, in place. A set past 65,536 gives
  its buffer back at once, and its row is `overflow`. `BlobEnd`, the
  length and SHA-256 checked, sorts the rest; the writer reads the set where
  the connection keeps it, under the slot the group holds, and stores it as
  it is, part by part, checking it ascending and below 2^24. An upload
  begun while no trigram index is on a blob column carries none: a row a
  later schema's index takes it into is `overflow`. An import extracts
  each blob's set by the same code from the export's bytes as it uploads
  them, for a table with a trigram index on a blob column (section 17),
  so an imported row holds the set a client's upload of its bytes would
  have given it.
- Cap: an insert that finds 1,024 rows pending aborts `Busy("trigram index
  pending full")`, retryable, nothing applied. A delete of a pending row
  frees a place; merges drain the rest.
- Merge: while more than 256 rows pend or a slice is under way
  (`TrigramState::needs_merge`; `trigram_state` is three gets on a snapshot:
  the counter, a merge's progress, a vacuum's cursor), the writer runs merge
  steps between client groups, each the program
  `Executor::trigram_merge(index, slice)`; a pending migration's new
  index merges by `Builder::merge`, before any build step (section 15).
  A slice is the oldest pending
  rows, at most 64, of the first scope in pending's key order. Numbers grow
  and slices go oldest first, so a slice's numbers exceed every number its
  scope's postings hold, and a list takes them at its end. A step reads each
  slice row's parts from the one its progress names, keeps the smallest
  `slice` lists (1 to 256) at or past its progress with a 64-bit set of the
  rows holding each, and reads a row's next part until one starts past the
  batch's last list or leaves lists of its own out: a row whose part ended
  inside the batch may still hold lower lists in the next. A part before a
  row's last holds 960 lists, more than a batch, so a row reads at most
  three parts and its cursor's end, four visits; a fourth part is an error.
  It rewrites each list's last block once: every number it holds, a deleted
  row's included, then the new ones, split in two past 960, the old key
  deleted if its first number changed, and the count put. It reads no
  number's mapping: deleted rows' numbers are vacuum's to drop. A list's
  worst case is 2 visits (its last block and its count), 4 tree operations
  and 8,264 log bytes, so a whole step of 256 lists is some 770 visits
  (65 more on a slice's first step, whose rows are found a cursor each
  and its first row's number mapping by a get, and one a row
  finishing finds deleted), 1,026 operations and 2.0 MiB
  of log, within the engine's bounds (65,536 visits less the catalog
  head's get and 258 for reading the slice, four a row and its progress
  and counter; 32,768 operations; 4 MiB less 64 KiB);
  a step stops at `slice` lists, or short of the first whose worst case
  those bounds no longer hold, which a full slice never meets, and the
  next step goes on. What can stop it is the 256 storage reads: each list
  descends the postings and counts trees, two leaves a list on a cold
  cache. Once every list is done, steps
  delete the slice's pending parts, a part a unit, and take each row whose
  last part goes off the counter's pending. The progress (scope, the slice's
  bound, next list, rows finished, and each row's number and the part its
  next list starts in) is a row, so a step decides from the group's state
  alone (section 12). A step that aborts `ReadBudget` on its 256 storage reads
  is run again smaller, the pages it read then cached. An overflow row
  merges into the overflow list, so it leaves pending like any other. Each
  rewrite adds its new numbers to the counter's total and drops none.
- Counts: a list's count is the numbers its blocks hold, a deleted row's
  included until a vacuum drops them, so it ranks a list by what reading it
  costs.
- Delete removes the number mapping both ways and the row's pending parts,
  taking it off pending if it had parts. Its posting numbers stay until a
  vacuum drops them, and a candidate whose number no longer maps is
  skipped. Its reads do not grow with the row's parts (section 12, the
  resend contract): it reads its first part left and its last, a cursor's
  first row each way, checks both as a merge would, and deletes the parts
  between by key, unread, but in a slice under way the one its next
  list starts in (below). The mapping's lists give the parts a row has,
  one for each 960 and at least one, or the one overflow part, and
  finishing deletes a row's parts from its first, so its last is always
  the last of those; a row whose last is another, a part past them or
  one missing, is refused, `Invalid`, rather than have parts left it
  would not reach, and so are lists no row holds: more than 65,536, or
  other than one for an overflow row, which would take a delete past
  its 69 parts or onto the overflow part. A damaged entry between,
  which a delete that read every part refused, it deletes if its key is
  a part's, and leaves for
  the merge or search that reads it if not. A part is 3,840 bytes and
  parts appended split a part to a leaf, so a row of 65,536 trigrams is
  69 leaves; a delete reads two, three in a slice under way, its
  program 6 visits at most, and application the rest. The stale count
  is exactly the posting numbers whose row is gone: a delete adds each
  of its numbers postings hold, a vacuum takes off
  each it drops, and a merge adds none, since a slice row still has its
  parts and so is live. A row with no parts left was merged into all its
  lists, as many as its mapping records beside its number (one, the
  overflow list, for an overflow row; none for an empty set). A row with
  parts left may be one of the slice under way: finding a part the
  delete reads the merge's progress (a get). Until the slice's lists are
  done the row's parts are all there, and it is in each of their lists
  below the progress's next; once they are done, or the progress holds
  no list of the row left, it is in all its lists, though finishing may
  have deleted some of its parts. Below the next list it is in 960 lists
  for each part before the one the progress says its next list starts
  in, whose last lists are all below it, and in that part's lists below
  it, which the delete reads (a get); an overflow row is in the overflow
  list if it is below the next. A list the slice
  reaches after the delete never takes the row, since a merge reads a
  row's lists from the parts the delete removed. So the count is never
  more than a whole pass drops, which leaves it at zero, and never less
  but in a store written while merges dropped deleted numbers, which left
  mid-slice deletes uncounted; its first whole pass with no write between
  corrects it. Drops take off saturating.
- Vacuum: a merge keeps every number, so only vacuum drops a deleted row's
  numbers. When at least 960 numbers, and
  more than a quarter of the total, are counted stale, or a pass is under
  way (`TrigramState::needs_vacuum`), and no merge is needed, which goes
  first, the writer runs vacuum steps between client groups, each the
  program `Executor::trigram_vacuum(index, slice)`. A pass walks the
  postings tree from its start to its end from a cursor kept as a row, a
  block a unit, at most `slice` (1 to 256) a step. It drops each number no
  longer mapped (a get each); a block left empty is deleted; one left under
  480 numbers takes the blocks after it in its list while both are under
  480, one block keyed by its first. A step reads its blocks with one cursor
  and writes each only once the cursor has passed it, so none of its writes
  lies ahead of the cursor and each block read is exactly one of the
  engine's visits (section 12); a fresh cursor would pass the blocks the
  step deleted, visits it could not count. A block left under half full at a
  step's end is read again by the next, free of its slice, with its
  successor. The list's count and the counter's total and stale follow what
  it drops, and a list left empty loses its count. A block read is at most
  962 visits (its read, 960 gets, the count's), 4 tree operations (its
  delete, the count, the held block before it rewritten) and about 8 KiB of
  log, so a step stops at `slice` blocks or at the first the engine's bounds
  no longer hold, some 67 blocks. A pass ends at the tree's end; it is due
  again only by the stale count. After a whole pass with no write between,
  no block holds a deleted row's number and no two blocks of a list side by
  side are both under half full. Until then a search reads deleted rows'
  numbers in every block, a list's last included: across the index they
  are at most a quarter of what lists hold, or 959, before a pass is due,
  but one scope's lists, a scope whose rows were mostly deleted, can hold
  more. A dead number another list rules out costs its place in a block
  read; one every list read holds is a candidate, a unit of `scan` and a
  get that finds no mapping, and is never returned.
- Query: a count is read for each distinct trigram of the term, at most 64
  spread evenly over its sorted set (a subset's rarest still give every row
  holding the term, so a long term stays within a query's storage reads),
  and the overflow list's; the four lists of least (count, list) are
  intersected, none if one is empty. The intersection runs a window at a
  time: each list holds a block with a number at or past the window's start,
  the start leaps to the largest first such number until all agree, and the
  window ends at the smallest last number held; the lists' numbers in it are
  intersected smallest first, by a branch-free merge or, past 6 times the
  length, galloping. A list more than 16 times the rarest's count is brought
  to the start by a reverse cursor from it (two reads at most) instead of
  block by block. The overflow list is read beside it, and the scope's
  pending rows are tested in number order: a candidate if its parts hold all
  the term's trigrams, or it is an overflow row. The three are merged in
  ascending number, a number given twice once; a source reads on only while
  it has not looked past the smallest candidate another has ready, so no
  source holds a candidate back. A term of fewer than 3 bytes has no
  trigram: every mapped number of the scope is a candidate, by the number
  tree.
- Work: each block, part or mapping read and each candidate is a unit of
  `scan M`; a candidate's number get is its unit's visit, then its row's
  get. Before each unit the position becomes the number below which no
  source has a candidate left, and a candidate's number once its row is
  read; a cut resumes past it, every number at or below it judged. Planning
  counts a query's visits as its term's counts (its bound less 2, at most
  64, and the overflow list's), its `scan`, and a row a candidate the scan
  can find: the scan when residuals may refuse them, else at most the
  `limit`. A page is sure to move only if its `scan` holds a window's blocks
  (three a list, 12), the overflow list's (3), a pending row's parts and the
  next row's first (70) and a candidate; a smaller scan can stall where
  those meet, the `Budget` of a page that would repeat itself (section 13).

This is GIN with its pending list. A row-per-posting B+tree was
rejected because one message insert would dirty thousands of leaf pages
under copy-on-write; per-row signature files were rejected because
large documents saturate them.

## 15. Migration

A store's catalog records its active schema; its schema ledger, every
version it ever applied. Only the admin role migrates.

```text
catalog (1)  key part:u8 [chunk:u32be | tree:u32be]
  (0)        head: format:u16 version:u64 digest[32] source_len:u32
             map_len:u32 next_role:u16 next_statement:u32
             next_tree:u32 pending[32] program:u16
  (1, n)     the source, 3,968 bytes a chunk but the last
  (2, n)     the map, chunked the same
  (3)        a pending migration's record: version:u64 digest[32]
             source_len:u32 first_tree:u32 program:u16 built:u8
             failed:u8 item:u32 tree:u32 key_len:u16 key
  (4, n)     its source, chunked the same
  (5, tree)  a table pass's progress: 0 and the last key read, or 1
ledger (2)   key version:u64be
             source_sha256[32] program_sha256[32] store_epoch[16]
             commit_seq:u64 now_ms:u64 next_role:u16
             next_statement:u32
```

Values are little endian. The map counts the tables (`u16`), indexes
(`u16`), columns (`u16`), roles (`u8`) and statements (`u16`), then
gives, each by declaration index: a table's tree (`u32`) and row
format (`u16`); the format that added a column (`u16`, 0 for one
every row stores); an index's first tree (`u32`) and the trees it owns
(`u8`, 1 or a trigram index's 5); a role's id (`u16`); a statement's
id (`u32`). The digest is the SHA-256 of the source, the one `Hello`
presents (section 13). A ledger row's commit sequence and time are
its activation's own; a migration without a program records zeros
for the program's digest. The head's `pending` is a begun migration's
source digest, zeros for none, and `program` the commands of its
program committed. The head's format is 1: a server refuses to
open a store whose catalog format it does not know, and a source that
does not hash to the head's digest. Reading refuses a map whose values
no activation writes: a tree outside 16 to the head's `next_tree` or
held twice, an index owning other than 1 or 5, a role id 0, 65,535 or
past `next_role`, a statement id 0 or past `next_statement`, either
twice; binding, a source of another digest than the head's and a
column whose format passes its table's or precedes an earlier
column's. The head is the schema's one record: the superblock keeps
none (section 3), and `Ready` reports the head's version.

Plans are not stored. At open the server reads the source, parses,
validates and plans it again under the schema's child budget (section
10), and binds the catalog to the tree, which must have its counts;
the source is the one truth, and plans cannot disagree with it.

Tree ids are never reused either. A first version's tables, then its
indexes, take ids from 16 in declaration order; afterwards a new table
or index takes the head's `next_tree` onward, and a table or index
present in both versions, by name, keeps its trees. Prepare refuses,
typed, a version whose trees with the catalog's two pass the 4,093 a
client may hold (section 12).

- **Bootstrap**: a new store's first catalog is its source's, at the
  version it declares, at least 1. One activation (below) from no
  catalog creates the catalog and ledger trees and every tree of the
  schema, and writes the first ledger row.
- **Prepare**, online: the new source is parsed, validated and
  planned beside the active one, then td-db-client's
  `schema::migrate::classify` matches its tables, their columns,
  indexes, checks and foreign keys to the old ones and classifies each
  difference, refusing at the first it cannot apply, by kind, message
  and place. The new source names the same store and declares the
  next version. Instant: new tables, with any indexes, checks and
  foreign keys, since they are empty; new nullable or defaulted columns
  after all of an existing table's; removed indexes, whose trees the
  activation drops, checks and foreign keys; a foreign key's cascade
  bound; the default of a column every row stores; and any change of
  statements, roles, channels, aborts and grants. A table that gains
  columns takes its next row format, which adds them. Built (below),
  counted in `Changes`: a new plain, unique or trigram index on an
  existing table; a changed plain or unique index, the old one removed
  and the new one built beside it; a new check or foreign key on an
  existing table. A migration with builds or a program is begun before
  it activates; one without activates at once.
- **Begin**: one admin transaction, its request tagged like an
  activation's, makes the migration pending. It reads the head, which
  must be the base's with nothing pending (else `SchemaChanged`, or
  `Invalid` for another pending), creates every tree the migration
  adds, new tables' and indexes', stores the new source under (4) and
  the record under (3), and puts the head with `next_tree` past the new
  trees and `pending` the new digest. From its commit until an
  activation or a cancel, every write is maintained (below); a server
  restarted reads the record and source with `Pending::read` and
  prepares them again with `Prepared::resume`, which refuses any other
  migration.
- **Activate**: one transaction swaps the catalog's head, source and
  map and appends the ledger row, its store epoch the transaction's
  own. It is a `txn::Program` sent under
  the admin's role id with an operation id like any transaction, whose
  request digest covers the new version, the new source's and the
  program's digests and the old source's; its result is the new
  version. It first reads the head: one that is no longer the version
  and digest the migration was prepared from, which it records, aborts
  `SchemaChanged`, nothing applied; so does one whose `next_tree`
  moved since: a migration begun and cancelled in between took the
  ids an unbegun one's new trees would have, and one begun again
  after a cancel has trees and a record (its `first_tree`) other than
  a preparation from before it. A begun migration activates only
  when the head has it pending, its program has run whole, every pass
  is done (`built`) and no violation failed it; otherwise `Invalid`,
  nothing applied. It then deletes the record, the pending source and
  the passes' rows, and the ledger row takes the program's digest. A
  migration without builds or program is refused while another is
  pending. From
  its commit every connection bound to the old digest is answered
  `SchemaChanged` and must reconnect with the new one: an executor
  checks the head before every query and in every transaction's
  program, so a command queued behind an activation in its own group
  aborts too, while a snapshot taken before the activation still holds
  the old schema and serves it. There is no window with two live
  schemas. An uncertain activation is resolved by `Resolve` under the
  admin's role. Dropping a removed index reads its internal pages,
  never a leaf, outside the transaction's 256 storage reads and its
  deadline, the writer stalled for them: a GiB of index is 131,072
  pages, and short keys' half-full nodes of some 120 children make
  about 1,100 of them internal, 9 MiB read; separators near the
  1,120-byte key limit leave as few as 3 children a node, up to some
  40% of the pages. The sim's drop of 16,384 entries in 61 pages reads
  2 blocks.
- **Not online** in this format: removing a table or a column,
  changing a column's type or nullability or moving it, a new column
  before an old one, changing a primary key, a trigram index's scope
  or column, or the default of a column a migration added, which rows
  of older formats read. Add the new column and copy into it with the
  new version's commands once it is active; a program cannot (below).
  A row format holds every column ever added, in order, so a dropped
  column would stay stored with no statement reading it; only an
  export and import rewrites rows without it. Not built in this
  format (`Refusal::Build`): a trigram index on an existing table's
  blob column, whose trigram sets come with uploads a build cannot
  read. An export imported into a version that declares it builds it,
  the import extracting each blob's set (section 17).
- **Builds**: a begun migration is served by a `Builder`, an executor
  over the new schema and the prepared catalog that checks the head
  holds the base's version and digest, its own pending and the
  `next_tree` its Begin left, so one of a preparation a cancel made
  stale builds nothing and maintains nothing (`Busy`). A *pass*
  reads each existing table with a new index, check or child foreign
  key in primary key order, in build steps, each the program
  `Builder::build_step(slice)`: from the pass's cursor, the last key
  it read (the (5, tree) row; none before its first step), it reads up
  to `slice` rows (1 to 256), and for each puts its entries in the
  table's new indexes, a unique one probed first, evaluates its new
  checks and queues the parent checks of its new foreign keys, run at
  the step's end; then it puts the cursor, or `1` once the table's
  rows end. The step after the last pass's end marks the record
  `built`. A step stops before a row whose worst case, the table's
  planned insert bound, the visits, tree operations and log left no
  longer hold beside its tail (two puts and their log), and takes no
  row a pending trigram index's cap (1,024) would refuse. A step
  aborted `ReadBudget` on its transaction's 256 storage reads applied
  nothing; the writer runs it again with a smaller slice, down to one
  row, as it does a merge step.
- **Maintenance**: while a migration is pending an active schema's
  command must run through its builder, `command_building`, which
  hooks each row write (`Maintain`); one without, or with a builder
  of another migration, is `Busy("a migration is pending")`, nothing
  applied, checked with the head get every command makes. The hook
  keeps a row's builds only if a pass covers it: its key at or below
  the pass's cursor, or every key once the pass is done. It reads the
  old row, writes the new, takes the old one's entries out of the new
  indexes and puts the new one's in, as a step does. A row above the
  cursor is left to the pass, which reads it later as it stands then;
  a row at or below it was read and is kept by every write after. So
  each row's builds are made once, from its last state, none missed
  and none twice. A deleted row of a parent table a new foreign key
  names queues a child check against the child's path, which a pass
  has built up to its cursor and checks itself beyond. A new foreign
  key's `cascade` does not cascade the active schema's deletes; it is
  checked. Pending indexes are only written: the active schema's plans
  name none of them, and a build reads only its own. Once the record
  says the migration failed the hook keeps nothing more, reading the
  record once a transaction: its pending trees can then only be
  dropped, and a pending trigram index's rows reach no cap that would
  refuse the active schema's writes.
- **Violations**: a row a build does not hold for, a duplicate unique
  key, a check false, a foreign key whose parent is missing, met by a
  step or by the hook in a committed state, fails the migration: the
  first is recorded in the record, typed (`Violation`: the kind, the
  new schema's index, check or foreign key, and the row by its table's
  tree and primary key, or a parent's), and sticks even if later
  writes remove it. It never aborts the writing transaction. The hook
  judges the state a transaction leaves, not each write's: a write
  whose row holds a unique key another row's entry holds, or makes a
  check false, defers its verdict, its entry not put, and at the end
  the row is read again (none if deleted) and its unique keys probed,
  its entry put if free, and its checks evaluated; so two rows that
  swap a key, or a row false between two writes, fail nothing. A row
  deletes only its own unique entry, never one another row holds.
  Past 1,024 deferred rows or 64 KiB of their keys a transaction, a
  write's verdict is its own, which may fail a migration the end
  would not have; foreign keys are judged at the end as always. A
  failed migration does no more builds or maintenance and cannot
  activate; it is cancelled.
- **Program**: the new source's migration commands, `command name() for
  migration { ... }`, without parameters or roles and admin only, each
  its version's own (a command of the old source's program declared
  again is refused, `Refusal::Program`; a first version `create` or
  `Prepare` makes declares none, while an import's target may declare
  the export's version's own program, which ran where it was exported,
  and no other, section 17). Once every pass is done each runs, in
  declaration order, as the program `Builder::program_step(caller)`: an
  ordinary transaction planned and executed like a command, against the
  new schema's tables, its new indexes complete. It reads the head and
  the record, two visits the planner keeps for it with the head's put
  back, counted one more command; so a restart resumes at the next, and
  none runs twice. It writes an existing table in the format the active
  schema reads, and refuses (`Invalid`, nothing applied) a column added
  since set to other than its default, uploads, and any write to a table
  the active schema holds to more than the new one does: one that loses
  or changes an index, loses a check, or is the child or parent of a
  foreign key the new schema drops or changes. Run under the new schema,
  such a write would go unchecked by the active one's rule, and a cancel
  keeps it. Its SHA-256, over each command's declaration as spelled from
  `command` to its closing brace, each after its length as a `u32` big
  endian, is the ledger's program digest.
- **Scheduling**: `Builder::work` names what the writer runs next
  between client groups: nothing more once failed; then a merge of a
  pending trigram index whose rows need one
  (`TrigramState::needs_merge`); then build steps until `built`; then
  the program's commands; then the activation. A vacuum of a pending
  index waits for its activation.
- **Cancel**: one admin transaction ends a pending migration, failed
  or not: it drops every tree it created (from the record's
  `first_tree` to the head's `next_tree`, at most the 4,093 trees),
  deletes its source, record and passes' rows, and clears `pending`.
  A head no longer the active schema it was given aborts it
  `SchemaChanged`; it refuses (`Invalid`, nothing dropped) a record
  whose `first_tree` is below the first user tree, at or below a tree
  the active schema names, or past `next_tree`, and a pass row of
  other than a 5-byte key.
  The tree ids stay taken; what its program committed stays.

Each table's rows are written in its row format, 0 at first. A row of
an older format lacks the fields added after it and reads their
default, null for a nullable column without one; nothing rewrites a
row but a write to it, which writes the table's format.

## 16. Server

### Process

`td-db-server serve --store FILE --run DIR --config FILE`, one store per
process, supervised by td-svc. Threads:

- one **writer**;
- one **checkpoint** thread (early write-out; scrub comes with its
  step);
- one **archiver** thread when the configuration names an archive,
  for the process's life (section 17);
- one **acceptor** per role socket and one for the admin's;
- `connections` **connection** threads (default 128, ceiling 508),
  each owning a slot's buffers and two reader slots (a held snapshot
  and a `Hello`'s or query's beside it), and two more for the admin's
  slots; four reader slots more serve the writer and the checkpoint
  thread, so `Begin` and `Hello` never find the readers full.

As built the checkpoint itself runs on the writer between groups
(section 6), so no checkpoint races a group; the checkpoint thread
writes the pages of one that is due, and a quarter-dirty cache, out
early and in parts, which is safe beside the writer.
The acceptors and every slot's buffers live as long as the process. The
writer, the checkpoint thread and the connection threads live for one
**generation**: the span one active schema serves. An activation ends
it: the writer closes its queue and answers what is queued
(`SchemaChanged` for a `Txn`, `Busy` otherwise), each connection thread
returns between requests, and the next generation reads the new catalog,
builds its executor pool and the gate over it, and starts them again
over the same slots, whose streams, snapshots, uploads, tickets and
partly read frames carry over. The activation's answer is posted only
once the generation is marked ending, so a request read after it, its
admin's or a client's it told, is the next generation's. A connection
bound by `Hello` to the old digest is answered `SchemaChanged` for
every `Query`, `Txn` and `Resolve` after; one reconnects with the new
digest. A swap waits for each connection thread to finish the request
it is serving: at most the statement deadline, a query's wait for an
executor within it, with the rows to its next judgment, one frame of a
page written while its executor is held (1 s), and a write timeout (its
last rows and `Done` together, `Stats`'s frame and `Status` together,
or a refusal), 16 s with the defaults; a backup, export or verify
streaming from its hold ends at its next frame, so it takes two write
timeouts, 20 s, besides the reads between frames: the frame in flight
when the swap is marked, then its refusal, or its last frame, then
`Status`. Then a tick, every frame's write
bounded by the clock and not by the socket's per-wait timeout, which a
peer reading a little at a time would stretch; a `Wait` ends at the
swap. A committed cancel of a begun migration ends the generation too:
its `Begin` took tree ids the generation's catalog does not know, and a
migration prepared next must start from the store's.

std has no readiness API, so each connection is a blocking thread with
`set_read_timeout` (a 100 ms tick, so a thread sees the end of a
generation or a stop) and `set_write_timeout` (the configuration's). A
connection reads a frame into its slot's buffer and answers queries,
snapshots, uploads, reads, `Wait`, `Now` and `Stats` itself; it queues a
`Txn`, a `Resolve` or one of the writer's admin requests on the writer's
queue, a ring of slot numbers that never holds more than the slots, and
waits unlocked for the writer to post the answer into its buffer; should
the writer return without posting it, the wait ends within a tick of
that and answers `Busy`. A posted answer always wins: the wait looks for
it again, under its lock, after seeing the writer gone, so that a writer
that posts and then returns is never answered `Busy`, which a first send
would retry. The writer takes up to 64 queued slots at once, client
requests or one admin request alone, and runs the client ones as one
engine call on its own executor; while a migration is begun each group
is one request, whose program runs through the builder's hook (section
15). Between groups it calls the engine's growth step ("Growth",
below) and runs one maintenance step, in this order: a
checkpoint when due; the pending migration's next work (a pending
trigram merge, a build step, a program command); receipts past their
horizon and those of roles the catalog no longer names (section 12);
each active trigram index's merge before its vacuum (section 14). A
step aborted `Budget`, `ReadBudget` or `Footprint` runs again with half its slice, and a committed
one doubles it back toward its ceiling. One that still aborts at a slice
of one, or fails otherwise, backs its kind (the migration's work, or the
trigram steps) off for a second, so that the other kinds still run. Dead
roles' receipts are swept until none is left, then not looked for again
in the generation.

An acceptor hands a stream to a free slot within its role's quota or
closes it after one `Busy` frame, without reading, so that the peer's
`Hello` may fail to be sent; td-db-client then reads that frame and
answers `Busy` as it says. A role holds at most its quota, and
past its reserve only while the slots no role reserves are not all
taken, so that one role's pool cannot exhaust another's; the admin
role always has two slots of its own. A connection idle inside a
snapshot past 30 s, or outside one past its role's idle limit, both
counted from its last answer or byte read, is closed; so is one whose
frame does not decode.

Queries share a pool of `executors` (section 10), and `Hello` needs
none. A role holds at most its `executors` of them at once and always
has its `executor-reserve`: by default each role reserves one when the
pool has one for each role (none otherwise) and may take any the other
roles' reserves leave, so one role cannot take another's. Each
generation with a catalog builds its gate (`ExecGate`) from the
validated configuration and its pool, and fails without one: the pool
is not empty and holds every role's reserve, as `Config::check`
already ensures, so a role within its reserve always finds an executor
free. A query past its role's share, or finding none free, waits for
one given back, at most 100 ms (`EXEC_WAIT`) and never past its
deadline, the statement deadline from its request's last byte read;
past that it is answered `Busy`; a role whose share is none, at once,
as is a query on a `Begin` snapshot already past its age or revoked
(`Busy`, the snapshot dropped), which would take an executor only to
give it back. Waiting queries are counted, not queued: a role's queries
wait on one condition variable, and the gate counts each role's
executors held, queries waiting and wakes sent and not yet taken up.
Whenever its lock is free it holds one invariant: a role is sent no
more wakes than it has waiting queries, and a role with more waiting
queries than wakes is one whose share would not admit another executor
were each woken query already holding one, a role at most its cap (an
arrival of a role at its cap may have taken the executor its woken
query was woken for, and that query takes none). An executor given
back, and a woken query that takes up a wake but no executor, wake
queries round from their role, its own last, until that holds again.
A woken query stays counted as waiting until it retakes the lock,
reading the clock first, and takes no executor past its time, passing
its wake on. So an executor some
waiting query's share admits always has a woken query on its way to
it, and no query sleeps out its wait beside one. A query arriving as
one comes back may take it first, so a wait is bounded by its cap, not
by its place: the woken query that loses passes its wake on and waits
on. A waiting query holds its connection's thread and slot and nothing
more, and the gate's counts are fixed arrays, so section 10's budget is
unchanged. The client has no retry of its own, holding no clock: a
query answered `Busy` applied nothing, and its caller sends it again
after a pause of its own and within its own deadline; a `Txn`'s `Busy`
is the outcome table's *retry*. Within `Begin` a query or blob read
answered `Busy` `snapshot expired` is the exception: the snapshot was
found past its age or revoked, before the wait, after it, as the page
ran (rows already sent were an incomplete page) or as the blob was
read, and that answer has ended it as `End` would, so a query sent
again would read a snapshot of its own and the caller begins again. A
snapshot found so under any other answer is kept for the next request
to find.

A query holds an executor only within the gate's scope
(`ExecGate::with_executor`), which gives it back, waking a waiting
query for it, before it returns; no answer is written within it. The
scope encodes the query's last rows and `Done`, its continuation
copied out, or its refusal, a `Begin` snapshot found expired once the
wait is over among them, and the connection writes that after the
scope. The one exception is a page's full frame, written while its
executor is held because the executor's next rows need the frame's
room: it must go within 1 s (`HELD_WRITE`) or the connection closes, so
a peer that reads nothing holds no executor longer than that.

Uploads share the store's 24 (section 11): a role holding no
command with a `blob` parameter is refused `BlobBegin` (`Denied`); a
connection holds at most `uploads-per-connection` uploads and unlinked
tickets, and a role's connections together at most its `uploads`, past
either `Busy`; an upload's deadline is the client's, at most
`upload-timeout-ms`. A share returns when a commit links the ticket, its
deadline passes, a new `BlobBegin` drops the upload, a ticket for the
same blob on the connection supersedes it (a transaction links the
connection's newest), or the connection closes. The shares guarantee a role its uploads only while the roles'
`uploads` sum to at most 24, which the defaults give six roles.

The configuration is a text file of `key value` lines, `#` starting a
comment; a word is UTF-8 and ends at ASCII whitespace, a control
character or `#`; every key at most once, an unknown key or a value
out of range refused with its line number, parsed without allocating:

```text
connections 128            # 1 to 508 role slots
executors 16               # 1 to the connections; default min(it, 16)
cache-frames 8192          # 1,024 to 4,194,304
snapshot-max-ms 30000      # 1 to 300,000
statement-deadline-ms 5000 # 1 to 30,000
blob-max 67108864          # 1 to 1 GiB
upload-timeout-ms 300000   # 1 to 3,600,000
uploads-per-connection 2   # 1 to 24
write-timeout-ms 10000
admin-idle-ms 600000
backup-max-ms 3600000      # 1 to 86,400,000: a backup's hold
clock-jump-ms 0            # 0 to 86,400,000; 0: follow any clock
archive DIR                # absolute, plain, one word, <= 512 bytes
max-size 64G               # 0, or 4 MiB to 1 TiB; 0: never grows
grow-step 1G               # 0, or 8 MiB to 1 TiB; 0: only by `Grow`
grow-below 1G              # 0 to 1 TiB; default the step
role NAME group GID [reserve N] [quota N] [idle-ms N] [uploads N]
     [executors N] [executor-reserve N]                  # one line
```

Sizes are bytes or take a `K`, `M`, `G` or `T` suffix; `max-size`,
`grow-step` and `grow-below` are whole 8 KiB blocks.

A role is named as the schema declares it, by the grammar's rule for a
role's name (section 13: case-sensitive, neither reserved nor
`migration`), `admin` excepted; its group
is numeric; its quota defaults to every slot, its idle limit to 60 s and
its uploads to 4 (0 to 24), and its executor share as above, the
reserves at most the pool. At most 16 roles, and their reserves at most
the slots. A role the configuration names and the active schema does not
declare is answered `Denied` at `Hello`.

Memory is one budget drawn at start (section 10): every slot's three
frame buffers (request, answer, rows) and 1,024 blob handles, the
admin slots' 1 MiB sources, and per generation two schemas (the active
one and a prepared migration's), the executor pool, the writer's
executor and a builder's, and the one backup or verify that runs at
a time (an executor and 11,723 KiB more, past 481 GiB of maximum
16 KiB a GiB more, section 17), the archiver's
entry buffer, and a trigram set's buffer for each upload or ticket the
roles' shares admit at once, which uploads and tickets keep across
generations as they do their extents (section 14). Nothing is allocated
per request: a page's
rows go out a frame at a time from the slot's buffer, and a `Txn`'s
canonical bytes are built in it.

Supervision: the exit status is 0 after an orderly stop, 1 when the
store fails (section 7) or cannot be opened, a checkpoint at the stop
fails (the writer's last, or the one after the archiver drains), or
the archiver's drain at the stop fails or its `running` mark is not
there to remove (the mark then stays, section 17), 2 on a usage or
configuration error. A start
refuses root, whose sockets every client refuses (`td_fs` admits no
shared socket root owns), and a process whose `/proc/self` reads as
root's while `/proc/self/status` names another effective user (one
not dumpable, whose owner `td_fs` cannot tell), and checks the run directory: absolute, with
no `.` or `..` component and no trailing slash, every socket path under
it within 107 bytes, every directory above it as `td_fs` checks a
shared socket's ancestors (root's or the server's, a directory, written
by no group or other), and the directory as "Roles" below says; only
then, nothing under it touched, it opens and recovers the store, checks that its archive flag and the
configuration agree (an
`archive` line exactly when the flag is set, either way refused with
what to run), checks the archive's directory, binds the sockets and
checks each as its clients do, and only then takes up the archive
(section 17), before anything is served; a start that fails unbinds
its sockets, removes the socket directories it made, and leaves the
archive as it was. SIGTERM keeps its default action: catching it
needs a signal syscall surface, and recovery makes a stop by signal as
safe as a crash. Nor is `SIGXFSZ` caught: a fill past the process's
file-size limit kills the server, which is safe as a crash is; a death
that left bytes past the store's size makes the next start wait before
growing again ("Growth", below). A service runs without such a limit,
or with `max-size` under it. The orderly stop is the admin's `Checkpoint` with
body `[1]` (`td-db-server stop --run DIR`): the writer checkpoints,
answers, the archiver copies what the log holds and a checkpoint
records it, and the server closes its sockets and exits 0. It keeps
the connection that asked the stop open until it has let the store
and the archive go, so that `stop` returns once the store is free for
an offline command (or says it waited 60 s). `stop` says only that:
whether the stop's last checkpoint and drain succeeded is the server's
exit status, which its supervisor reads. `td-db-server checkpoint
--run DIR` sends body `[0]`: a checkpoint now, answered with its
commit. Each acceptor,
blocked in `accept`, is woken by a connection of its own made from a
thread that the stop does not wait for: a full backlog blocks that
connect, but then `accept` has connections to return anyway, and the
blocked connect fails when the listener closes. Readiness is
`td-db-server stats --run DIR`, which exits 0 once the admin socket
answers, after every socket is bound. The log is lines on stderr, cut
at 255 bytes and at most 32 a second, the rest counted; nothing is
logged per request.

Rejected: an event loop (needs `epoll` or `io_uring`, a syscall
surface); a small worker pool with queued requests (a blob transfer or
slow peer would hold a worker, so it degenerates to thread per
connection plus a queue).

### Growth

The engine grows its store while it serves, by section 3's two
phases, up to its maximum (section 10). Its growth is one state, idle,
filling toward a target, or waiting until a time, and one step
(`Engine::grow_step`) that makes at most one transition or fills one
slice, by the engine's own monotonic clock, on the writer's thread
between groups. `grow_due_ns` says when the step can next do
something, so a writer's wait for work is cut to it; `grow_to` is the
admin's: it fills toward a target whatever the threshold, the step or
a wait, which it ends, a tail's or a refused slice's, restarting the
backoff below at 1 s, refuses one past the maximum or under `MIN_GROW`
past the size, and ends a growth at a target at or under what is
filled. Nothing a client is answered depends on the state. A
caller that never calls the step leaves the engine idle, and the engine
then does what it did without growth, but for the one checkpoint
before a hold is revoked for space (section 6). `DbConfig` carries the
growth's figures, in blocks: `grow_step`, what one automatic growth
adds, 0 for none; `grow_below`, the threshold; and `tail`, below.

The server grows its store up to its maximum: the larger of
`max-size`, 64 GiB by default, and the store's size. The free set and
the checkpoint's floor are sized for that maximum at start (sections
6, 10). A store created larger than `max-size` serves and does not
grow, said once at start: as a `max-size` under the store's size
when a line names it, as a store past the default when none does. `max-size 0` fixes the store at its
size: `Grow` is refused and `Stats` says `grow_state off`. `grow-step`,
1 GiB by default, is what one automatic growth adds, and `grow-below`,
by default the step, the threshold; the engine cuts the step to the
store's size and the threshold to a quarter of it (below), so a 16 MiB store
grows by 16 MiB when under 4 MiB is left. `grow-step 0` leaves growth
to `Grow`. The configuration refuses a `grow-step` or `grow-below`
other than 0 beside `max-size 0`, `grow-below` beside `grow-step 0`,
and either past `max-size`. The writer calls the step once a pass, before its
maintenance step, so a growth filled is published by that pass's
checkpoint, and cuts its wait for work to `grow_due_ns`. It logs
within the log's rate ("Process"): a growth started, and
why; a target raised; each publish that raised the size, and how long
since the growth started, which a checkpoint during a fill can make
more than one per growth; a growth `Grow` ended; a fill the filesystem
refused, at once and then at most once a minute; the store at its
maximum, or within `MIN_GROW` of it, once; space low (usable under the
threshold) while the store cannot grow (off, at its maximum, waiting,
or with `grow-step 0` and no growth filling), once until usable has
been over twice the threshold; a refusal for space even with growth
enabled, at most once a minute; and, at the orderly stop, a growth it
leaves short of its target, or filled bytes it leaves unpublished.
The orderly stop ends a growth under way at what it filled
(`grow_to`) before its last checkpoint, so that checkpoint publishes
all of it, which the rule below that keeps `MIN_GROW` for a fill's end
would otherwise withhold, as much as a step, leaving it a tail and
the next start a 60 s wait. Filled past the count by under `MIN_GROW`,
which no checkpoint publishes, stays a tail, and the stop line says
how much: with the target not reached, or alone.
What it has said is the server's (`growlog.rs`), kept across
generations as the engine's growth is, and each decision is a function
of that, what a pass's end sees and the time. At start it logs bytes
past the store's size, saying whether growth waits.

The engine can grow while `grow_step` is not 0, the store is at least
`MIN_GROW` (section 6) under its maximum, and it is not waiting. Then
it starts a growth, once any growth filled and not yet published has
been:

- when the room ordinary writes can take falls under the larger of
  the threshold and the reserve. The room counts blocks awaiting a
  checkpoint or a pin as free, since they return without growing, so
  churn of constant size under a backup does not grow the store. The
  threshold is `grow_below`, at most a quarter of the store's size, and
  the growth adds `grow_step`, at most the store's size and at least
  `MIN_GROW`, in whole slices;
- when a request's need of free blocks is unmet. A transaction or an
  upload refused `Space` for too few blocks records its
  need, the free blocks it had to
  find, with what its group held back counted, since a request sent
  again finds them. A transaction refused at its first op asks for that
  op alone, so it grows the store by at most what the op lacked; sent
  again, it may be refused at a later op. A transaction refused at a
  later op adds the ops after it, each at what those before it took,
  rounded up, and at most an op's bound (`OP_BLOCKS`): an estimate, not
  a bound, so a transaction whose later ops take more than its earlier
  ones may be refused again and grow again. A lost blob reference
  counts the guards of the last reference to a `blob_max` blob in 64
  extents, one a manifest row and two, until its manifest is read,
  then those it makes, a put's or a last one's. A transaction or upload
  refused `Busy("space awaits a checkpoint")`, and the writer finding
  free blocks under twice the reserve while a hold pins releases, record
  theirs as waiting for a checkpoint. Uploads record in one cell of the
  `Db`, which the engine takes at its step and before each checkpoint;
  the larger need is kept, and it waits only if both did. Once a
  checkpoint has completed since a waiting need was noted, or at once
  otherwise, if the free blocks are still under the need, the store
  grows to the smallest size, in whole slices past `MIN_GROW`, at which
  they are not, with the reserve as it will be there and every free-set
  page counted at that size, since the publishing checkpoint may give
  each a new block and holds the one it replaces until the next. A need
  never told to wait grows at least by the threshold's growth. What the
  checkpoint reclaimed is not asked; the free blocks say. A need met is
  forgotten, and so is one whose request is served: an upload of the
  same blob granted, or a transaction of the same op id committed (a
  need of more than one request names none). The `Db` keeps the last
  upload granted between the engine's takes, so a second grant hides the
  first, a need recorded after its own grant can be forgotten, and a
  tag, 64 bits of a blob or op id, can match another's; the request
  refused again records its need anew. A larger one raises a growth
  already filling; one noted while waiting is judged when the wait ends;
  a new engine starts with none. To the engine a refused request stays
  refused, and succeeds when sent again. The server holds it instead
  ("Held for room" below).

- when an upload found enough free blocks, but not in 64 runs, and
  was refused `Space` for it. Free blocks cannot meet that, and it notes
  no need: the `Db` keeps the size of the largest such upload, one
  number, which the engine takes and clears at its next step. If the
  engine is idle, no growth awaits its publish and no need starts one,
  the store then grows by all of the upload, in whole slices past
  `MIN_GROW`, and every free-set page. Otherwise a
  growth under way keeps its target, publishes once it has filled as many
  blocks as the upload has, and the upload, sent again, is
  granted or asks anew. The checkpoint that publishes new blocks clears
  the number under the free set's mutex: whoever was refused before it
  did not see them, and must not start a second growth.

  Blobs take the highest free blocks, so the new ones hold the upload
  unless others cut them up first. Scattered uploads grow a store by at
  most 8/7 of the sum of what was written into the new blocks meanwhile,
  two of the largest such uploads, a slice and the free-set pages. What
  was written counts whether it is kept or not: a blob deleted since, an
  upload given up or expired, a page released. Blocks never written lie
  in one run a slice, as blobs fill it from the top and pages from the
  bottom, and whenever an upload is refused the 64 largest runs hold
  less than it, any other at most 1/64 of it. The factor is for a
  `blob_max` up to 64 MiB, the default, an eighth of 64 slices. Above it
  the factor is worse, 2 at 256 MiB, and from 512 MiB on there is none:
  uploads of one block that come all the time can cut every slice, and a
  larger upload then grows the store to its maximum, and is stored only
  once they pause.

Never past the maximum. There a store whose free blocks are scattered
refuses large uploads until deletions join free blocks. Offline `recover`
grows for an upload it replays (section 17).

A slice runs once the last slice's own duration, at most 1 s, has passed
since it ended, the last growth's slice included: growth has at most half
the writer's time, unless syncs take over 1 s. While a refused request
waits for blocks, those a checkpoint may yet give and an upload found
scattered included, the pause is an eighth of
that: the client waits for that room, and the whole pause would keep a
slow disk's growth behind it, while none would let the writer take the
sync gate again before an upload that waits for it wakes. Either way a
group runs between two slices, so a commit waits behind at most one.

The slice's size bounds that wait (`pace.rs`). A slice's bytes take at
most 1 s (`GROW_WAIT_NS`): the shortest deadline td's clients give a
transaction is the forge's 5 s (the mail server's is 9 s), one that
passes in the queue drops the transaction, and 4 s are left for what else
is before it, a group, a checkpoint, the bytes their syncs write and a
sync's latency. The time is the bytes' alone: a sync's latency no size
changes, and a commit's own sync has it too.

- A growth, and one resumed after a wait, begins at a 64th of the largest
  slice, 128 KiB of 8 MiB, which keeps the bound with nothing measured at
  256 KiB/s or more. Each slice is at most twice the last, so on a
  fast disk the seventh is the largest. On a filesystem nearly full, each
  resumed growth so fills some of what is left, down to a least slice.
- The next slice is sized to take 0.5 s, half the bound, by the last
  one's time: a disk that turns twice as slow from one slice to the next
  still keeps it, and one ten times as slow the 5 s.
- All that the last slice took counts as its bytes' time, a sync's
  latency and a stall too. They took no more, so on a disk of a steady
  speed no slice's bytes take over 0.5 s, whatever its syncs do. A
  stalled sync costs its own time, a pause of 1 s and a few small slices.
- A fast disk comes to its largest slices while a sync takes up to 0.4 s,
  the later the longer it takes. One whose every sync takes 0.5 s or more
  keeps the least slice: it grows by 128 KiB a sync, 1 GiB in 8,192 of
  them. Latency is not told from the bytes' time by comparing slices,
  since a stall in one of them makes the other's bytes look free, and a
  slice many times too large follows.
- Before a slice, under the same gate, the engine syncs what others wrote
  and did not sync, an upload's bytes mostly, which the slice's sync
  would else write and its time count.

The bound does not cover a disk under 256 KiB/s, nor a stalled sync
itself. An upload's syncs and those before a checkpoint are bounded the
same way (section 7, "Written in parts"), each by itself: a commit beside
all three may wait for one of each.

**Held for room.** A client need not send a request again because it
met a growth: a transaction or an upload that the engine refuses `Space`
or `Busy("space awaits a checkpoint")` is held by the server while a
growth may give it room (`room.rs`), and answered the refusal only when

- no growth can: the growth waits for the filesystem, having been
  refused; or none runs and none may start (off, at the maximum, or
  `grow-step 0`); or an upload would not fit beside what is live at the
  maximum;
- its time is over: a transaction's deadline, and for an upload its
  timeout, at most 9 s (`UPLOAD_HOLD`). An upload's timeout says how long
  it may live, up to an hour, not how long its client waits for an
  answer: the mail server waits 10 s, as long as a transaction's deadline
  may be, and then gives up the connection. A held upload keeps the
  connection and one of the role's uploads even once its client has
  gone. The least growth, 8 MiB,
  is filled and published in 9 s on a disk of 1.2 MB/s or more, and in
  the 5 s the forge gives a transaction on one of 2.2 MB/s.

The end of the generation or the server ends the hold as it does a
request not yet queued. A held request waits on its own connection's
thread: it is not in the writer's queue, takes no writer's time and
keeps no blocks, and there are no more of them than connections. A
refused transaction applied nothing and left no receipt, so it runs
again as it was read, its place among other connections' lost.

It is tried again only when the engine says so (`take_turn`, once a pass
of the writer), since each try is a transaction's work and the same
refusal while nothing changed. The engine keeps, until then, the
smallest need refused and, for uploads found scattered, the count that
publishes blocks enough for one, and drops both where no growth may give
room, since each request then has its refusal. All held requests ask
again

- after a checkpoint that gave blocks, its own releases' or a growth's:
  a transaction's need is an estimate, which fewer may do for, and a
  scattered upload's pieces may be joined;
- once the free blocks meet that smallest need, whatever else gave them:
  an upload given up, a refused group's own;
- when the request of that need is granted, since only it was kept;
- when nothing works toward it any more: no growth runs, awaits its
  publish or is asked for. A growth is for the needs there were when it
  began, and others may take its room.

Else what is kept is never dropped but by telling them, so none waits for
nothing; one refused again is noted anew. While it is kept, a growth
that fills publishes each `MIN_GROW`, for a scattered upload once its
count is filled. What becomes of a held request, by what happens to it:

| While held | Then | The client is told |
| --- | --- | --- |
| Blocks come | tried again, and held on if they are too few or others took them | its answer |
| A checkpoint that gives none | held; a need told to wait for it now starts a growth | nothing yet |
| A snapshot pins what a checkpoint would give | the checkpoint is due all the same, then as above | nothing yet |
| The filesystem refuses the growth, or none may start | refused at the writer's pass | `Space`, or `Busy("space awaits a checkpoint")` |
| Its deadline, or an upload's 9 s, passes | refused; a try that comes after a transaction's deadline is dropped unrun | the refusal it had, or `Deadline` |
| The client goes away | held on, and answered into the closed connection; a transaction may so commit, as one queued may | nothing |
| The schema changes | not run | `SchemaChanged`, an upload `Busy("the schema is changing")` |
| The server stops | not run | `Busy("the server is stopping")` |
| The store fails | not run, as nothing of it was applied | as at a stop, or as at a schema's change if it is seen before the server knows |
| Tried again and queued as the store fails | its outcome is open, as any queued one's | `Fatal` |

The refusal that holds a transaction is posted with the answer to that
one try (`Posted`), and nothing of it is kept in the connection's slot: no
later request, nor another connection in the slot, meets it.

A slice refused for space (section 3) leaves the store serving and the
engine waiting, 1 s, doubling to 60 s and reset by a slice that
succeeds; then it fills again toward the same target, and so takes space
as the filesystem regains it. While a growth fills or waits to fill
short of its target, a checkpoint, whatever runs it, publishes what is
filled up to the target less `MIN_GROW`, and only when that is at least
`MIN_GROW` past the count: the fill's end always has at least `MIN_GROW`
to publish, none of it is stranded, and a wait on a full filesystem
withholds less than twice `MIN_GROW` of what it filled. Such a
checkpoint is due while the growth waits, and, filling, for each
`grow_step` (at least `MIN_GROW`) it could publish, or once it may serve
a request refused for blocks. An offline growth (`grow_blocking`) ends an
online one
filling or waiting to fill, whose remainder its checkpoints would
otherwise strand.

A store opened with bytes past its size (section 3) had a growth that
did not finish, perhaps of a failure that would recur at once. The
caller says so (`DbConfig::tail`), and automatic growth then starts in
a 60 s wait, every time, unless the engine cannot grow, when there is
nothing to wait for; a wait that ends with no target is idle, and
`grow_to` ends it. Nothing durable records it: a process whose fill
kills it, or whose growth is left unfinished again and again, cycles
at most once a minute and serves in between.

### Roles

The role is the socket. For each role the server binds
`DIR/<role>/socket`, mode 0660, in a directory of mode 0750, both owned
by the server's UID and the role's group, which is the form
`td_fs::check_server_socket` verifies on the client side. The kernel's
permission check on `connect` is the authentication; there are no
passwords or tokens and nothing to rotate. The admin socket is private
to the server's UID. Peer credentials (`UnixStream::peer_cred`) are
unstable in the pinned toolchain and are not used; if stabilized they
may be added as a second check, not a replacement. Processes that share
a group share a role and are not distinguished.

As built the server creates `DIR/<role>` (or takes over one of its
own), sets its group and mode, binds the socket, then sets the
socket's group and mode with std's `chown` and permissions, replacing
a stale socket of its own and refusing a path it does not own. The
admin's is `DIR/admin/socket`, 0600 in a 0700 directory. `DIR` itself
must be a directory of the server's UID that neither group nor others
may write, checked before anything is bound. Once bound, each socket is
checked as its clients check it, a role's with
`td_fs::check_server_socket` and the admin's with
`check_private_socket`, so a run directory under one that another user
or any group or other may write, sticky or not, is refused at the
start rather than by every client. Sockets are removed at an
orderly stop and replaced at the next start after a crash; at start
the sockets of roles the configuration no longer names are removed,
and a bind that fails removes the sockets bound before it. Errors
about these name the path.

### Admin requests

The admin socket takes the admin requests and `Hello`, `Now` and
`Wait`; a role socket answers an admin request `Denied`. The bodies
this server gives the opaque admin frames (`server::admin`, shared by
the server, its command line and tests):

| Request | Body | Answer |
| --- | --- | --- |
| `Stats` | empty | `Stream` (text lines), `Status` |
| `Checkpoint` | `[stop:u8]` | `Status` `commit_seq:u64` |
| `Prepare` | `last:u8` source bytes | `Status`, see below |
| `Activate` | `op:u8 op_id[16]` | `Status` `commit_seq:u64 version:u64` |
| `Verify` | empty | `Stream` (text lines), `Status` `findings:u64 commit_seq:u64 state[32] receipts[32]` |
| `Backup` | empty | `Stream` (the backup stream), `Status` `commit_seq:u64 frames:u64 blocks:u64` |
| `Export` | empty | `Stream` (the export stream), `Status` `commit_seq:u64 frames:u64 bytes:u64 state[32] sha256[32]` |
| `SetBarrier` | `set:u8`, 0 or 1 | `Status` `commit_seq:u64` |
| `Grow` | `to:u64` (bytes) | `Status` `size:u64 target:u64 max:u64 ended:u8` |

A `Status` body is `0` and its fields, or `1`, `len:u8` and a message.
`Prepare`'s source exceeds a frame, so it comes in frames, each with
`last` 0 answered `0 received:u32`; the last, with `last` 1, has the
writer parse, plan and classify the whole source against the active
catalog (`Prepared::next`, or `Prepared::first` on a store without one)
and answer `0 begun:u8 version:u64` then the sixteen `Changes` counts as
`u32`, `begun` 1 when it must be begun before it activates. The writer
takes admin requests one at a time. A refused source's message names the
step that refused it, parse, plan or classification (section 15), with
its kind, line and column, and message: a source past a schema's memory
names only the step, a catalog refusal says only what failed, and a
lineage refusal of the whole source (offset 0) has no place. `create`
and `import --schema` say the same of their source. A later `Prepare`
replaces a prepared migration not yet begun and is refused while the
store has one pending; a source refused, or abandoned before its last
frame by any other request, is dropped, and a `Prepare` frame the
writer's queue does not take (`Busy` at a swap) is sent again from its
first. `Activate`'s `op` is 1 to begin it, 0 to activate it (refused,
naming why, until its builds and program are done), 2 to cancel it; each
runs as the admin's transaction with the given operation id. A `Begin`
that commits and whose builder cannot then be made is cancelled at once
and answered so, rather than left pending with every write `Busy`. One
whose new indexes may take more bytes than ordinary writes still have,
with what the store may grow by and its filesystem has free, is refused
before it writes anything, saying both numbers: begun, it could fill the
store. An index is taken at its most (`Prepared::left`): what its rows'
bytes, or its widest entries, come to and 16 bytes an entry, or four
bytes for each byte of text under a trigram index, in pages half full.
Cancel and the pending state are the store's record's, not this
process's: a server that starts on a store with a migration pending says
`migration begun` in `Stats` from the first and resumes it
(`Prepared::resume`), and if it cannot it logs why, `Stats` says
`migration failed`, writes are `Busy`, and the admin's cancel ends it. A
`Prepare` is refused whose schema, plans and catalog with its
source do not fit the 32 MiB a generation gives them, or whose executor
does not fit its 8 MiB, both charged to the server's budget (section
10). `Verify`, `Backup` and `Export` have the writer checkpoint and hold
that checkpoint (section 17), then the connection's thread streams from
the hold while the writer goes on; one of them runs at a time: the
connection takes the generation's audit memory before it queues the
request and holds it until the last `Stream` frame is sent, releasing
it before the final `Status` (section 17), and another is refused while
it does.
`SetBarrier`
checkpoints with the barrier bit set or cleared, then serves
accordingly. `Grow` sets the growth's target and is answered at
once, with the store's size, the target (0 when there is none) and the
maximum, in bytes, and `ended` 1 when it ended a growth under way;
`Stats` reports the growth. A `to` at or under what is filled ends a
growth there, though a trigger that still holds starts another:
`grow-step 0` is what stops automatic growth. With no growth under way
such a `to` changes nothing: `grow --run` says the size when it is at
least `to`, and otherwise that `to` is filled and awaits a checkpoint,
which `--wait` waits for; a checkpoint publishes only once `MIN_GROW`
is filled past the size, so under it `--wait` ends short. One less
than `MIN_GROW` past the size, past the maximum, off a block, or under
`max-size 0` is refused, saying which. `Follow` is answered `Denied`
(section 17). The command line's `prepare`, `begin`,
`activate`, `cancel`, `stats`, `stop`, `checkpoint`, `verify --run`, `backup`,
`export --run`, `barrier` and `grow --run` send these; `grow --run
--wait` then reads `Stats` each second until the size reaches `to`, or
the growth is waiting, off, at its maximum or ended short of it (idle
with nothing filled at two readings in a row, since one can fall
between the answer and the writer's next pass, or idle and unchanged
for 30); it returns at once when nothing is under way; `archive-enable`,
`archive-disable`, `verify-archive`, `prune-archive` and `recover` run
offline (section 17). One table names each command's forms and the
flags each takes (`main.rs`, `COMMANDS`): a command runs only when one
of its forms takes every flag given, so another command's flag, such
as `recover`'s `--to-commit` given to `prune-archive` or `grow`'s
`--to` given to `recover`, is a usage error (exit 2) that does
nothing, never a flag ignored.

### Protocol

`td-db-client` owns the frame codec (`wire`), the typed value
encoding, the schema source parser a client needs to resolve statement
names to declaration indexes, and a blocking `Client` with the outcome
classification of section 12, over a connection its caller supplies.
The digest `Hello` presents, the SHA-256 of the schema source bytes
(section 13), is the caller's to compute with td-primitives and hand
the client. The server decodes with the same module and compiles a
schema with the same parser and validator, planning from its validated
tree with `td-db-plan` (section 13), so the two sides cannot drift.

Strict request and response over the stream, one request outstanding
per connection. A frame is `length:u32 LE` (of what follows, 4 to
256 KiB), `kind:u8`, `flags:u8`, `zero:u16`, body, so a body is at
most 262,140 bytes. Fields are little endian. Kinds:

| Requests | Answers | Any request's answers |
| --- | --- | --- |
| 0x01 `Hello` | 0x40 `Ready` | 0x60 `Busy` |
| 0x02 `Begin` | 0x41 `Snapshot` | 0x61 `Deadline` |
| 0x03 `End` | 0x42 `Ended` | 0x62 `Denied` |
| 0x04 `Query` | 0x43 `Rows` | 0x63 `TooLarge` |
| 0x05 `Txn` | 0x44 `Done` | 0x64 `Corrupt` |
| 0x06 `Resolve` | 0x45 `Committed` | 0x65 `Fatal` |
| 0x07 `BlobBegin` | 0x46 `Aborted` | 0x66 `SchemaChanged` |
| 0x08 `BlobData` | 0x47 `Absent` | 0x67 `Barrier` |
| 0x09 `BlobEnd` | 0x48 `Forgotten` | |
| 0x0A `BlobRead` | 0x49 `Uploading` | |
| 0x0B `Wait` | 0x4A `Ticket` | |
| 0x0C `Now` | 0x4B `Bytes` | |
| 0x20 to 0x29: admin | 0x4C `Woken` | |
| | 0x4D `Time` | |
| | 0x50 `Status`, 0x51 `Stream` | |

The admin requests are `Stats`, `Checkpoint`, `Verify`, `Backup`,
`Follow`, `Prepare`, `Activate`, `SetBarrier`, `Grow` and `Export`, in
that order from 0x20. Their bodies, and those of `Status` and
`Stream`, are framed here and opaque: their contents belong to the
steps that build them (the `Stats` report, the `Verify`, `Backup`,
`Export` and `Follow` streams of section 17, `Prepare`'s source, which
exceeds a frame, and `Changes`).

A flag bit is defined only where named: `Query` bit 0, a continuation
follows; `Done` bit 0, partial; `Committed` bit 0, the result is
withheld; `Corrupt` bit 0, a blob is named. Bodies:

| Frame | Body |
| --- | --- |
| `Hello` | `protocol:u16` (5) `digest[32]` `name` |
| `Begin` | `max_age_ms:u32`, 1 to 300,000 |
| `Query` | `statement:u16` arguments [continuation] |
| `Txn` | `op_id[16] epoch[16] expires_ms:u64 deadline_ms:u32 n:u16` then `n` calls of `statement:u16` arguments |
| `Resolve` | `op_id[16] epoch[16] expires_ms:u64` |
| `BlobBegin` | `length:u64 sha256[32] timeout_ms:u32` |
| `BlobData` | 1 to 65,536 bytes |
| `BlobRead` | `handle[32] offset:u64 length:u32` |
| `Wait` | `n:u8` then `n` of `channel:u8 since:u64`, `timeout_ms:u32` |
| `Ready` | `store_id[16] store_epoch[16] schema_version:u64 commit_seq:u64` limits |
| `Snapshot` | `commit_seq:u64 now_ms:u64` |
| `Rows` | one or more rows |
| `Done` | `rows:u32 work:u64` [continuation] |
| `Committed` | `commit_seq:u64` result |
| `Aborted` | `reason:u8 call:u16 code:u16` |
| `Ticket` | `id[32]` |
| `Bytes` | the bytes read |
| `Woken` | `n:u8` then `n` of `counter:u64` |
| `Time` | `now_ms:u64` |
| `Busy`, `Denied`, `Fatal` | message |
| `Corrupt` | [`id[32] chunk:u64`] message |

`End`, `BlobEnd`, `Now`, `Ended`, `Absent`, `Forgotten`, `Uploading`,
`Deadline`, `TooLarge`, `SchemaChanged` and `Barrier` have none. A
`name` and a message are `len:u8` and that many bytes of UTF-8; a
`Hello` name, the client's own for `Stats`, at most 64. `Ready`'s
limits are `blob_max:u64` (at most 1 GiB), `snapshot_age_max_ms:u32`,
`statement_deadline_ms:u32`, `txn_deadline_max_ms:u32`,
`idle_ms:u32` and `txn_pages:u32`, the distinct pages a transaction's
program may read (section 12, the resend contract), half the server's
`cache-frames`: 1 to 2,097,152 on the wire, 512 to 2,097,152 as
served. A `Txn` carries 1 to 520 calls and a deadline of 1 to
10,000 ms from its receipt; a `Wait` 1 to 64 channels by declaration
index, ascending, and at most 30,000 ms; an upload at most 1 GiB and
3,600,000 ms; a read 1 to 262,140 bytes. A continuation is 1 to 9,052
bytes, a `Committed` result at most 16 KiB and empty when withheld,
`Done`'s rows at most 65,536. An abort's reasons are 0 `Constraint`
(its code the declared abort code, or 0), 1 `Budget`, 2 `Deadline`,
3 `Space`, 4 `Invalid`, 5 `Expired`, 6 `Abandoned`, 7 `Mismatch`,
8 `EpochChanged`, 9 `Footprint`, 10 `Handles`, 11 `ReadBudget`. Only the
first three, `Footprint` and `ReadBudget` name a call, only the first
a code. `SchemaChanged` is
a separate frame.

| Request | Answer |
| --- | --- |
| `Hello` | `Ready`, `SchemaChanged`, `Barrier` |
| `Begin` / `End` | `Snapshot` / `Ended` |
| `Query` | `Rows`* then `Done`, or `Aborted` |
| `Txn` | `Committed`, `Aborted`, `SchemaChanged` |
| `Resolve` | `Committed`, `Aborted`, `Absent`, `Forgotten` |
| `BlobBegin` | `Uploading`, `Aborted` |
| `BlobData`*, `BlobEnd` | `Ticket`, `Aborted` |
| `BlobRead` | `Bytes`, `Aborted` |
| `Wait` | `Woken` |
| `Now` | `Time` |
| admin | `Stream`* then `Status` |

`BlobData` frames take no answer. A server refusing an upload part way
reads its remaining data to `BlobEnd`, which the declared length
bounds, and answers that. A `Query` aborts `Constraint`, `Budget`,
`Invalid` (a continuation that is not this call's) or `Handles`
(section 11), call 0. Discard any rows already sent for this page.
`BlobBegin` aborts `Space`,
call 0, when the store lacks room and nothing held would free it or
the upload needs more than 64 extents (sections 6, 11), and no growth
gives the room in time ("Held for room" above); it may take 9 s to
answer. `BlobEnd` aborts
`Invalid` on a
length or digest other than declared; `BlobRead` on a handle or range
the snapshot does not hold. `Resolve` aborts `Abandoned` or `Mismatch`.
A `Hello` of another protocol is `Denied`.

Values are encoded by the declared parameter and result types, with no
self-description; the executor reads both forms in place. One value
of a type, not null, is the row encoding of section 13: `bool` one
byte, 0 or 1; `u8` to `u64` at their width; `i64` and `time` eight
bytes; `bytes(N)` its N bytes; `blob` its 32-byte id; `bytes(..N)` and
`text(N)` a `u16` length at most N and the bytes, text UTF-8 without
NUL. A row is a null bitmap, bit `i % 8` of byte `i / 8` for item `i`,
the bits past the last zero, then each non-null item; a `count` is a
bare `u32`. A call's arguments are the same over its parameters, an
array never null: its element count (`u16`, 1 to its bound), then its
elements, fixed-width ones packed and variable ones as one `u32` end
offset each (from the first element's byte, ascending) and then their
bytes. Every value of a call's arguments is checked once, when they
are decoded, and never again: the executor reads an array's element
`i` in time independent of the array's length, from its count, end
offsets and data, checking only that element's text as it reads it.
`td_db_types::Value` is the one borrowed value of both sides, and
the executor's arguments are `wire::Args`, a call's encoding checked
against its statement's parameters when decoded, read in place: the
server decodes a frame into what the executor runs and allocates
nothing per request. An executor refuses arguments decoded by another
statement's parameters. A `Txn`'s calls are a command a role may call,
a `Query`'s a query; a frame naming another is malformed.

A `Committed` answer to a `Txn` carries each call's return in order:
nothing, one row of its `return` items, or a let's rows after their
`u32` count; the client checks it whole against the commands it
called. `Done`'s `work` is the visits the page spent.

Decoding is strict and total: a frame short of a field or with bytes
after its last, a length out of range, an unknown kind, a nonzero
`zero`, an undefined flag, a field or count out of its range, a value
not of its declared type (null where none is admitted, a `bool` past
1, a null bit past the last value), text or bytes past their bound,
and text that is not UTF-8 are each a typed error, never a panic or an
allocation. Every frame has one encoding: one a decoder accepts
encodes back to its own bytes. A malformed frame closes the
connection; so does, at the client, an answer the request does not
take.

The client reaches the connection through a trait its caller
implements over the stream it dialed and checked:

```text
trait Transport {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError>;
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError>;
}
enum TransportError { Closed, TimedOut, Failed(i32) }
```

`write_all` answers `Ok` only once every byte is handed to the
connection, so its failure means the frame was not wholly sent and the
server never acts on it. The client holds one frame buffer of
262,148 bytes from the caller's `Budget`, taken when it is made, and
allocates nothing after. A page's rows reach the caller's sink a frame
at a time, each frame checked whole first; a page past 65,536 rows,
`Done` miscounting them, a `count` of more than one row, `Bytes` past
the length asked or `Woken` of another count is a protocol error. A
query's continuation is the caller's `Continuation`, 9,052 bytes,
carried back verbatim: it may outlive its connection. A refusal's
message is the client's until its next call. After a transport
failure or a protocol error the connection's state is unknown and the
client refuses every later call; the caller connects again.

A transaction's answer is an outcome, and the client classifies it.
A *resend* repeats an operation an earlier send left to resolve; its
answer is definite about that request only (section 12):

| Outcome | First send | Resend |
| --- | --- | --- |
| `Committed` | committed | committed |
| `Aborted` `Abandoned` | not applied | not applied |
| other `Aborted` | not applied | resolve |
| `Busy` | retry | resolve |
| `Denied`, `TooLarge`, `SchemaChanged` | not applied | resolve |
| any other refusal | resolve | resolve |
| not sent: does not encode | not applied | resolve |
| not sent: transport failed | retry | resolve |
| unknown | resolve | resolve |

*Unknown* is a send whose answer was lost, malformed or not a `Txn`'s,
or `Deadline`, `Corrupt` or `Fatal`: the program may have committed.
*Retry* sends the same request again, on a new connection if this one
failed: this send applied nothing and there was no earlier one. A
resend is never retried, since an earlier send may have committed;
only `Resolve` says. *Resolve* sends `Resolve` with the operation's id,
epoch and expiry, on a new connection if needed; a `Resolve` lost or
refused is sent again, and a fence it committed answers the next
`Abandoned`. An all-zero `op_id` has no receipt: its unknown outcome
is reconciled from the application's state.

`Ready`'s schema version is the catalog head's (section 15). A
`Query` outside `Begin` runs on its own snapshot. A continuation, a
token opaque to the client (section 13, "Execution"), is a `count`'s
running count (`u32`), then a position a place: a mode byte (restart
at a row, resume past a key, none, restart at a probe's end, resume
below a probe, an `exists` decided false or true), the lookup (`u32`),
the rows it yielded before (`u16`), the key's length (`u16`) and the
key, none for a verdict; at most eight; then a 16-byte tag; so at most
9,052 bytes. One whose tag does not hold for this call and schema
under the server's key is refused, so none outlives an activation.
The server draws its key from td-primitives' random source when it
starts and shares it across connections, so a token outlives its
connection but dies with the server process: after a restart a client
starts its query again. A page that returns the continuation it was
given fails `Budget` instead. Any request may be answered `Busy`,
`Deadline`, `Denied`, `TooLarge`, `Corrupt` or `Fatal`, and a `Query`
or `Txn` `SchemaChanged` once an activation committed after its
connection's `Hello`: the executor finds the catalog's head another
version's where it runs, on the snapshot or in the writer (section
15), and runs nothing. Statement deadline: default 5 s, ceiling 30 s;
transaction deadline at most 10 s including queueing. Both count from
the request's last byte read: a query's is judged at every 64th row it
yields and before each frame it sends while it runs, past it the page
ends `Deadline` (one yielding fewer rows ends at its plan's bounds, as
one yielding none does); a clock reading is a system call on some
clock sources, more than a row costs. A transaction's is the engine's,
so one still queued past it aborts `Deadline` unrun.

### Wake hints, clock, observation

A command's `notify` increments its channel's in-memory counter when
the transaction commits. `Wait` blocks for at most 30 s until a named
counter differs from `since`. Counters start at a random value per
server start, so a restart reads as a wake. They are hints: a waiter
must also poll on its own period.

The store clock is the server's: `now_ms` is the wall clock read by the
writer once per group, forced to be at least the previous group's and
the superblock's `now_ms`, and recorded in the log entry. Lease and
expiry columns compare against `now()`, so every client sees one
monotone clock regardless of its own. Deadlines and snapshot ages use
`Instant`. A wall clock that is behind the floor leaves `now_ms`
stationary until it catches up, and `Stats` reports the gap. `Now`
answers the store clock as a group would read it then: the wall clock,
at least the published `now_ms`, so never behind a `now()` a snapshot
can read or a commit already answered, and `Fatal` when the server
cannot read it; it is the client's base for a `Txn`'s `expires_ms`.

A wall clock that jumps ahead would stay in the store for good. With
`clock-jump-ms` the server compares it with the time that has passed on
the monotonic clock since it last read it, from before the store opens.
The monotonic clock is read before and after the wall clock, so a thread
that waited between the two is not taken for a jump, and one thread reads
them at a time.
Once it is ahead by more, the server reads it as going on from before
the jump and stops in order, with exit status 0, within a tick; its last
groups and checkpoint have the time from before the jump. A smaller
correction and a clock set back are followed. Whoever starts the server
again decides whether the clock can be used, so this is off by default:
on a machine that slept, the wall clock is ahead and right.

`Stats` returns, per tree: rows, pages, bytes; per blob store: count,
bytes, reserved; per slot: role, state, snapshot age, current
statement, work counters; and log, cache, checkpoint, scrub and clock
state. As built it is `name value` text lines: the schema version,
commit sequence, log use and capacity, clock gap, checkpoints, groups
and maintenance steps run, the migration's state and progress (below),
snapshots held, cache frames and dirty ones, uptime, the holds in force,
a revoked one not counted (`holds`, section 17) and the barrier, the
space and growth lines below, each role's connections, and per occupied
slot its role, requests and snapshot age; the per-tree and blob counts
are `verify`'s
report (section 17). With an archive, after the growth lines: its epoch
directory (one word, as its `DIR` is, so one token on its line),
`archive_start_lsn` (where its history starts), `archived_lsn`,
`archive_behind_bytes` (the durable log end less the archived LSN),
`archive_segments` written since start, and `archive_stalled` (its
last step failed).

A migration's progress is four lines after its state. `migration_rows`
is the rows its build steps have read since it began or this server took
it up, and `migration_rows_most` the rows there were then to read, or
the first if that is more, as rows written meanwhile are read too.
`migration_idle_ms` is the time since the server started or a migration
last began, committed a step or activated: a build that moves keeps it
low, however long it takes. `migration_short_bytes` is what the last
`Begin` lacked for room, 0 once one had it or nothing is prepared.
Its state is `none`, `prepared`, `refused` once a `Begin` or an activation
that builds nothing was, `begun`, `ready` or `failed`. Preparing again in
place of what was refused keeps `refused` until it begins: `none` or
`prepared` would say meanwhile that nothing was refused.

The space lines are bytes, in this order:

```text
size_bytes        the store's size
size_max_bytes    its largest: the larger of `max-size` and the size,
                  or the size under `max-size 0`
prefix_bytes      the superblocks and the log area, before the grid
used_bytes        grid blocks live in the newest state
pending_bytes     released, until a checkpoint, snapshot or hold ends
upload_bytes      reserved by uploads and tickets not yet linked
free_bytes        what an allocation could take now
reserve_bytes     the free bytes under which inserts are refused
usable_bytes      free less reserve, 0 at least
space_refusals    transactions aborted `Space` and uploads refused
                  `Space`, since start
grow_state        off, idle, filling, waiting or at-max
grow_target_bytes the growth's target, 0 when none
grow_filled_bytes appended past size_bytes, not yet published
grows             publishes that raised size_bytes since start
grow_failures     fills the filesystem refused since start
disk_free_bytes   what is left on the store's filesystem, 0 if unknown
```

The growth lines are the engine's state as the writer last published
it, between groups: `off` under `max-size 0`; `at-max` once the store
is less than `MIN_GROW` under its maximum; `waiting` after a refused
fill or at a start that found bytes past the store's size, its target
0 for the latter; `filling`; else `idle`. The state and target are
one word, so a reading pairs them. The writer publishes the bytes
filled, published or not, and `Stats` subtracts its own reading of
`size_bytes`, so a publish between the two cannot count bytes twice.
The writer counts `grows` when it sees a publish, at the end of the
pass that made it, and before it stores the state, so a reading of a
state stored after the publish has its count; `size_bytes` is read at
the request, and can show a publish that `grows` and the state do not
show yet.

`size = prefix + used + pending + upload + free`, exactly: the store's
blocks, as bytes, in one reading of the free set under its mutex, the
connection's thread taking it as an upload does. Every block is in one
state: before the grid and live; free, not busy; live and busy (the
free set's own pages among them); reserved and busy, not live; or
pending, busy and neither, which counts queued runs, both bulk
generations and runs an open group gave back. The reserve is the floor
an upload must leave (section 6): `need`, 17 blocks for the insert's
directory update and 17 for its own operation, and `R`. Free blocks
under the reserve always mean an ordinary insert is refused, `Space`
or `Busy("space awaits a checkpoint")`, wherever it stands in its
group. A one-put transaction with no receipt, first in its group, is
admitted exactly while they are at least the reserve: at
the boundary, free equal to the reserve, `usable_bytes` reads 0 and
that insert is still admitted. A later operation owes 17 more blocks
for each tree the group has changed, each a directory update at the
group's end, and finds the free blocks less what the group allocated
before it; so an insert later in a group, or one with a receipt (whose
receipt trees the transaction changes), can be refused while
`usable_bytes` still shows up to 17 blocks per tree the group changed,
plus that allocation. `space_refusals` is counted where each answer is
decided: the connection's for a transaction or a `BlobBegin` answered
`Aborted(Space)`, once however often it was tried while held, the
writer's for an admin's refused "no space". A `Busy` refusal, room a
checkpoint or a reader's end would return, is not counted.

## 17. Backup, shipping and export

**Physical backup**, online: `Backup` forces a checkpoint `C`, pins
it, and streams a header, a superblock for `C`, then every block the
checkpoint bitmap marks, in address order, as runs. Frames of at most
1 MiB each carry an H128 chained to the previous frame; a trailer
carries counts and the chain value. The writer keeps running; blocks
released after `C` are held until the stream ends or `backup_max`
(default one hour) passes. `restore` writes a new file of at least the
source size and a **new store epoch**, sets the barrier flag, and runs
`verify`. As built:

*The hold.* On the writer's thread, between groups, `Engine::hold`
checkpoints and takes a reader slot whose age limit is `backup-max-ms`,
not the store's snapshot limit, and which also records `C`'s checkpoint
sequence. At most 8 holds are kept at once; a ninth is refused
`Busy("holds")` (the server's two admin slots hold one each). A
checkpoint's reclaim takes the pins over every slot: the oldest
commit, which keeps every tree page and blob extent released after `C`
(they are released at a later commit), and every held checkpoint,
which keeps the free set's own pages in `C`'s image (they are released
at the sequence of the checkpoint that replaced them, and would
otherwise be reused two checkpoints on whatever snapshot is open). A
release of a free-set page carries the checkpoint `b` that wrote the
page, a page read at open counting as the opened checkpoint's. The
page is in the images of checkpoints `b` up to the one `X` that
replaced it, and of no other, so it is reclaimed once `X` is durable
and no live hold at `H` has `b <= H < X`. So each hold keeps only
pages of its own checkpoint, at most `need` of them (section 6),
however many checkpoints follow and whichever holds came and went
before: the queue holds at most `need` free-set pages a live hold.
Every block `C`'s bitmap marks thus keeps its bytes while the hold is
valid: copy on write never rewrites them, and the cache writes only
blocks allocated after `C`. Held blocks stay busy in the free set, so
they count in space use. A hold's cost is what the writer releases while
it lasts: every block a commit replaces after `C`, kept until the hold
ends, at most `backup-max-ms`, and a release queue entry for each run of
them, of the queue's 65,536. Neither may starve the writer: releases a
hold pins do not trigger checkpoints (section 6), and under space
pressure, free blocks under twice the reserve or the queue three
quarters full, or a write refused for either, the writer revokes the
hold and the next checkpoint reclaims what it kept; the backup or verify
then ends refused, `revoked: space` with the blocks free (section 6 says
what this costs a nearly full store). Past `backup-max-ms` the next
checkpoint revokes the hold, as it revokes an old snapshot, and reclaims
what it kept; the writer never waits on a reader.

*The stream* (`td_db::backup`), all integers little endian:

```text
frame      kind:u8 zero[3] len:u32 index:u64 body[len] link[16]
           link = H128(previous link || kind .. end of body); the
           first frame's previous link is 16 zero bytes; a frame is
           at most 1 MiB, head and link included
1 header   "TDDBBAK1" format:u32 (1) block:u32 (8192) store_id[16]
           store_epoch[16] sequence:u64 commit_seq:u64
2 super    C's superblock, 4,096 bytes encoded as copy 0
3 run      start:u64 blocks:u32 zero:u32, then the blocks, 1 to 127
4 trailer  frames:u64 runs:u64 blocks:u64 chain[16]
```

The frames are numbered from 0 in order: one header, one superblock,
then a run frame for each stretch of at most 127 grid blocks `C`'s
bitmap marks, ascending and disjoint, then the trailer, whose counts
are the frames before it, the run frames and their blocks, and whose
chain is the link of the frame before it. Nothing follows. The
superblocks and the log ring are not sent: the superblock frame carries
`C`, and a restored store's log starts empty at `C`'s position. The
link is unkeyed, like every checksum here (section 4): it finds a
damaged, dropped, repeated, reordered or truncated frame, not a forger.
The producer reads `C`'s bitmap a page at a time and each block from
the store file straight into the slot's scratch, at most a wire frame
(262,140 bytes) at a time, hashing as it goes; the connection sends a
piece only after it has seen the hold still valid after reading it, so
a piece read after the hold's revocation is never sent. The admin's
`Backup` answer is those pieces as `Stream` bodies, whose concatenation
is the stream, then `Status`. One backup, export or verify runs at a
time: a second is refused while the first holds the generation's audit
memory, which it releases, with its hold, before its `Status` (or its
refusal) is sent, so a request sent once that is read is never refused
for it. A generation's end or a stop fails the
stream; a reader that stops reading loses the connection at the write
limit, which drops the hold. Memory: three blocks, the free set's
root, an index page and a bitmap page, beside the slot's buffers.
`td-db-server backup --run DIR --out FILE` writes it to a new
0600 file, removed unless the stream ends in an ok `Status`;
`verify-backup --in FILE` reads it whole and checks every frame, the
order, the runs ascending, disjoint and within the grid, the superblock
against the header (store id, epoch, sequence, commit), and the
trailer: its length, its counts and chain, and its blocks equal to the
superblock's `blocks_used` less the prefix, so a stream that lost a run
and had its counts redone is refused too.

*Restore*, `td-db-server restore --in FILE --store NEW [--size N]`:
the file is made as `create` makes one (section 3: new, 0600, locked,
no-copy-on-write on btrfs while empty), extended with zeros to the
source's size, each block written at its address as the stream is read
and checked, then synced; only a whole stream gets `C`'s superblock,
under a new random store epoch with the barrier bit set, written to
both copies of its pair and synced with the directory. A refused stream
leaves no superblock, and the file is removed. A `--size` under the
source's, or past it by less than `MIN_GROW` or not in whole blocks,
which the growth after would refuse (section 3), is refused at the
superblock frame, before any block is written. The store is then
opened (recovery finds an empty ring and checkpoints; the file is the
restore's own), grown to `--size` when larger, and verified; any
finding removes it too.

**Log archive**: each durable log entry of one store epoch byte for
byte, in segments written once, with the blobs those entries link,
from which point-in-time recovery replays. It is on or off per store,
offline only:

```text
td-db-server archive-enable --store FILE --dir DIR
td-db-server archive-disable --store FILE
td-db-server verify-archive --dir EPOCHDIR
td-db-server prune-archive --dir EPOCHDIR --before BACKUP
td-db-server recover --backup FILE --archive DIR --store NEW
    [--to-commit N | --to-time MS] [--size N] [--max-size N]
```

Every directory these commands and the configuration's `archive` name
is a plain path: not empty nor the root, no NUL, and no empty, `.` or
`..` component past a leading `/`, so no trailing or doubled slash can
make a lookup follow a link the name ends in; no name is ever made in
the root. `DIR`, as the configuration's `archive` and `archive-enable`
name it, is held to one rule besides: absolute, at most 512 bytes,
and one word of the configuration (UTF-8, no whitespace, control
character or `#`, section 16), one check shared with the parser, so
whatever an enable takes a server can be configured with and `Stats`
prints as one token, and
every name under its epoch directories (the longest a blob's, 69
bytes) fits. `DIR` must be a private directory of the server's user
(no group or other bits, not a link), as each epoch directory is. One
check holds a directory to this before anything in it is read or
written, by the server and by every command naming one:
`archive-enable` (`DIR`, then the epoch directory), `verify-archive`
and `prune-archive` (the epoch directory), and `recover` (`DIR` then
its epoch directory, or the epoch directory itself).

`archive-enable` makes the store's epoch directory under `DIR`, takes
its lock before it looks in it, writes its header starting at the log's
end, then checkpoints the store with the archive flag and `archived_lsn`
there (section 3). A crash between leaves the directory with its header
alone, the one the next `archive-enable` would write, which it admits
and keeps, syncing the directory before the flag is set so the header's
rename is durable first. A header's temporary, `archive.tmp`, beside
it is a crash's and removed when it is a regular file of the server's
user; anything else under that name refuses the enable before it
changes anything. A `prune.lock` beside it is a prune's or a
recovery's and is kept when it is a regular file of the user's (its
bytes mean nothing to a lock); anything else under that name refuses
the enable. Any other header, one damaged or not a regular
file, a segment, a blob or anything else there is another history of the
epoch's and is refused: the operator moves the old archive away. The
engine's `set_archive` refuses to take up an archive a store has
already, which would move its place past what it has not copied, and
changes what the archiver reads only once its checkpoint is durable.
`archive-disable` checkpoints the flag clear and leaves the archive as
it is. A restore, a recovery and an import make stores without the flag.
A server's configuration names `DIR` exactly when its store has the
flag; either mismatch refuses the start, saying which command or line
puts it right. There is no best-effort archive: an archived store never
lets the archive fall behind its ring.

Files, in `DIR/STOREID-EPOCH` (each id 32 hex digits):

```text
archive          header, one sector: "TDDBARH1", format 1, store_id,
                 store_epoch, and the start: the LSN, commit, chain
                 and clock where the archive's history begins
seg-LSN          a segment, LSN its first entry's in 16 hex digits
blob-SHA256      a blob's bytes, whole
running          a server took the archive and has not drained it
seg.tmp          a segment being written
upload-SLOT.tmp  an upload's copy (section 11)
archive.tmp      a header being replaced
prune.lock       the history's lock: a prune's alone, a recovery's
                 shared; empty, made on demand
```

A segment is a header sector ("TDDBARC1", format 1, store_id,
store_epoch, and the place it begins: LSN, commit, chain and clock),
then at least one entry, each the log's bytes as the ring holds them,
then a seal sector ("TDDBARCS": the place it ends, its entry count and
its header's checksum). Each sector carries its own checksum and
every entry its own; the reader takes nothing after the seal.

Every file is written under a temporary name, synced, renamed to its
name (a blob's linked, section 11, so a whole copy is never replaced)
and the directory synced; a published segment never changes. The
archiver, one thread holding the directory's `flock`, copies what the
writer has made durable. The server holds the lock too, to its end:
past the archiver's drain or failure, until the connection slots are
dropped, since a slot a connection left as its generation ended may
hold an upload's unfinished copy, whose temporary is removed then. At
an orderly stop every connection's slot is closed, its upload's copy
removed and its snapshot, hold and upload dropped, before the archiver
drains: a connection's thread reads the generation's end before
whether the server runs, and a stop clears the latter first.
The archiver reads the entries past its end from the ring as recovery
reads them (either copy that verifies at that LSN in the store's
epoch, and nothing at or past the durable end it was given, nor an
entry that would end past it), each following the one
before in LSN, chain, commit and clock, writes them as `seg.tmp` until
they pass 16 MiB (so up to a largest entry past it), publishes it as
`seg-LSN`, and only then reports the archived LSN, which the next
checkpoint records. A directory sync that fails after the rename is
tried again by the next step, which then advances: the segment is not
written twice, nor its name met as another's. Under load it lets entries
gather 250 ms, a wait that a wakeup for anything but the log's end
passing does not cut short; idle, stopping, 4 MiB behind or a quarter
of the ring behind, it writes at once. A failed step is logged, `Stats` says
`archive_stalled 1`, and it is tried again each second; nothing else
waits on it but the ring. At an orderly stop it copies what the log
holds, removes `running` and a checkpoint records its place.

At start it takes the lock, refuses a header of another store or epoch,
and finds its end: the last segment's seal, or the header's start
without one. A seal ends its segment only where its first and last
sectors agree: it decodes only at a sector and over at least one entry,
and the segment's length less its two sectors is the LSNs between its
first place and its end, whole sectors, at least one per entry, the
end's commit at least the first's plus its entries and its clock not
behind the first's. The end must be at or past
the checkpoint's `archived_lsn` (else segments are missing), not past
the log's end, and where the ring holds the next entry that entry must
follow it in chain, commit and clock; at the log's end it must be the
log's own place, its clock not past the log's. Anything else refuses the
start and leaves the archive as it was. Only then, with the server's
second handle on the lock taken, so that nothing after can fail for it,
does it remove the temporaries a crash left (`seg.tmp`, `archive.tmp`,
`upload-N.tmp`: its own names, nothing else) and mark the archive
`running`, syncing the directory; a `running` there already, a server's
that did not drain, must be a regular file of the server's own, which
its drain removes, or the start is refused.

The invariants:

- The ring keeps what the archive has not copied: space in use counts
  it from the checkpoint's `archived_lsn`, a write that would overrun
  it is refused `Busy("log full")`, and once the archive moves a
  checkpoint frees the ring (sections 5, 6). The archive is never
  behind the ring and records no gap; there is no mode in which it may.
- An entry is in the archive, synced under its name, before the store
  records it copied; the archived LSN never passes the durable log,
  and is an entry's end: one off a sector is refused (`Invalid`) and
  moves nothing. While the flag stays set no checkpoint records it
  behind the one before (`Invalid`).
- A blob is in the archive, synced under its name, before the ticket
  that can link it is answered; an upload whose copy fails gets no
  ticket. So every blob an archived entry links is there, whatever
  happened to its extents since. The cost: an upload never linked
  keeps its `blob-` file, archive space, until a prune finds no kept
  segment linking it.
- A segment is whole or absent, written once; a crash leaves only
  temporaries, which the next start removes, and a `running` marker.
  Its name is taken only when a look finds it not there (any other
  failure to look refuses the step), and a step that fails before or
  at the rename removes its `seg.tmp`.
- The archive's history is one epoch's, continuous from its header's
  start: each segment begins where the one before it ends, the first
  at the start. A recovery needs a backup of that epoch at or after
  the start.

`verify-archive` reads the whole archive: the header, then each segment
from the start, its header, every entry, its seal, its store and epoch
the header's and its first place where the one before ends, and every
blob an entry links, its length, chunk hashes and SHA-256. A segment's
header is held to its store, epoch and name before its entries are
read (by every reader of segments): one of another archive is a
finding, as one that does not read whole is, its entries and links not
counted, though a finding against a blob it linked before it broke
is, and the next segment not held to its end. Whatever keeps a linked
blob from reading, its absence or any other error, is a finding
against that blob, and the segment linking it is still read whole and
the next checked to continue it. A segment wholly before the start (a
prune a crash stopped) is named and not read. Each finding is a line,
and any makes it fail; once a line cannot be written, from the header's
on, nothing more is read or hashed.

Each of these commands reports on standard output. One whose report
cannot be written exits 1, saying on standard error what it had done:
an enable or a disable done, a prune stopped once its new start was
written (as a crash there would, and a prune again finishes it), a
recovery published or, before that, nothing made: a recovery whose
growth note or whose verify's report, before it publishes, cannot be
written says "standard output failed: nothing is made".

`prune-archive` first holds the epoch directory to be private, as a
server does, takes its lock (so no server holds it) and refuses while
`running` is there (a failure to look, other than its absence, is an
I/O error), then takes the history's lock, `prune.lock`, alone
(so no recovery reads the archive; one that does refuses the prune,
which changes nothing): a server that stopped without draining may have
linked blobs in log it has not yet copied. It reads the backup's place,
which must be of the archive's store and epoch, at or after its start,
and held and continued by the archive, as recovery holds it: one check,
`PlaceCheck`, which both commands feed each segment's header and entry
as they read them. The place is the backup's log end (LSN, last commit,
chain value, clock). The archive's start, or the entry that ends there,
must be that place with a clock not past the backup's; the entry that
begins there, in the same segment or the next, must follow it in chain
and next commit with a clock not behind; and a segment that begins at
the place's LSN must begin with the place, the clock of the entry ending
there not past the backup's. This holds at the archive's start with or
without segments after it, and across a segment boundary. Before it
changes anything it reads every segment it keeps whole, from the one
that begins at the place or holds it to the last: each the archive's,
each beginning where the one before ends (the first kept, if the
archive's first, at its start), every blob they link gathered: at most
1,048,576 distinct ids, a repeat of one already held never refused nor
counted, the list sorted only when it fills. First, one walk from the
header's start to the segment that begins at or holds the place reads
each only at its header and seal (`segment_ends`): each the archive's,
each continuing the one before, the last reaching the place. Any break
in it, the place's own segment missing or one before it, is named as
before the backup, and no segment it does not keep is read for links. A
segment missing or damaged anywhere, before the backup's place or after
it, refuses the prune with the archive as it was, so a prune never moves
the start over a gap for `verify-archive` to pass. Then it writes the
header's new start, the place where the first kept segment begins (or
the archive's end when the place is), then removes the segments wholly
before it and the blobs no kept segment links, then syncs the directory.
A crash after the header leaves segments before the start, which verify
and recovery skip and the next prune removes.

**Point-in-time recovery**: `recover` reads the backup whole, finds
the archive (the epoch directory, or the one under `DIR`, a failure
to look for a header in `DIR` other than its absence an I/O error),
takes the history's lock, `prune.lock`, shared and holds it to its
end. Only a prune removes from an archive, and it takes that lock
alone; a server
only adds, each segment whole once named, and holds the directory's
lock, not this one. So recoveries run beside each other and beside a
server of the epoch, but not beside a prune: one refuses the recovery,
which makes nothing. The lock is a regular file of the user's, opened
as it is when there, so an archive on read-only media that holds one
is read, and made only when missing (0600, `O_EXCL`); it is never
truncated or renamed, so every holder locks one inode. Anything else
under its name, a symlink among them, is refused as not a file of the
user's; a failure to look at or open it is said as an I/O error.
The recovery reads the header once and lists the segments once, the
server's temporaries not among them: every pass, the first and those
that grow the cache, reads no segment past that listing. A commit past
its end is refused; a time or the end replays to it, and the report
names that end ("the archive as listed ends at LSN L, commit C"), past
which a server beside it may have gone on: the last listed segment's
seal, read only when its header is the archive's and its name's, else
the report says the end was not read as the archive's. It refuses an
archive of another store or epoch and a backup before its start, then
makes the new store as an import does (`NEW.importing`, published when
whole): the backup restored under a new epoch with the barrier set and
the archive flag clear, grown to `--size`, then the archive's entries
after the backup's place replayed offline, in the spirit of recovery's
replay, to the commit, the time or the end: through
`Engine::replay_archived`, each entry checked to follow the store's log
end (LSN, chain, next commit, clock), its blobs uploaded from their
`blob-` files without a sync and linked in the new store's own
extents, the chunk hashes the entry's. No sync and nothing is written
to the new store's log until a checkpoint, which the replay takes when
the writer would, and on `Space` or `Busy`, once. The recovery's engine
is opened for the store's own size. An entry then still refused
`Space`, including a blob requiring too many runs, ends the
pass. The store then grows by the largest of an eighth of its size,
`MIN_GROW`, and the blocks the entry's blobs take with `MIN_GROW`
(which pays for the free set at the new size), so one growth holds
the entry's blobs unless `--max-size` caps it or its rows need more
than `MIN_GROW` leaves, when the entry is refused and grows again by
its blobs (a store kept larger than it needed, never too small); the
engine is opened again, as it is for a larger
cache, for twice the store's size or that target when larger, the
target at most that maximum, both within `--max-size`. Each growth is
one line of the report ("an entry past the store's room: growing it
from A to B bytes, at most M"), and the entry is applied again, as
often as it takes. `--max-size` is whole blocks, by default and at
most the ceiling; as with the server's `max-size`, one at or under the
backup's size, 0 among them, means the store never grows, and a
`--size` past it is refused. When even `MIN_GROW` would pass it the
recovery refuses, naming it, and leaves nothing. A remaining `Busy`
refuses, naming its reason. Each pass states the count the last one
published (section 3). So a backup from before a growth replays
through the archive past its old size: the log names no block the new
store must honour (section 5), and the new store's size is its own, as
its layout is. Memory follows the store: the first pass's floor is a
store fixed at that size's, so a primary under `max-size 0` recovers
without growing, and nothing is admitted for a size the recovery may
never reach.
The backup's place, the store's log end and its clock, is checked by
the prune's `PlaceCheck`, each segment's header and entry given to it
before any entry is applied or a target can stop the replay, and no
entry given once the place is found not held. So a backup of another
history, at an LSN where a segment of the archive's begins, is refused
even to its own commit, which no entry need be applied to reach, and a
backup at the archive's start is held to the start's clock whether
segments follow it or not.
Replay is unguarded (section 12) but keeps the checkpoint's room as a
live write does: before a replayed group ends, the free blocks and the
release queue's room must each cover what a checkpoint needs
(`Engine::keep_room`, the guard's own check). A group that would leave
less, as releases pile up across many of the primary's checkpoints
with none of the replay's own between, is undone whole and refused
`Space` or `Busy`, so the checkpoint the replay then takes runs and
the entry replays after it. It starts with the default cache and,
on `Busy("cache")` or a full shard of its table (`Busy("cache
table")`, the table being sized from the frames), checkpoints and goes
on in one twice the size, up
to the default plus a group's 65,536 allocations, which any group fits:
so a recovery works whatever cache the primary had. A commit target
must end its group; `--to-time` takes the entries whose clock is at or
before it. It reads from the segment that begins at or holds the
backup's place: those before it may be gone, and the first it reads is
held to the archive's start only when it is the segment there or the
place is before every segment. Each segment it reads is read whole,
seal included, and must be the archive's and continue the one before,
which its header is held to before any of its entries replays, so a
segment missing is said as one; a segment missing,
damaged, of another store or epoch, a blob missing or not its link's,
or an archive that ends before the commit asked for refuses, leaving
nothing. The store is synced, verified and published.

**Follower**: not built. `Follow` is answered `Denied`. A future
replica will read the archive's immutable segments, as recovery does;
nothing in the archive anticipates a stream.

**State digest**: SHA-256 over the logical state: the schema version and
digest; for each table in name order, its name and its live columns'
names and types, then its rows in primary key order as typed values of
the live columns (an older row format reads its defaults, and a dropped
column still stored is not live, so neither counts); then each blob of
the blobs tree, by id, length and stored reference count. `verify` holds
each count to the live columns naming the blob, and finds a blob none
names, so on a verified store these are exactly the referenced blobs
and their live references. A row that does not decode as its table
declares fails the digest rather than being left out of it. It
excludes what a correct copy may hold differently: physical roots, page
addresses and counts in the directory, index trees (derived from rows;
`verify` checks them against the rows), trigram document numbers, blob
manifests and extents (`verify` checks blob chunks), receipts, the
ledger and the store id and epoch. Primary, follower and restored backup
agree on it at the same commit sequence. An export carries its
snapshot's digest, and an import into the same schema version must
reproduce it once loaded; import into a later version is checked by
`verify` and the constraints alone. The **receipt digest**, the same
over the receipts and expiry trees in key order, horizon included, must
agree among primary, follower and restored backup, which keep receipts.
Physical structure is `verify`'s, per store.

The canonical encoding, as built (`td_db::digest`, the tables' part in
the server's executor): integers big endian. The state digest is
SHA-256 over `"td-db state 1\n"`, `version:u64`, the schema digest
`[32]`; then for each table in bytewise name order `01`, its name as
`len:u16` and bytes, `columns:u16`, and per column in declaration order
its name likewise, `type:u8 bound:u16 nullable:u8` (types 1 `bool`, 2
`u8`, 3 `u16`, 4 `u32`, 5 `u64`, 6 `i64`, 7 `time`, 8 `bytes(N)`, 9
`bytes(..N)`, 10 `text(N)`, 11 `blob`; the bound is `N`, else 0); then
each row in primary key order as `01` and each column's value, the
rows ended by `00`; the tables ended by `00`. A value is `00` for null,
else `01` then: a `bool` one byte; an unsigned integer at its type's
width; `i64` and `time` eight bytes, two's complement; `bytes(N)` and a
blob id as they are; `bytes(..N)` and `text` as `len:u32` and the
bytes. Then each blob of the blobs tree in id order as `01`,
`id[32] length:u64 refs:u64`, ended by `00`; `verify` holds `refs` to
the rows naming it, so a verified store's are the live references. A
store without a schema digests as version 0, a zero digest, no tables
and no blobs. Every stored column is live in this format: no migration
drops a column online (section 15). The receipt digest is SHA-256 over
`"td-db receipts 1\n"` and, for the receipts tree then the expiry tree,
`tree:u32` and each row in key order as `01 klen:u16 key vlen:u32
value`, ended by `00`; the horizon is the receipts tree's row under the
zero key. Both are computed from a snapshot a bounded cursor step at a
time, with a key and a row buffer and the hash state: a big store is
digested in time linear in its rows, its memory fixed. Online they run
on the verify's hold, which the writer does not wait on.

**Logical export**: a canonical stream from one snapshot: header
(format, store id, epoch, commit sequence, `now_ms`, schema version and
source, ledger, state digest); per table in name order, its live
columns' names and types, then rows in key order as typed values of
those columns; blobs referenced by live columns, by id; trailer with
counts and the SHA-256 of all that precedes. The same state yields the
same bytes. `import` loads into an empty store whose schema is the
exported version or a later one, matching columns by name, through the
ordinary insert path so every index and constraint is rebuilt and
checked; the new store has a new epoch and the export's `now_ms` as its
clock floor (section 16). Receipts are not exported; the new epoch makes
every earlier operation resolve as `Forgotten` (section 12). As built
(`td_db::export` the framing, its encoder and its reader, the server's
executor the tables' part, `td_db_server::logical` the commands):

*The export stream*, integers little endian but in the bodies the
state digest hashes, which are its own bytes, big endian:

```text
frame      kind:u8 zero[3] len:u32 index:u64 body[len] link[16]
           link = H128(previous link || kind .. end of body); the
           first frame's previous link is 16 zero bytes; a body is
           at most 256 KiB
1 header   "TDDBEXP1" format:u32 (1) store_id[16] store_epoch[16]
           commit_seq:u64 now_ms:i64 version:u64 digest[32]
           state[32] source_len:u32 ledger_rows:u32
2 source   a piece of the schema source, 1 byte to 256 KiB
3 ledger   a ledger row: its key, version:u64 big endian, its value
4 table    01 name columns:u16, each live column's name and
           type:u8 bound:u16 nullable:u8; a name len:u16 and bytes
11 formats format:u16, then since:u16 a column of the table frame
           before it, big endian: the table's row format and the
           format each column was added in
5 rows     one or more whole rows, each 01 and a value a column
6 end      00
7 blob     01 id[32] length:u64 refs:u64
8 data     a piece of the blob before it
9 index    entries id[32] offset:u64
10 trailer frames:u64 tables:u64 rows:u64 blobs:u64
           blob_bytes:u64 index_at:u64 sha256[32]
```

The frames are numbered from 0 in this order: the header; the source
in pieces, `source_len` bytes whose SHA-256 is the header's `digest`
(none, `version` 0 and a zero digest for a store without a schema);
the `ledger_rows` rows of the ledger, keys ascending; for each table
in bytewise name order its table frame, its formats frame, its rows in
primary key order, each rows frame filled until the next row would
pass 256 KiB, and an end; an end; each blob of the blobs tree in id
order, its blob frame then its data, 256 KiB a frame but the last,
none for an empty blob; an end; the index, each blob's id and the
offset of its blob frame from the stream's start, 4,096 entries a
frame but the last, none without blobs; the trailer. The trailer's
counts are the frames before it, the tables, rows, blobs and blob
bytes, and the offset where the index begins (the trailer's own
without blobs); its SHA-256 is of every byte before its frame. Nothing
follows. The table, rows, end and blob bodies are the state digest's
own bytes in its order, so the state digest is SHA-256 over its tag,
`version`, `digest` and those bodies, which a reader recomputes
without the schema. The writer digests the snapshot first, for the
header, then writes it, digesting what it writes, and refuses the
export if the two differ; a row that does not decode refuses it as it
refuses the digest. The writer's side of these rules is one encoder,
`td_db::export::Encoder`: fed the header, the source, the ledger rows,
each table's frame and formats, its canonical rows in key order, and
each blob's head and bytes in id order, it writes the frames in their
order, packs the rows, splits the data and places the index from the
blobs' lengths. Being the only writer, it refuses whatever the reader
would, before writing it: a header whose source is not the one given
or whose schema is not one, ledger rows other than the header's count
or out of order, a table or formats frame that does not decode,
tables out of name order, a row that does not decode as its columns,
blobs out of id order, named by no row or whose bytes are not their
id's in the canonical split; then, before the blobs' end frame, blob
references other than the rows' and a state digest other than the
header's (a refusal of its own, `STATE_MISMATCH`, so a caller tells
its two passes' disagreement from a sink's failure), and before the
trailer an index other than the blobs', each blob's length placing the
next one's frame and the last one's the blobs' end frame. The cost is
the reader's: each row decoded and each blob hashed once more. The
server's executor feeds it from a snapshot; a converter from another
store feeds it from
that store, so that no second writer of the format exists. A ledger
row's value is `td_db_server::catalog::LedgerRow::encode`'s, the bytes
the ledger stores. Two exports of one commit are the same bytes; of two
commits with one state, their headers differ in `commit_seq` and
`now_ms`, and so every link and the SHA-256. The link is unkeyed
(section 4): it finds damage, not a forger. Memory: an executor, a
frame, a canonical row (the key's bound, a row value's and five bytes
a column), and the hash states.

*Export*: the admin's `Export` has the writer hold a checkpoint as for
`Backup`, and the connection's thread reads the hold twice, the digest
and then the stream, gathering the stream a wire frame at a time in
the slot's scratch and sending a piece only after it has seen the hold
still valid; then `Status` `commit_seq frames bytes state sha256`. The
digest asks, a thousand rows, blob heads or ledger rows at a time,
whether the hold is still valid and the server running, as the stream
does before each blob's piece and each blob's index entry, and ends
refused when not; while nothing is sent, an empty `Stream` frame every
10 seconds tells the reader it goes on, so that the command line's
read timeout bounds a silence, not the export. While the checkpoint
thread writes the pages first (section 6, "Written first"), and while the
writer checkpoints for the hold, its slot locked, the connection's thread
holds the connection's stream out of the slot, taken before that
(given back if the queue refuses the request), and is its
only writer until the answer is posted: its keepalives need no lock
the writer holds and never interleave with the answer, and one that
fails, whole or after a part, shuts the stream down and closes the
connection with no further frame.
`td-db-server export --run DIR --out FILE` writes it to a new 0600
file, removed unless the stream ends in an ok `Status`, synced with
its directory. `export --store FILE --out FILE` exports a store no
process serves as the offline verify reads it: through a read-only
descriptor holding the lock, from the durable checkpoint by a
read-only view, writing nothing to the store, unless its log has
entries to replay, which it says, then opening the store as every open
does. Its `--out` is removed on any refusal after it is made, a
recovery's included. `verify-export --in FILE` reads an export whole,
a frame's buffer at a time, and checks every frame's link and number,
the order and shape of every frame, the source's length, at most 1 MiB
(section 18), its pieces each a whole body but the last, and SHA-256
against the header, the ledger's keys ascending, the table names
ascending, each table frame (names of 1 to 64 bytes, unique within it,
types within their limits), each formats frame (a format a column,
none past the table's, ascending), each row decoding by its table
frame's columns, the rows packed as the writer packs them (a rows
frame but a table's first only where its first row would not fit the
one before), the blob ids ascending and each blob's data, in the
canonical split, hashing to its id, each blob's `refs` at least 1 and,
summed over the blobs, the references the rows' blob values make
(compared as sums of a 128-bit term per id, odd, from its SHA-256),
the index naming exactly the blobs' frames, at most 4,096 entries in
any frame, the trailer's length, counts and SHA-256, the recomputed
state digest against the header's, and nothing after the trailer; a
store without a schema has no ledger rows and no tables. Then the
schema, which `td_db` cannot read: its source validates, of the
header's version, every ledger row decodes and the last is that
version's and source's, its program digest that of the source's own
migration commands (zeros for none), so that no stream claims a
program ran that its source does not declare, and the table frames are
exactly the ones its live tables and columns, names and types, make.
Rows' key order needs the schema; an import refuses a repeated key at
its primary key probe and needs no order.

*External immutable objects.* An application may include the following
ordinary table in its schema and keep a directory of immutable files
named by the lowercase hexadecimal SHA-256 of their contents.

```text
table external_objects {
    digest bytes(32),
    size u64,
    primary key (digest),
}
```

The application durably installs a file before committing its row and
records application references in the same transaction as registration.
It owns retention and must keep every file the exported rows name
until copying finishes. The server takes no object directory at serve
time. The engine, physical backups, archive and point-in-time recovery
handle the rows only. There is no file pin or automatic reclamation.

`td-db-server copy-objects --in EXPORT --dir SOURCE --out NEW` uses the
completed logical export as its inventory. The input must be a real
regular file. Check it as for verify-export before opening any objects,
then reread the same descriptor and require an identical summary. Require
exactly the live columns above in order, nonnullable, and strictly
increasing digests. Open only real regular files under the operator's
stable directory, verify size, EOF and digest while streaming into
new private files, and sync each copy. Extra files are ignored.
Memory fits the export verification budget with a 64 KiB copy buffer
reusing the budget after schema verification. Work is linear in the
export and named bytes.

The destination's parent follows the import directory rule below.
Sync the complete staged directory before calling the safe
`td_fs::rename_entry` wrapper with one opened parent for both names
(`unsafe/td-editor.md`). Sync that parent after the no-replace rename
before success. Before publication a
failure leaves NEW absent or unchanged. A crash may leave disposable
`.objects-*` staging. On a failure after publication, inspect NEW
before retrying. `verify-objects --in EXPORT --dir DIR` applies the same
checks without writing. Neither command authenticates the export or
checks application references outside the inventory.

*Import*, `td-db-server import --in FILE --store NEW [--schema FILE]
[--drop LIST] [--size N] [--log N]`, in order:

1. The export is read whole and checked as `verify-export` checks it,
   keeping its schema source and its tables' formats. A refused stream
   makes nothing.
2. The target schema is `--schema`'s source or the export's own, and
   everything that can refuse it is checked before anything is made, in
   the caller's budget (a source refused as `create`'s is, section 16):
   it must validate, name the export's store and be
   of its version or a later one; of its version it must be its source
   byte for byte. It is planned. Each of the export's tables is mapped
   onto it as step 4 says, each `--drop` must name something, and it is
   prepared as a first version (`Prepared::imported`). Its migration
   commands are taken only when they are the export's version's own
   program, which ran where it was exported: their digest must be the
   export's last ledger row's program digest, else the import is
   refused, saying to import at the export's version and migrate online
   (`Prepare`, `Begin`, `Activate`). Taken, they are never run, built or
   queued; the ledger records the version activated with their digest,
   as the migration that ran them did, and never a program that did not
   run. `create` still refuses a first version that declares one
   (section 15). Its tables keep the export's row formats where the
   target can read them: a column takes the format the export's was
   added in, one the export lacks the format after the export's table's,
   and a table takes format 0, every column in every row, unless every
   format so made is a codec a row can be read by: the columns' formats
   never decreasing in declaration order (the check `Catalog::bind`
   makes, shared, so that a format 0 after a later one falls back to
   format 0 rather than refusing), no key column past format 0, and each
   column past format 0 one an older row reads as its default or null.
3. `NEW` spelled as a directory (a trailing `/`, or a last component `.`
   or `..`) is refused: its file name alone would name another file.
   `NEW`'s directory is resolved to its canonical absolute path
   (`canonicalize`: the current directory for a relative `NEW`, every
   symbolic link followed), and that directory must be the importing
   user's alone: owned by it or root and writable by neither group nor
   others, each directory above it on the resolved path owned by it or
   root and writable by neither unless sticky, as `td_fs` checks a
   private socket's. Every name below is under the resolved directory,
   never spelled through a link or the current directory again. With
   every directory on that path private or sticky, only the importing
   user's or root's processes can rename an entry in it, or the path's
   own directories. A directory spelled in `PATH_MAX` (4,096) bytes or
   more is refused before it is resolved. The resolution is the one
   allocation outside the import's budget: the standard library copies
   the spelled path (under `PATH_MAX`) into a C string, and copies the
   resolved one out of `realpath`, which for a relative path below a
   deep current directory can exceed `PATH_MAX` (glibc grows its
   buffer); a resolved path past it is then refused by the first stat
   of its directories (`ENAMETOOLONG`).
   Both are freed before anything is made. Neither input,
   `--in` or `--schema`'s file (by device and inode), may be at either
   name below; both are checked before anything is touched. An import
   removes only files it made itself, each checked by identity first,
   with one exception below. `NEW` must not exist: when it does and a
   `NEW.importing` is there, the import makes the lock as below; under
   it, a `NEW.importing` that is the same file as `NEW`, left by a crash
   between the link and its removal, is removed and said, which loses
   nothing, any other file there is named and left as found, and the
   import is refused; with `NEW` existing, a file at the lock's name is
   probed as below, and held locked, it is a publisher's between its two
   removals and the import is refused as running; else it is named in
   the refusal; it is never removed unless this import made it. The
   import makes `NEW.importing.lock` itself (new, 0600, `O_EXCL`),
   `flock`s it (one it cannot lock is removed, a failure of that removal
   said) and holds it throughout. A file already at its name is never
   taken or removed: if a process holds it locked, an import is running
   and this one is refused; otherwise it is a leftover of an earlier
   import, one an import made a moment ago and has not yet locked, or
   not an import's at all, named with `NEW.importing`, both left as
   found, and the import is refused, saying to remove them if no import
   is running. Under the lock alone is `NEW.importing` made, published
   or removed, and each removal or link first checks that the name still
   names the file (device and inode) the import made. A `NEW.importing`
   already there is named and left as found and refuses the import the
   same way. The store is made at `NEW.importing` as `create` makes one
   (new, 0600, locked, no-copy-on-write on btrfs), with the export's
   store id, a new random store epoch and the export's `now_ms` as its
   clock's floor, and checkpointed at once with the barrier bit set; the
   target is activated as its first version. The lock's file is removed
   while held as a refused import ends, a failure said; once linked,
   only by the publication, before the directory's sync (step 6).
4. The export is read a second time, every frame checked again and the
   whole held to the first read's summary. Each table frame's columns
   map onto the target table's by name. A column both have must have
   one type code in both; its bound and nullability may differ, each
   value held to the target's column. A table the target lacks, or a
   column its table lacks, is refused unless `--drop` names it,
   `TABLE` or `TABLE.COLUMN` in a comma-separated list of at most 64;
   a dropped table's rows are counted, not loaded. A `--drop` naming a
   table or column the target has, or nothing the export holds, is
   refused: a drop is said, never inferred from absence. A target
   column the export lacks takes its default, else null when nullable,
   as an instant migration's added column (section 15); else the
   import is refused, naming it.
5. Each row is encoded in its target table's codec, in the oldest of the
   table's row formats that holds it (one past which every column holds
   its default, as a row of that format reads it), so that an import
   into the export's version stores no row longer than its source did,
   and gathered into a batch, at most 256 rows and 1 MiB, which runs as
   the admin's transaction with no receipt through the insert path: its
   primary key probed, each check evaluated, the row put, each index
   entry put with its unique probe, its trigram documents and blob
   references made. Each blob a batch's rows name is found by the
   index's binary search and uploaded from the export as a client's
   upload is, its SHA-256 checked at its end; a batch holds at most 24
   uploads and 1,024 blob references. A blob rows of two batches name is
   uploaded for each, the store keeping one and giving back the other's
   extents. Into a table with a trigram index on a blob column, each
   blob's trigram set is extracted from the bytes as they are uploaded,
   by the code a connection extracts an upload's with (section 14), in
   one of 24 buffers of 352 KiB the import's budget holds, one for each
   upload a batch holds, and goes with its upload to the insert path. A
   set is a function of the blob's bytes alone, so an import gives each
   row the set a client's upload of the same bytes gives, however the
   export's frames or the batches split the bytes: past 65,536 distinct
   trigrams the row is `overflow`, as a client's would be, and below it
   a search finds the row by its trigrams. Rows take their document
   numbers in the export's row order, a batch run again having applied
   nothing, so two imports of one export number its rows alike; the
   numbers, as every index tree, are outside the state digest. A batch
   past a transaction's bounds, or past the whole log ring, runs again
   halved. At one row or one merge unit, only `ReadBudget` warrants
   resending the same program to warm the cache. The loader keeps
   its uploads for up to ceil(`txn_pages` / 256) sends in all
   (section 12). Exhaustion reports the storage read budget.
   A fixed bound ends the import.
   `Busy` for trigram pending rows merges them first, and
   trigram indexes are merged before each batch while they need it and
   at the end; `Busy` for space or for a full log checkpoints; `Space`
   refuses the import, a larger `--size` the remedy. A row the target
   refuses refuses the import, naming its table, its place among the
   export's rows of that table from 1, its key, and why: its primary key
   repeated, which check (its place in its table, from 1), a unique
   index, or the column whose value it cannot hold (its key unsaid only
   when the value is the key's).
6. Foreign keys are not checked a row at a time: tables load in name
   order, a table may name itself or one after it, and references may
   cycle. Once every row is in, the store is checkpointed and verified
   whole as the offline verify does, which checks every foreign key,
   index entry, check and blob reference; any finding refuses the
   import. Into the export's own version the state digest must also be
   the header's. Only then is the file linked as `NEW`, without
   replacing anything. Once linked, every outcome syncs the directory
   and says a link was made. `NEW` is checked to be the file the import
   made; if it names another, that is said loudly, left as found, and
   the import refused as linked. Else `NEW.importing` and then the lock
   are removed, each while it names the import's own file, and the
   directory synced, which covers both removals; any of these steps'
   failure refuses saying the store is published and naming the step.
   From the link on, the publication alone owns `NEW.importing` and the
   lock: what it left, the import's own cleanup leaves too, so that what
   it said stays true and every removal is one the sync covers; when
   `NEW` names another file, both are left with it and said. The barrier
   stays set.

The link is by name, not by descriptor (td-db adds no system call for
it): what it trusts is the resolved directory, which step 3 holds to
this user alone, so that only this user's or root's processes could
swap a file in between the check and the link, and the check after it
says so. A refusal at any step after the first and before the link
removes what the import made, `NEW.importing` and its lock. A process
killed before the link leaves `NEW.importing` and the lock, never
`NEW`: no server is pointed at it, its barrier is set, and the next
import of `NEW` names both and is refused, leaving them for their
human to remove. Killed after the link, it leaves `NEW`, whole and
verified, with `NEW.importing` naming the same file and the lock; the
next import of `NEW` is refused naming the lock, and once it is
removed, removes `NEW.importing` as above. Killed after
`NEW.importing`'s removal and before the lock's, it leaves `NEW` and
the lock; the next import of `NEW` is refused as existing, naming the
lock, which it leaves. A power loss after the link and before the
directory's sync differs: `NEW` may be absent, and `NEW.importing` and
the lock may survive, which the next import names as above. Receipts
and the ledger are not replayed: the new store's ledger is its own
first activation's, and the old epoch's operations resolve
`Forgotten`. Memory: two schemas with their plans and the first
version's catalog, an executor, a batch and two frames.

`verify` exists for each artifact: store (pointer chain, free set by
reachability, index entries against rows, foreign keys, blob chunks and
reference counts), backup stream, the log archive (above), export.

The store's, as built, runs on a hold of a checkpoint (above):
`verify --run DIR` as the admin's `Verify` on the serving store's
hold, the writer going on; and `restore` on what it wrote, after the
recovery its open makes. `td-db-server verify --store FILE`, on a store
no process serves, writes nothing first. It opens the file read-only
and takes on that descriptor the exclusive lock every open takes
(flock(2) needs no write access on a local file system, and a
server's lock excludes it), so a store on read-only media verifies too
unless its log needs replay. Where flock is emulated with byte-range
locks, as on NFS, the lock needs write access and this verify fails at
it.
It selects the durable superblock without repairing anything, then,
before reading anything through the schema:

- the superblock copies (`verify::superblock_copies`): each copy of
  the current pair that is not the checkpoint, and each of the other
  pair that is neither the checkpoint before it nor, where no
  checkpoint has used that pair yet, blank, is a finding: redundancy
  lost, which a script must see. A crash between a checkpoint's two
  copy writes leaves this too (the twin still the checkpoint two
  before, the pairs alternating), an
  ordinary state the next open repairs; verify reports it, and an
  open, then verify again, is the remedy;
- the physical pass (below) over the durable checkpoint;
- the log past it (`verify::log`), judged by recovery's own pass one
  (`engine::scan_log`) reading only: entries that verify and chain,
  each payload validated, and the probe for a damaged entry before the
  tail. A log an open would refuse, an unreadable copy beside an empty
  one, an entry out of sequence, a valid entry after a damaged one, is
  a finding; a torn last entry, which recovery drops, is said and is
  not. Only recovery's check that the extents an entry links are free
  needs the free set loaded and is left to the open.

Any finding ends it there. Clean, with nothing to replay, the schema
pass and the digests run on a read-only view of that checkpoint
(`Db::view`), and the file is left byte for byte as it was. Clean with
entries to replay, it says so and that the schema pass needs recovery,
closes the read-only descriptor, opens the store as every open does,
which needs write access, recovers and checkpoints, and verifies the
recovered checkpoint whole. It reports each finding as a text line,
then the sums, `commit`, `state`, `receipts` and `findings`; a finding
fails it. Two passes:

- Physical (`td_db::verify`), over the store file, trusting nothing:
  every page reached from the superblock verifies against the pointer
  naming it, decodes, checks whole, is of its tree, kind and level, and
  lies in the grid; keys ascend across each tree and lie within their
  parents' separators; each overflow page a leaf names verifies against
  its pointer, is of its tree and holds the bytes its value's length
  gives it, and a value in overflow pages in the directory, blobs or
  receipt trees, whose rows the engine keeps inline, is a finding of
  its leaf; each directory entry's rows, pages, bytes and overflow
  pages are its tree's; every block is reached at most once; each blob manifest
  decodes with all its parts, its extents cover its length within the
  grid, each chunk's bytes hash to its manifest's H128, and it has a
  reference; each receipt has its parts and its expiry entry and each
  expiry entry its receipt with that expiry; the free set's pages
  verify, and the bitmap marks exactly the blocks reached (superblocks
  and log, tree pages, blob extents, the free set's own pages) and
  counts the superblock's `blocks_used`. Memory from the caller's
  budget: a reachability bitmap of a bit a block (16 MiB at the
  largest store), a block a tree level, the directory's entries and a
  few blocks. A damaged page is a finding and its subtree is skipped.
  Before every page, blob chunk, receipt lookup and bitmap page it
  reads it asks whether to go on, so a stop, or online the hold's end,
  ends it within one page, or one 64 KiB blob chunk. The receipt
  cross-check looks each receipt's expiry entry, and each expiry
  entry's receipt, up root to leaf: a lookup a pair, each
  interruptible, kept over a merge of the two trees because their keys
  order differently (role and operation against expiry).
- Schema (the server's executor): each table's rows decode through
  the active schema, older formats reading their defaults; each row's
  entry in each of its indexes (a partial index's when its filter
  holds) is present with the value the row gives, a trigram row mapped
  both ways between its key and its document number; each index tree
  holds no more entries than its rows give, which finds an entry no row
  gives without decoding it; each check holds; each foreign key names a
  parent; each blob a row names exists; each blob's reference count is
  the rows naming it, counted a batch of 65,536 ids at a time over the
  tables with blob columns; the catalog's trees exist with their kinds,
  and the ledger's rows decode, ascend, and end in the catalog's
  version and digest. Memory: the executor's and the batch. Posting
  lists are not checked against the documents, nor a pending
  migration's builds against its new schema. A pending migration's
  rows cannot hold a reference the active schema's tables do not
  count: a blob reference is gained only with an upload in the writing
  transaction, which a migration's program and builds never have.

Findings past 1,000 a pass are counted, not listed. The hold is checked
valid before each read and when verify ends; one that passed
`backup-max-ms`, or was revoked for space, fails it, since what it read
may be another state's, and a server stopping ends it with `the server
is stopping`.

The **barrier** flag makes `Hello` answer `Barrier` to every role but
admin. Restore, recovery to a point in time and import set it; only
the operator clears it, after whatever reconciliation the application
requires. As built it is superblock flag bit 0, read at open; the
admin's `SetBarrier` (`td-db-server barrier --run DIR --clear`, or
`--set`) checkpoints with the bit changed and then serves accordingly,
so a cleared barrier stays cleared across a restart. Connections bound
before it was set keep their binding.

## 18. Limits

| Limit | Value |
| --- | --- |
| Block / log sector | 8,192 / 4,096 bytes |
| Store file | 4 MiB – 1 TiB, default 8 GiB; the free-set index allows 55.8 TiB |
| Growth | to `max-size`, default 64 GiB, 0 for none; step default 1 GiB, at most the store's size, published by any checkpoint during its fill that can publish `MIN_GROW` and leave `MIN_GROW` to its end; slices of at most 8 MiB, from 128 KiB up, sized for 0.5 s of writing; an increment at least `need` in whole slices, 8 MiB by default; wait 1 s to 60 s, 60 s at a start that found an unfinished growth |
| Checkpoint's floor | a block and a release slot for each free-set page at the maximum: 131 at 64 GiB, 2,069 at 1 TiB, whose `MIN_GROW` is 24 MiB |
| Log area | 1 MiB – 4 GiB, even blocks, at most a quarter of the file; default 256 MiB |
| Log ring capacity | half the area: two copies; the largest group needs 8 MiB + 4 KiB |
| Tree height | 8 |
| Encoded key | 1,120 bytes |
| Inline key + value | 4,000 bytes |
| Row value | 64 KiB, past the inline limit in at most 8 overflow pages |
| Blob | default 64 MiB, ceiling 1 GiB; 64 KiB chunks; 64 extents |
| Blob uploads in progress | 24, 2 GiB reserved in total; deadline at most 1 h; as served, 2 a connection and 4 a role by default, the deadline at most `upload-timeout-ms` (300 s) |
| Blob changes per transaction | 1,024 |
| Tables / trees | 256 / 4,096, of which a client's 4,093 |
| Distinct trees created or dropped per transaction | 8,192 |
| Trees one group touches | 8,192 |
| Columns per table | 64 |
| Indexes per table | 16; key columns 8, primary key columns 8 |
| Encoded key columns | 16 (an index's and the primary key suffix) |
| `bytes(N)` / variable bounds | N ≤ 1,024 / ≤ 65,535 |
| Statements | 2,048 |
| Roles / channels | 16 / 64 |
| Role / statement ids | 1 – 65,534, 65,535 the admin's / 1 – 2^32 − 1 |
| Row formats per table | 65,535 |
| Store format | 2 (section 3) |
| Catalog format | 1; source and map in 3,968-byte chunks |
| Abort codes | 256, each 1 – 65,535 |
| Parameters per statement | 32; array elements 1,024 |
| `limit` / `let` rows | 4,096 / 1,024 |
| `scan M` / `cascade(N)` | 65,536 / 4,096 |
| Items per projection, `returning` or `return` | 64 |
| Values in a row comparison | 16 |
| Names in scope at once | 64 |
| Lookup depth (joins and `exists`) | 4 |
| Schema source | 1 MiB; names 64 B; literals 65,535 B |
| Schema tree | 65,536 nodes a kind; nesting, height, chain operands 64 |
| Row visits per statement | 65,536; a command's 65,535 |
| Row writes per statement | 4,096 |
| A migration command's visits | 65,534 |
| A statement's working memory (section 13) | 256 KiB, the execution arena |
| Probes a lookup makes | 1,024 |
| Foreign key checks queued per transaction | 16,384 in 512 KiB |
| Lookups a query walks, its places | 8; 512 gets in one walking none, 256 of 64 KiB rows |
| Query continuation | 8 positions and a 16-byte tag, 9,052 bytes |
| Cascade depth below a deleted row | 4 |
| Values an expression program holds at once | 128 |
| Plans of a schema | 4 MiB: at most 38,836 expressions, 108 B each |
| Storage reads | 4,096 per query, a cut past them; 256 per transaction send, then `ReadBudget` |
| Distinct pages a transaction reads | half the cache frames, `Ready`'s `txn_pages`: 4,096 by default, 512 at 1,024 frames; one more aborts `Footprint` |
| Row visits per transaction | 65,536 (section 12), a command's head get one |
| Cursors a transaction holds open | 16 |
| Calls per transaction | 520 |
| Row writes / tree operations per transaction | 8,192 / 32,768 program calls; receipt and blob links outside |
| Log payload per transaction / group | 4 MiB / 8 MiB |
| Transactions per group | 64 |
| Transaction result (receipt) | 16 KiB |
| Statements per receipt | 520, one a call |
| Receipt expiry | at most 24 h ahead; kept 1 h past it |
| Receipts per maintenance step | 1,024 |
| Operation lifetime | 24 h |
| Frame | 256 KiB, a body 262,140 bytes; blob data 64 KiB |
| Rows a query page sends | 65,536 |
| Wire names / messages | 64 / 255 bytes |
| Connections | default 128, ceiling 508; the admin's 2 beside them |
| Executors | a pool of default min(connections, 16), and the writer's; 8 MiB each at most; a role's share by default all but the others' reserves, its reserve one when the pool has one a role |
| Roles a configuration names | 16 |
| A slot's buffers | 3 frames and 1,024 blob handles; an admin slot's source 1 MiB |
| Idle | 30 s inside a snapshot; a role's default 60 s, the admin's 600 s |
| Snapshot age | default 30 s, ceiling 300 s |
| Reader slots | 1 – 1,024; as served, two a connection slot and four more |
| Space reserve | max(2%, min(1,024 blocks, 1/16), min(68 blocks, 1/4)) of the grid, 335,544 blocks (2.56 GiB) at most |
| Statement / transaction deadline | default 5 s, ceiling 30 s / 10 s |
| Held for room | a transaction to its deadline, an upload 9 s at most |
| Cache frames | 1,024 minimum, default 8,192 |
| Release queue | 65,536 runs |
| Trigrams indexed per row | 65,536; 960 per pending part or posting block; scope 128 bytes |
| Trigram pending rows | merge above 256, refuse at 1,024 |
| Trigram merge | 64 rows a slice; 256 lists or parts a step |
| Trigram vacuum | stale 960 and a quarter of postings; 256 blocks a step |
| Trigram search | 64 counts ranked; 4 lists intersected; galloping past 6 times |
| Build step | 256 rows, each its table's insert bound; past its reads, again smaller |
| Deferred verdicts | 1,024 rows, 64 KiB of keys a transaction; past them, at the write |
| Pending migrations | 1; its program's commands 2,048, run once each |
| Backup pin | default 1 h, 1 ms to 24 h (`backup-max-ms`); one backup, export or verify at a time |
| Backup stream | frames of at most 1 MiB; runs of 1 to 127 blocks |
| Log archive | a segment's entries end once past 16 MiB, so under 16 MiB plus a largest entry; one archiver a directory; a listing of 1,048,576 segments and a prune's 1,048,576 linked blobs within their budgets; recovery's cache to 8,192 + 65,536 frames |
| Export stream | bodies of at most 256 KiB; a source of 1 MiB; 4,096 index entries a frame |
| Import batch | 256 rows, 1 MiB, 24 uploads, 1,024 blob references; halved past a transaction's bounds or the log ring; `--drop` 64 names |
| Verify | a bit a block, a block a level; 1,000 findings listed a pass; blob ids counted 65,536 a pass |

Every loop in the engine is bounded by one of these or by the file
size; a bound reached is a typed outcome, never a wait without a
deadline.

## 19. Testing

### I/O boundary

The engine reaches the world only through two traits, passed at open:

```text
trait Storage {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError>;
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError>;
    fn sync(&self) -> Result<(), IoError>;
    fn size(&self) -> Result<u64, IoError>;
    fn extend_to(&self, new_size: u64) -> Result<(), IoError>;
}
trait Clock {
    fn wall_ms(&self) -> i64;
    fn monotonic_ns(&self) -> u64;
}
```

`FileStorage` and `SystemClock` are the production forms. The engine's
core is a state machine with explicit steps (`run_group`, `checkpoint`,
recovery inside `open`, reads; maintenance steps come with their
features); the server's threads only call them. The cache, clock,
published state and reader slots live in a `Db` the engine borrows, so
reader threads take snapshots from it while the writer holds the
engine. A simulation drives the engine and its snapshots on one
thread, deterministically from a seed; the concurrency oracle adds
real threads.

### Simulated storage

A simulated disk owns its reservation allowance. `SimStorage::new`
allows unlimited attempts, and `with_admission` accepts the caller's
allowance for construction and all later extensions. Both byte images,
the write order and the five bitmaps reserve before the disk changes
size or spends a scheduled operation. Refusal reports `NoSpace`.

`SimStorage` keeps, per 512-byte unit, the durable bytes and the latest
unsynced write. Faults, all seeded or scheduled: at a crash each
unsynced unit is independently kept, dropped or replaced by garbage,
told the unit's last write number so prefixes of the write order and
single torn writes can be enumerated; a sync may fail, after which
unsynced writes read back as written, are not persisted by a later
successful sync, and are decided at the crash like any other (the
fsyncgate model), until rewritten; a write may fail, be short, be lost
or land at another address; a durable unit may rot or return a read
error, and a scheduled read fail once; an extension's write past the
capacity, or a scheduled one part way, is refused for space, its units
unsynced, and reported apart from a failure of its sync; a scheduled
one's writes are short several times and go on, or one makes no
progress and is `Short`; the size is durable only once the
extension's sync succeeds; at a restart a harness gives the disk the
size the selected superblock counts, as the server's open does, and
what lies past it stays as the crash left it; each unit carries whether
it is preallocated, below the size the disk was made at or written as
zeros past the size and synced by the extension that wrote them, a mark
the disk keeps across restarts and never sets otherwise, and the disk
counts any write to a unit that is not. So a restart sized past what
synced extensions wrote, and any write the engine then makes there,
are caught by the oracles rather than marked preallocated. Only a unit's latest
unsynced bytes can survive, which matches the engine: it never
rewrites a unit between syncs, and the simulation counts any rewrite so
the oracles hold it to that, but a new process's first write of a unit
the last one left unsynced (`reopen`, a restart without a crash), which
that process cannot know was written, nor an appended unit past the
storage's size. It counts every read, write and sync a
transient injected fault (a drawn or scheduled one, or the power off)
failed, and apart from them each read of a unit damaged for good, so a
harness can tell an error it caused from any other. Faults that exceed
what the design tolerates (both copies of the live superblock pair, any
single data page) must produce `Corrupt` or a refusal, never a wrong
answer.

### Oracles

- **Model**: an in-memory reference (`simulate::Model`: one ordered
  map per tree and each blob's references, in the caller's budget,
  applying the same logical operations) runs beside the engine; after
  every group and every recovery the content digests match, and every
  query result equals the model's. The engine's own tests and the soak
  share it and the workload generator. The content digest covers each
  tree's id, kind and pairs in order, every tree but the engine's own
  (directory, blob manifests, receipts and their expiry, which the
  blob and receipt oracles hold), index and trigram trees included,
  and each blob's references, unlike the cross-copy state digest
  (section 17), so a recovery bug in any tree shows.
- **Durability**: every acknowledged commit survives every crash; the
  recovered state is the model's at some commit at or after the last
  acknowledgement; receipts agree with applied transactions.
- **Structure**: `verify` passes after every recovery.
- **Free-set index**: the free set takes its layout (bits a page,
  index fan-out) as a parameter, and simulated stores take a scaled
  one, a word a bitmap page and six pointers an index page, so a store
  of a few MiB has several index pages. Persist and load round-trip at
  every page count around the fan-out and its square in the scaled
  layout, and in the real one at an index page's end and a block past
  it and at the ceiling, 2^27 blocks under seven index pages, where
  load reads each of the 2,069 pages once and nothing else; a growth
  across an index page's end persists and loads; verify
  and backup read a store of several index pages; a root or index page
  of the wrong level, count or kind, the one-level layout's index page
  as a root among them, is `Corrupt`; the bitmap marks the root and
  every index page; and no source but the free set's decodes an index
  page.
- **The ceiling**: on a sparse storage that holds only the blocks
  written, a store of 1 TiB is created, served, reopened and verified:
  its reserve is the cap, its floor 2,069 blocks, and its open reads
  the free set's pages once, the log's sectors and a few more, nothing
  of its size; a store within `MIN_GROW` (24 MiB there) of the ceiling
  grows to it and no further; a size or maximum a block past it is
  refused before anything is written. A free set for a 1 TiB maximum
  reserves section 10's 96 MiB of bitmaps. These tests, and the free
  set's at the real scale, allocate about 100 MiB a free set, about
  200 MiB at once where one is loaded beside another, and run one at
  a time behind one test-only lock, the only tests at that scale. The
  server's: a configuration's `max-size` at and past 1 TiB, `Grow`
  past it and under its `MIN_GROW`, `recover --max-size` and an
  offline growth past it.
- **Growth**: the soak grows stores offline between groups, to targets
  drawn up to a maximum, and online: the writer's pass calls the
  growth's step, with a step and a threshold drawn, the admin's target
  set at random, tickets held unlinked to spend the store's room so
  that writes and uploads are refused for space, a filesystem whose
  room tightens and loosens, slices that take simulated time, the
  maximum raised and lowered across restarts, and holds beside it, all
  under power cuts, failed syncs and short and refused appends; one
  run in eight never calls the step. After every growth the content is
  the model's. After every recovery the superblock's count is at least
  the last a returned checkpoint or growth published, and the storage's
  size is exactly that count.
- **Preallocation**: no write but an extension's zeros lands on a unit
  that is not preallocated, and no superblock counts blocks past the
  preallocated prefix, checked after every checkpoint, growth and
  recovery; a tail of garbage reads zero once a growth counts it, and
  is never read before (G1 and G2 as the disk sees them).
- **Liveness**: a checkpoint between groups returns or fails the
  engine, never `Space`, `Busy`, `Invalid` or an allocation refusal,
  a growth filled or not. Directed: with the release queue driven to
  its floor by churn under a pin and a growth filled and unpublished,
  the checkpoint succeeds, at the old count when the queue is short of
  `need`, and publishes within two checkpoints of the pin's end; the
  same with the free blocks at their floor. An error after the length
  change fails the store before the free set's mutex is released: an
  upload waiting on it is refused `Failed`, and the next open is at the
  old count. For every block count up to a maximum, in the real and the
  scaled layout, the free-set pages a checkpoint writes are at most the
  maximum's `need`. In the soak: with at least `MIN_GROW` filled past
  the published count and no snapshot or hold pinning releases, the
  second checkpoint has published it (the engine counts checkpoints
  that withheld a growth for queue room); an offline growth reports
  `Unpublished` only when one pinned them and its checkpoints withheld
  it. A stepped growth whose last step would leave a remainder under
  `MIN_GROW` publishes the target whole.
- **Online growth**: in the soak, no slice runs before a wait ends or
  closer than the last one's duration, up to 1 s, the last growth's
  included, or an eighth of it while a refused request waits, and none
  waits for nothing: after a growth step, one refused and not told to ask
  again since has something kept for it, unless no growth can serve it; a
  refused slice's
  wait is 1 s doubling to 60 s, reset by a slice; a wait resumes its own
  target; nothing passes the maximum, and a growth starts at least `MIN_GROW`
  past the size; a start finds the 60 s wait exactly when it found a
  tail and can grow; a refusal for too few blocks or a checkpoint
  wait notes a need, a transaction's in the engine and an upload's
  in the `Db`. For an upload that notes its size instead, the
  simulator checks the free bitmap for enough blocks but too many
  extents. A need never
  told to wait, or one a checkpoint has followed, that the free blocks
  do not meet starts a growth at the next step whenever the store can
  grow (review 3, M-A: nothing asks what the checkpoint reclaimed); and
  no hold is revoked for space while the store fills and has moved
  within 60 s, or while a filled growth awaits its publish with room in
  the release queue, unless the queue is three quarters full or refused
  a write. Whether a request passes after its growth is left to the
  directed tests: in the soak other writers take the room. Directed:
  an upload or a transaction short of blocks starts a growth that lets
  it pass, none with no step or at the maximum; a refusal `Busy("space
  awaits a checkpoint")` starts none, and none after a checkpoint that
  meets it, while with a second writer's deletes under a plain
  snapshot the first checkpoint after it is followed by a growth; a
  store driven under a hold to twice its reserve takes one checkpoint,
  then grows by the shortfall and the hold reads its checkpoint
  throughout, and at the maximum, with no step, waiting, or when the
  step is never called (after that one checkpoint) the hold is
  revoked; needs either side of a slice's edge and of a bitmap page's
  end, on grids where the reserve is a sixteenth, with and without a
  hold, pass after their one growth; pacing and backoff under a clock
  that slices advance; on simulated disks of 1 to 100 MB/s, whose syncs
  take their bytes' time, no slice past 1 s from the first one on, no
  commit waiting over 1 s longer than with no growth, the fill at two
  fifths of the disk or better, a sync stalled 16 s made up within 4 s
  more, and a client that uploads without a pause, each once, its
  requests held as the server holds them, never refused while the
  growth can give room, held at most one and a quarter times the least
  growth's time and 1 s, and served in two and a half times its bytes'
  time and 3 s; on the same disks a mail of 25 MB uploaded, and a
  checkpoint of 14 MiB of pages that a minute makes due, no commit beside
  either waiting over 1.25 s, nor the upload for a frame or its end over
  1 s; the pause an eighth from a
  request's refusal until the published blocks meet its need; a tail's
  wait, ended by `grow_to`, absent with
  no tail or when the engine cannot grow, idle when it ends with no
  target, and a fill that fails every time tried at most once a
  simulated minute across restarts; a stale need starts no growth, a
  larger one raises a filling target, one noted while waiting is judged
  when it ends, and a new engine inherits none; a raised maximum whose
  floor passes the free blocks refuses writes, deletes among them,
  until a growth of `MIN_GROW`, and a lowered one lowers the floor; an
  engine opened again in one process, on the same `Db`, a new `Db` and
  new storage, finds what was filled or the count and is idle; growth to
  the maximum with the reservation allowance exhausted after open.
  Outside the simulator, threads: uploads end on three threads while
  the writer fills, over storage whose sync fails once; whichever
  thread takes the failure, no sync or extension follows it, so the
  store failed before the gate opened, and the count a restart finds
  is within what a successful extension covered. Review 4: a client
  retrying its upload every pass while its growth fills under a hold,
  for 130 sizes, keeps the hold to the upload's pass; a transaction
  short by many slices passes after one growth; a need whose
  transaction commits, or whose upload is granted, before the step
  judges it starts none; a checkpoint is not due on every pass while a
  growth fills under a hold, a growth the step does not move spares
  the hold for 60 s and no more, and a growth after another is paced
  from the other's last slice. Confirmation review: a transaction
  refused at its first op, told to wait, asks for that op alone, and a
  checkpoint that frees enough starts no growth; sent again, small rows
  commit, and large ones, refused at a later op, grow the store once
  and pass; a checkpoint forced on every pass of a fill under a hold
  strands no remainder; a fill waiting on a full filesystem, its
  remainder under `MIN_GROW` or past it under an admin's `grow_to`
  with no step, publishes up to its target less `MIN_GROW` once when
  that is `MIN_GROW` past the count, and nothing otherwise, and the
  rest when it resumes and ends.
- **Fallback**: a growth, a blob linked into the new blocks and
  acknowledged, then both copies of the newest pair unreadable: the
  start selects the older checkpoint and refuses `Corrupt`, the log
  linking an extent past its count, and no byte of the file past the
  old count changes; readable again, the next start finds the newer
  checkpoint and the blob whole.
- **Holds**: a backup and verify held across many checkpoints that
  rewrite much of the free set, on stores of several index pages,
  equal the hold's checkpoint, and the release queue never holds more
  than `need` free-set pages for the hold; the same begun straight
  after a restart, when every page's birth is the opened superblock's,
  and after a growth that added an index page. Three holds at
  different checkpoints, ended in every order, a middle one first
  among them, each still read their own, and after every checkpoint
  the queue holds at most `need` free-set pages a live hold; so too
  under one long hold and a newer one replaced every three
  checkpoints. The one readiness predicate frees a page exactly when
  no live hold names it, for one, two and three holds at every
  boundary; a ninth hold is refused; `reclaimable` and `reclaim` agree
  at every checkpoint: what the first counts, the second frees.
- **Crash-point enumeration** (after ALICE): for recorded workloads
  that split and merge pages, evict dirty frames, reuse blocks two
  checkpoints reclaimed and wrap the ring, recover from every prefix of
  the write and sync trace, checkpoints included, under each of: no
  unsynced write kept, all kept, all garbage, seeded per-unit fates,
  everything kept but one log copy's unsynced units, for each copy
  where the cut leaves some, and, bounded, each of up to two units per
  cut alone torn with the others kept. Each act runs with two
  snapshots pinned, each checked against the model when released.
  Recovery is itself cut, from a sample of those states and the end,
  at each of its first 24 writes and syncs and every fourth after,
  under garbage and seeded fates, and recovered again. After every
  recovery the state is the model's at a transaction boundary at or
  after the last acknowledgement, the structure verifies, and no unit
  was rewritten between syncs. Transaction boundaries include every
  group boundary and more, so this oracle would pass a recovery that
  stopped inside a group; group atomicity rests on the entry checksum
  and the log oracle. Every workload transaction writes a receipt:
  after every recovery the receipts are exactly one per transaction
  through the recovered one, acknowledged or not, with its digest, and
  one expiry entry each.
- **Blobs**: uploads of 0 bytes to 16 MB, linked beside rows, read
  whole and in pieces through a snapshot and after a reopen; a rotted
  chunk is `BlobCorrupt` naming blob and chunk while the others read; a
  duplicate is stored once with a reference each and its extents freed;
  dropped references release at that commit, a pinned snapshot still
  reads the blob, reuse waits for a durable checkpoint and no pin;
  upload bounds, deadlines and sweeps return extents; removals beyond
  the references held plus gained, a gain of the same id first
  included, are refused alone before anything applies, the group not
  discarded; a discarded group
  returns links to reserved and the ticket links later; a failed upload
  sync fails the store and the restart links nothing; recovery
  reserves linked extents and refuses one the checkpoint holds live;
  the crash enumeration's workload links, duplicates and unlinks blobs,
  every acknowledged blob reads back verified after every crash,
  nothing is both live and reserved, no reservation survives recovery,
  and the free set equals reachability, blob extents included.
- **Uploads beside the writer**: a hook at every guarded operation of
  a group whose member links a ticket and whose next member is
  refused after changing trees, at the linking member's operations,
  the refused member's last ones and the re-applied group's, makes
  the ticket's deadline pass, drops the ticket, or reserves all an
  upload may: the store never fails, and what commits reads back. An
  upload stops writing once its engine detaches, also after another
  blob linked its extents; a sweep passes a write in flight by and a
  detach waits for it. An upload's failed sync during the writer's
  group, the writer's sync then succeeding, acknowledges nothing; after
  the writer's failed sync no ticket is issued. The largest upload
  admitted links beside a row. Uploads on three threads, links,
  duplicates, unlinks, discarded groups and checkpoints on the
  writer's, and verified reads on two more keep the store live,
  nothing both live and reserved, the free set equal to reachability
  and every linked blob verified, through a reopen.
- **fsyncgate**: a sync fails mid-group; the engine is `Failed` and
  acknowledges nothing; a restart without a crash reads the doomed
  bytes; then a crash keeps, drops or garbles every doomed unit. No
  acknowledged commit is lost and recovery never turns `Corrupt`. The
  same holds for a checkpoint whose pair sync failed, with the
  restart's recovery cut at every write and sync and a crash that drops
  the doomed copies and drops or garbles the rest.
- **Log**: an entry with one copy damaged, its write lost or
  misdirected, or its read failing is recovered from the other, the
  last acknowledged one included; both copies of an entry damaged
  before the tail is `Corrupt`, one of the largest size included, and
  so are a verified entry out of sequence and two verified copies that
  differ; both copies of the last entry damaged reads as a torn tail
  (section 7's residual); a torn tail ends the log and the next group's
  entry takes its place, a shorter one with one bad copy over a torn
  one of several sectors whose remnant lies past it in probed space
  included; a
  full ring and an unreadable copy in probed space still open, a
  probed position neither copy can read refuses. Recovery reading copy
  A alone fails the cases that damage copy A, and reading B alone the
  one that damages B.
- **Bounds**: no statement exceeds its compiled bounds; allocation
  counters do not move after open. Request paths reuse the storage reserved
  at open, including snapshots and cursors held across groups and
  checkpoints, receipted transactions, resends, `Resolve` and
  maintenance steps included; uploads, links, blob reads, unlinks and
  their checkpoints too; programs with cursors, writes, trees, results,
  aborts and bounds, in groups discarded and re-applied.
- **Programs**: a transaction reads its own writes (a put replacing, a
  second put the first, a delete hiding a row, a tree dropped and
  created again), and cursors merge the overlay with the tree both ways
  over every kind of range, stepping across keys only the overlay holds
  and seeing writes ahead of them, not behind; an ended cursor stays
  ended, one whose tree is dropped or created again ends, and none reads
  a leaf ahead. Seeded gets, writes and four cursors at once over two
  trees, a tree dropped and created again, run second in a group over
  the first member's unsealed pages, agree with a map; what commits is
  the map, through a reopen. A program aborting part way, or ignoring a
  refusal, leaves no trace and its group goes on; one returning `Budget`
  itself is aborted so. Each bound holds at its limit and aborts
  `Budget` one past, naming the call (visits over deletes, stale rows
  and empty cursors included, cursors, distinct trees, blob changes);
  the 257th cache miss, directory pages counted, aborts unread and the
  retry commits from the pages kept; a full log refuses a program unrun;
  a deadline passed in the queue drops a transaction unrun, and one
  passing as it runs aborts `Deadline`. A program that writes, answers
  or aborts otherwise when its discarded group is applied again fails
  the store; a deterministic one commits. A receipt holds the program's
  result, and a resend and `Resolve` answer it without running the
  program, through a reopen. Crash enumeration, the model and the
  threaded uploads run their transactions as programs.
- **Receipts**: each rule alone: a resend with the same digest returns
  the stored outcome and result and applies nothing, past its expiry
  too; another digest is `Mismatch`, another epoch `EpochChanged`, a
  late first send `Expired`, an expiry over 24 h ahead `Invalid`; a
  16 KiB result survives replay and checkpoint. `Resolve` in every
  branch, a second `Resolve` and a late `Txn` after a fence included.
  Maintenance deletes in expiry order, at most 1,024 a step, moves the
  horizon only forward, and `Resolve` is `Forgotten` exactly at and
  below it; a dead role's receipts go without moving it. Another expiry
  is `Mismatch`, or for `Resolve` `Forgotten` at or below the horizon:
  an `op_id` reused after its receipt's deletion, by a fence or a
  commit, never answers for the deleted receipt, and a resend of the
  deleted operation is `Mismatch`. With the log full a resend and a
  `Resolve` are still answered from receipts; replay creates the
  receipt trees and no other reserved tree; a full tree table keeps
  room for the engine's trees; a discarded member's group re-applies
  receipts and fences, the receipt trees created in it, through a
  reopen; an abandoned group keeps its `EpochChanged` and 24-hour
  answers. On a full store receipted
  transactions with no ops are ordinary and receipted deletes leave half
  the reserve, so receipt-less deletes and maintenance run at once; a
  maintenance step refused with `Space` is halved until it fits, and
  on a 4 MiB store filled with inserts maintenance still runs. A
  random mix of two roles' transactions, each send writing a row of its
  own, an op sometimes twice in one call, with resends, mismatches,
  `Resolve`s, maintenance with a dead role, clock steps both ways,
  reopens and crashes, never applies an op twice (at most one row per
  op), commits every unexpired first send, never answers `Absent` for
  a committed op, and keeps every receipt in agreement with its rows.
- **Space**: a store filled until inserts get `Space` still deletes,
  at once and after the checkpoints that needs, and checkpoints, then
  inserts again; a transaction that deletes and inserts gets `Space`.
- **Allocation failure**: open is stepped through td-alloc's
  reservation limit as `td-alloc/DESIGN.md` prescribes.
- **Decoders**: superblock, page, log entry, wire frame, schema source,
  backup, archive and export decoders take seeded mutations of valid
  inputs and arbitrary bytes and return errors without panicking.
- **Schema**: section 13's example and td-mta's store (section 21), a
  fixture, validate with every name resolved and expression typed;
  each validation rule refuses a case of its own, by kind and message;
  keys at 1,120 bytes and one over (primary, indexed with its suffix,
  unique with and without a nullable column, variable bytes), rows at
  64 KiB, trigram scopes at 128 bytes and each section 18 schema limit
  at and one past, a schema's 4,093 trees included; each inferred
  type and resolution (`coalesce`, `case`, `and`/`or`, a correlated
  `exists`) is asserted directly; errors carry line and column.
  Seeded mutations of both sources (truncations, byte flips, inserted
  and repeated fragments, deep nesting, huge numbers, long names) and
  arbitrary bytes never panic, under reservation limits too, and work
  stays within 512 units a source byte. Parsing uses the storage reserved
  at setup. Setup stepped from zero
  refuses with a located `Alloc` until it succeeds.
- **Planner**: every statement of both fixtures plans, with paths,
  probes, ranges, residuals and bounds asserted for representative
  ones and several worked by hand; each boundedness rule refuses a
  case of its own, by kind, message and place (a prefix not in path
  order, a range not on the next column, a partial index without its
  predicate, `order by` on `contains`, no `limit`, a residual without
  `scan`, an unbounded join or `exists` over a join, `contains`
  without its index, scope or `scan` or on a join's source, a `for`,
  a cascade or a join multiplying past a limit, a query row past a
  frame, a command result past 16 KiB, let rows and working memory, a
  cascade cycle and depth, an update moving rows along the index it
  reads by); compiled `case` and `coalesce` programs run to their
  values; planning uses storage reserved at setup; seeded mutations of both
  sources that still validate plan or refuse, located, never panic.
- **Executor**: a reference model evaluates the statement trees
  directly, by full scans in path order, and gives every tree's expected
  contents. The section 13 example, the td-mta fixture and a seeded
  random td-mta workload of commands and queries run against it,
  results, aborts and every tree compared; each constraint refuses and
  passes; queries paged through residuals, probes, reverse and index
  paths, unique probes, joins whose inner scans cut each outer row
  several times, three levels, an `exists` undecided within its scan,
  two beside each other, each cut, an outer row refused between pages
  whose `exists` position is not carried to the next, an `exists`
  verdict not carried to its outer walk's next row, a guard's verdict
  carried across its source's rows, a `count`, a join of 4,000 outer
  rows past the storage reads and `contains`, its scope wider than
  the table's key, give the model's rows; continuations of another
  statement, caller, arguments or key, or with any bit flipped, are
  refused, another connection's under the same key is not, and forged
  ones tagged as the executor would still meet the shape checks; a
  document of more parts than its `scan` fails `Budget`, and over
  seven queries, two with a guard `exists`, at each page budget of 1
  to 120 storage reads, every one either gives the model's rows or
  fails `Budget` only where, answered without the check, its pages
  never finish; two foreign keys of a row to one parent, and two
  tables' rows of equal keys, stay distinct checks; an upload of
  65,536 trigrams commits; a query that overflows fails `Constraint`;
  trigram postings are held to the model's sets (each document
  pending or merged, every number a slice took): blocks ascending, at
  most 960, keyed by their first, apart; each count its blocks'
  numbers; each merged live row in each of its lists; a merge step
  keeps every number each list held, a deleted row's included, adding
  only past them; while a slice is under way its
  rows' parts go first to last and pending stays between; a search's
  rows, every page's, are candidates the model admits in ascending
  number, and its true matches (a text's bytes, a blob's set, an
  overflow row) all up to the last; merges of every step size to
  pending zero between inserts, deletes and updates; 1,023 pending
  commit, the 1,024th insert is `Busy` and commits after a merge;
  256 pending need no merge and 257 do; lists of three blocks sought
  through by a rare term; searches paged at a scan of 40 over
  postings, pending, overflow and deleted rows, mid-slice too; a step
  over lists of full blocks rewrites its whole slice of 256 lists, so
  a slice of rows of some 290 trigrams takes two; a search at its
  measured visits
  answers and one under fails; rows of two and three parts, a run
  ending inside a batch older rows overflow, merged whole at slices
  1, 2, 7 and 256; a 6,000-byte term of some 5,000 distinct trigrams
  answers within its reads; the counter's total is the postings'
  numbers and its stale exactly those of deleted rows, after every
  write and step, a slice's rows deleted mid-slice included, and a
  row of three parts deleted once its lists are done and one part
  finished; a
  pending row of 69 parts deleted mid-slice spends its plan's visits
  exactly and aborts `Budget` one under; 24 such rows, more leaves than
  the 1,024 frames, deleted in one transaction commit at its first send;
  a row deleted with its slice's next list in each of its three parts,
  at its second part's first list, with none of its lists left, at the
  lists' end and mid-finish, beside a short row and an overflow row
  each deleted the same, counts stale exactly; a row whose last part is
  past or short of its lists', or whose part the slice's next list
  starts in is gone, refuses its delete, and so do lists past 65,536
  that reach part 255 and an overflow row's lists of two, `Invalid`
  where they ended `Budget` or committed; a pending part of another
  shape, or a key a byte past (scope, number, part) beside its row's
  part, or a byte past or short of it in that part's stead, as the
  index's only pending row or a later row, refuses its row's delete,
  a merge and a search alike, and finishing a slice refuses a long
  key its lists never read; merges
  after deletes keep every deleted number and its count, a vacuum pass
  then drops them all and the count to zero, and searches give the
  model's rows before and after; after deleting four rows in five, and
  merging more rows into the same lists, vacuuming until none is due
  leaves no deleted number and no two neighbours under half full,
  fewer blocks, and searches the model's; a vacuum step takes at most
  its slice of lists and stops short of the engine's visits; chains
  of 50 blocks of two lists of 48,000 rows, all but one in 200
  deleted, join at a whole slice of 256 with no step past its
  visits; four
  seeds of a random workload with merges and vacuums between writes,
  vacuums mid-slice and deletes of a slice's rows among them, ended by
  a whole pass;
  a call at its measured spending passes and one under any bound
  aborts `Budget`, a statement one byte
  under its measured arena cannot run, a `contains` with a residual
  stays within its bounds, and calls each within their own cross the
  engine's 65,536 visits; a group re-applied after a discard decides
  the same. Queries, commands, searches, merge and vacuum steps run
  with the executor's setup allowance spent and plain reservations refused.
- **Concurrency**: readers on four threads hold snapshots and a
  part-read cursor across two checkpoints each while the writer
  commits and checkpoints, each checked against the model at its
  sequence before and after; slots run out with `Busy` and come back,
  and a slot claimed but not yet pinned is skipped. Readers on four
  threads read snapshots repeatedly while the writer rewrites every
  row, moves the clock past the age limit and checkpoints, revoking
  them and reusing their blocks: each read gives the model's rows at
  its sequence or `SnapshotExpired`, some expire, and the store does
  not fail. A snapshot past the age limit fails its reads, stops
  holding back reclaim, and once its blocks are reused, reads it began
  before the revocation, answered as a snapshot answers them, return
  only correct rows or `SnapshotExpired`. A reader `within` takes one
  clock reading however many it reads, reads on past the age, and ends
  at the revocation; a query's page of 1,000 rows, or of a search's
  gets, takes one. A reader's eviction write that
  fails fails the store, and nothing is written after; so does the
  writer's own point read's. Only the
  published-state mutex, reader slots and the frame cache are shared,
  and each is tested alone.
- **Migration**: a first version of td-mta's store reopens to the
  catalog it was made with, its trees, kinds, ids and source (in
  chunks), and plans its source again equal to the first plans; its
  ledger row holds its digests, epoch, commit sequence, time and next
  ids. td-mta's store gains two defaulted columns (a number and a text),
  a nullable one, a table with an index and a foreign key, a role and
  statements: old rows keep format 0 and read the defaults and null, new
  statements write the new columns in format 1, the reference model
  carried across the migration agrees with every tree and query. Removed
  indexes drop their trees, a trigram index's five, and the table serves
  on. Ids: a role and statement kept by name keep theirs, new ones take
  the next, and ones removed and declared again take new ones, through
  three versions and their ledger rows. Classification passes each
  instant difference with its match and counts and refuses each other
  one by kind, message and place, the store unchanged; a default older
  rows read is held. An activation prepared from a catalog no longer the
  store's aborts `SchemaChanged`; a first version on a store with a
  catalog, or another source than the one prepared, is refused. An
  activation cut at each write and sync and crashed (kept, dropped,
  garbage) reopens wholly at the old version or the new, the new once
  acknowledged, and serves. `Resolve` answers a committed activation
  with its version and fences one never sent; a resend is answered from
  its receipt. An executor of the old digest is answered `SchemaChanged`
  on a new snapshot and in a group after the activation, and serves a
  snapshot from before. An unknown catalog format and a source that does
  not hash to the head's digest are refused, and so are maps with a
  tree, role or statement id out of range or twice, or a column's
  format out of order, and a schema past the store's trees at Prepare.
  A continuation of the old schema is refused by the new one's
  executor; a trigram merge, vacuum and state read of the old digest
  are `SchemaChanged`, the index kept or removed; a head read failing
  otherwise is the store's error. A dropped index's activation reads
  far fewer blocks than it held. Each catalog and executor
  constructor stepped from an empty budget refuses `Alloc` leaving it as
  it was. Activation uses storage reserved by the catalog and executor.
- **Builds and programs**: classification counts each build (a new
  plain, unique and trigram index, a changed index, a new check and
  foreign key) leaving it unmatched, refuses a trigram build over a
  blob, and counts a program, refusing one of the last version's
  commands, a parameter or a role named `migration`. Every kind built
  at once over a populated table, the active schema writing random
  rows through the hook between steps, the row at the cursor among
  them, ends as the reference's fresh build of the final rows (the
  trigram index adopted from the numbers the build gave), and the new
  schema's queries and searches, before and after merging, answer as
  its reference; the active schema's queries answer as theirs all
  along, read no tree at or past the migration's first, and a command
  without the hook is `Busy`. td-mta's mailboxes gain an index and a
  check while mailboxes are added. A duplicate unique key before
  Prepare and one written below the cursor, a check false, a missing
  parent and a parent deleted under a covered child each fail the
  migration naming the row, the writing transaction committed; the
  failed migration's activation is refused, its cancel drops its trees
  and the store serves on at its version. An activation before the
  builds, a second Begin, a hook of a cancelled migration and a Begin
  from a stale base are refused; prepared again, the migration takes
  new tree ids and activates. A preparation a cancel made stale, its
  version and digest still the store's, never activates nor builds
  nor maintains: an instant one prepared before another was begun and
  cancelled, and one begun again after a cancel. A failed migration's
  hook keeps nothing, so client writes commit past the pending
  trigram cap. A program writes no table whose check, or foreign key
  as child or parent, the new schema drops, and writes one it keeps
  whole. Two rows swapping a unique key in one transaction, a row
  false for a check between two writes, and a key taken then left
  fail nothing, the index ending as the reference's; a duplicate the
  transaction leaves fails it. A cancel refuses a record whose
  `first_tree` reaches below the first user tree, into the active
  schema's trees or past `next_tree`, and a pass row of another key's
  shape, dropping nothing. A store cut at each write and sync of
  the steps, the program and the activation and crashed (kept,
  dropped, garbage) reopens pending and resumes, or at the new
  version; either way the store is the reference's, the program ran
  once and the ledger holds its digest. The program's refusals change
  nothing. A step stops where the next row's worst case passes its
  visits, operations or log, reads nothing one row short, and takes
  more than 100 rows at the engine's bounds. Steps, the hook, merges
  and the program run after spending the builder and executor's shared
  setup allowance, with plain reservations also refused.
  Verified red: a write at the cursor left to the pass, rows above it
  maintained too, the unique probe off, an activation not waiting for
  `built`, a program command not counted, an activation not holding
  `next_tree` or the record's `first_tree`, the hook of a failed
  migration maintaining, a lost check or foreign key (as child or as
  parent) not freezing its table, verdicts judged at each write, a
  row deleting another's unique entry, a cancel trusting the
  record's `first_tree`, and a pass row's key read by prefix each
  fail these.
- **Wire**: every frame kind and every value type round-trips at its
  edges (empty and full text, the integer bounds, arrays of one
  element and of their bound, a body at 262,140 bytes and one over);
  each decoding rule refuses a case of its own, by error; seeded
  random bytes and single-byte mutations of valid frames never panic,
  and every frame a decoder accepts encodes back to its own bytes.
  The client against a scripted server: an answer its request does
  not take, a page past 65,536 rows or miscounted, a result not of the
  commands called each close it; every row of the classification
  table on a first send and a resend, including a write that fails
  part way (not sent) and a read that fails (unknown); a request that
  does not encode sends nothing; once made, it reserves nothing.
  The client against a test dispatcher over the executor and the
  engine, on an in-memory connection: `Hello` with another digest is
  `SchemaChanged`; queries paged to their end give the reference's
  rows, a continuation outlives its connection, and one altered in a
  byte or carried to other arguments aborts `Invalid`; transactions
  commit and abort as the reference does; an answer lost after its
  `Txn` resolves `Committed` and its resend is answered from the
  receipt; a request lost unread resolves `Absent` and its resend
  `Abandoned`; after an activation commits, the old connection's
  query and transaction and a new `Hello` with the old digest are
  `SchemaChanged`; and the steady state reserves nothing on the
  client.
  That dispatcher answers through the serving process's own mapping
  (`server::answer`).
- **Server**: role sockets admit only their group; a role cannot call an
  ungranted statement; slot quotas, deadlines and idle limits hold. As
  built (`td-db-server/tests/process.rs`) the binary is created, served
  and stopped in a temporary directory and reached by the client over
  its sockets: each role socket and directory carries its group and
  modes, and `check_server_socket` accepts it, the admin's
  `check_private_socket`; `Hello`, paged queries, transactions, a
  connection lost after its `Txn` resolved `Committed`, `Wait` woken by
  a notifying commit, a blob uploaded, linked, and read only inside a
  snapshot that returned it; a role refused an ungranted command, a role
  the schema does not declare refused, another digest `SchemaChanged`; a
  role past its quota and a third admin given one `Busy` and closed; an
  idle connection closed; a migration prepared over two frames, begun,
  built while a client writes, refused until done, activated, the writer
  then `SchemaChanged` and every row it wrote found through the new
  index; a store created without a schema taking its first online; an
  orderly stop and restart, a second server refused the lock, and a
  `SIGKILL` to the recorded pid recovering every acknowledged write;
  both admin slots' checkpoints queued together, each answered, under a
  writing client, and the stop after; a request longer than the idle
  limit leaving its connection open; an upload short of blocks, one that
  awaits a checkpoint a snapshot keeps from helping, one that finds its
  room in too many pieces, and transactions of rows until the store has
  grown twice, each sent once and granted by the growth it starts; one
  refused, not held, once the filesystem refuses the growth or when it
  exceeds the maximum; uploads refused a role with no blob
  command, and held to a connection's and a role's share, returned by a
  linking commit or a close, the upload deadline held to the
  configuration's, and a snapshot's blob read refused past its age; a
  run directory others may write refused by its path, a failed bind
  leaving no socket, a dropped role's socket removed; and the command
  line's refusals. The run directories live under a short private parent
  (`XDG_RUNTIME_DIR` or `HOME`), so socket paths fit and have no
  world-writable ancestor wherever the checkout is. In process
  (`src/tests/server.rs`), a builder made to fail after its `Begin`
  commits: the begin is cancelled and writes go on; an abandoned and a
  refused `Prepare` leave nothing behind; and a restart that cannot
  resume its pending migration reports it failed and lets the admin
  cancel it from the store's record. Uploads into a trigram index on a
  blob column (`src/tests/uploads.rs`), the store read back after the
  stop: a body is found by its own words alone and its pending parts
  are its bytes' set, none `overflow`; a short word cut at every
  offset, and a byte a frame, is found each time; an empty body is one
  empty part 0, found only by a term under 3 bytes, a body of 65,536
  distinct trigrams 69 parts of its set, and one of 65,537 `overflow`;
  a 64 MiB body of words, the default largest, carries its set; with
  one set for the role, an upload abandoned by a close, one refused at
  its end and a ticket expired unlinked each give it back, the next
  upload still indexed; and 336 rows merged in slices, one updated and
  one deleted, are found exactly before and after the merges that
  follow; a ticket uploaded under a schema with no blob trigram index
  and linked, on the same connection, after one adds an index is
  `overflow`, every search's candidate, while one uploaded after is its
  words', and the same body uploaded again after replaces its earlier
  ticket, its row indexed. The schema compiler refuses a blob's trigram scope of any
  column outside the primary key. The extraction alone (`server::tset`) is the reference's set
  at every cut of a word, for random bytes in random frames, 16 MiB of
  words, and de Bruijn bytes whose 65,536 windows fill the set in
  pieces near and at its bound, one more overflowing and giving its
  buffer back before the set is dropped. Two UIDs need a second account, so
  role separation by group is checked as the sockets' owners, groups and
  modes. The btrfs flag is checked against the kernel on the test's own
  filesystem: set on a new file, required at open, refused on a file
  with bytes; and the raw module is pinned at the source.
- **Backup and verify** (section 17): over simulated stores
  (`td-db/src/tests/backup.rs`), verify finds a healthy store clean,
  every block reached once and counted, and finds each damage alone: a
  byte of a leaf (the page, and its tree's counts), a free block marked
  used with its page and index resealed, a byte of a blob's second
  chunk; a hold keeps its checkpoint's image byte for byte while the
  writer rewrites every row over six checkpoints and drops a blob, and
  past its limit is revoked and its blocks reused; a backup produced a
  piece at a time while the writer commits and checkpoints restores to
  the held state, rows and receipt digest, barrier set and new epoch,
  verify clean; and the stream is refused for a flipped byte in a block,
  a head and a link, a dropped, swapped or repeated frame, a truncated
  or missing trailer and bytes after it, a refused restore leaving no
  superblock; a stream edited and rechained whole is refused too, for a
  trailer with bytes past its fields, every run gone or one run gone
  with the counts redone; a `--size` under the source's is refused
  before anything is written. Under a hold, a store over three quarters
  full with one commit pinned has no checkpoint due once one ran; two
  thousand small commits checkpoint for the cache, not each, maintain
  each turn, meet no `Busy`, and space pressure revokes the hold, for
  space, after which its blocks are reclaimed; a stop 40 reads into
  the blobs walk ends verify within a chunk; the log is judged as an
  open judges it without a write: empty, two entries to replay, a torn
  last entry, a damaged first entry before a valid one, an unreadable
  copy beside an empty one, and empty again once an open replayed it;
  every lost superblock copy, of either pair, is a finding; and what a
  pin keeps is seen in the queue and in each bulk generation alike. In
  the executor
  (`src/exec/tests/audit.rs`), td-mta's
  store with blobs, trigram documents and rows of two formats after a
  migration audits clean, and its backup, taken while the writer goes
  on, restores to the same state digest, audit and receipt digest; the
  state digest is unmoved by a checkpoint, by a row rewritten in a newer
  format with its values, and by another insertion order's pages, and
  moved by a value, a row, and a blob's references; and audit finds a
  missing index entry, an extra one, an orphan and a reference count,
  and a row that does not decode fails the state digest. In process:
  the offline verify of a stopped store, and of one with a byte flipped
  in a table's leaf, reports and leaves the file byte for byte as it
  was; one flipped in the directory's root is a physical finding with
  no schema pass after it, and a lost copy of the current superblock a
  finding; a backup reader stalled while writes fill the store has its hold
  revoked for space, every write committing, the stream ending
  `revoked: space`; a backup taken by the command line while a client writes
  holds exactly the rows committed at its checkpoint, restored to a
  larger file and served behind the barrier until the admin clears it,
  durably; the online verify of a quiet store and the offline verify of
  its restored backup agree on commit, state and receipts; the restored
  file passes the no-copy-on-write check; a flipped byte, a dropped
  frame, reordered frames and a truncated trailer are refused by
  `verify-backup` and by `restore`, which leaves no file; and a reader
  stalled past a short `backup-max-ms` ends refused, `Stats` then
  showing no hold.
- **Log archive and recovery** (section 17). Over simulated stores
  (`td-db/src/tests/archive.rs`): an archived store's ring fills with
  what it has not copied, checkpoints freeing none of it, until a write
  is `Busy("log full")`, every entry since the archived LSN still
  reading; a checkpoint that frees none of it leaves the refused write
  waiting, and a small archive step after it makes a checkpoint due
  that frees the ring; a ring full to its last sector behind an archive
  that lags its checkpoint opens, and the offline log check agrees,
  with one copy of the oldest entry not copied unreadable, pass one
  bounded from the archived LSN; `set_archive(true)` on an archived
  store is refused with its place kept, and one whose checkpoint fails,
  or on a failed engine, leaves the archiver's place as it was; without
  the flag the ring keeps
  nothing; the flag changes only by `set_archive`, a checkpoint
  keeping it; entries replayed in order give the primary's logical
  state and log end with no sync until the checkpoint, and a store
  whose own log is archived replays none; a replayed group that would
  leave less than a checkpoint's room is refused `Space` and undone
  whole, and one that leaves exactly it replays; a long archive of
  updates replayed with no checkpoint between entries refuses an entry
  for that room and replays it after a checkpoint, every entry leaving
  the room and the replica reaching the primary's state; an archived
  LSN off a sector is refused and moves nothing; the ring read for the
  archive reads nothing at or past the durable end of the state it is
  given, an entry written after that state was taken nor one the end
  cuts short, and reads the entry within it; a link without its
  blob's bytes applies nothing; a group a primary of 4,096 frames
  committed is `Busy("cache")` in 256 frames, unchanged, and applies
  in 1,024; a
  blob replayed needs only a checkpoint's room; a segment reads back,
  and a damaged header, a flipped byte, swapped or dropped entries, an
  empty segment, a seal of other contents, bytes after it and a cut
  anywhere are refused; a seal of no entries or off a sector does not
  decode, and one ends its segment only at the length, commits and
  clock its header and size say, over at least one entry, a sector or
  more each, and whole sectors; boundary places and a wrapping LSN are
  refused; a segment's header carries format 1, and one re-sealed
  with another does not decode; the header reads back and refuses
  damage; the names round trip. The superblock's `archived_lsn` is
  written zero without the flag whatever the caller holds; a copy
  that verifies with it otherwise, or with a byte from 224 on not
  zero, is `Corrupt` and refuses the open rather than fall back to
  the older pair, while such a byte changed without its checksum
  leaves no copy, as does a misplaced copy whatever else it holds,
  while an unknown format refuses whatever slot it names; flag bit 1
  is refused like any unknown bit, `Format` in a copy and `Invalid`
  in a checkpoint; every bit of a copy, flipped and checksummed
  again, is refused or decodes as another superblock; with the flag,
  an archived LSN outside the checkpoint's log is refused, as is one
  behind the last while the flag stays, and not once it is cleared; a
  `log_lsn` off a sector or without a ring and a sector below 2^64
  does not decode, the last that leaves that room does, and no
  checkpoint writes one (`superblock.rs`, `store.rs`); the log's scan,
  given such a superblock directly, neither wraps nor panics; a wait
  for the log's end outlasts notifications of anything else and ends
  at once for the end passing or another life (`db.rs`). In process
  (`td-db-server/src/tests`): an upload's bytes are its `blob-` file
  the moment its ticket is answered, and
  one whose copy fails is `Busy`, links nothing, leaves no file and
  the store verifies; a stalled archive's ring refuses writes `Busy`
  once full, and they go on once it copies, the archive holding every
  commit; the temporaries a crash leaves, and only they, are removed;
  a header replaced over a crash's temporary reads; an upload's copy
  over a whole one keeps its inode, again and again, each syncing the
  directory before its ticket, and over one damaged, at another length
  or the same, replaces it; an upload's
  copy whose sync, injected after the copy is taken, or whose
  publication fails, and a header whose rename fails, leave no
  temporary; the history's lock is made 0600 when missing and opened
  as it is, its bytes kept, refuses one alone while held shared, is
  refused as not the user's file when a symlink or a directory, and
  one the user cannot open is an I/O error; a seal that
  does not end its segment by length, commits or clock is refused
  where the archiver and a prune find the end; an empty path, the
  root, a NUL, a `.` or `..` and an empty component (a trailing or
  doubled slash) are not plain, make no name, and are refused in the
  configuration, a link's name with a trailing slash among them, as is
  a 0755 `DIR`; `DIR` is absolute, at most 512 bytes, under which the
  longest blob name fits, and one word: a space, a tab, a `#`, a
  newline, a control character or bytes not UTF-8 in it are refused
  by `archive-enable`'s check and by the configuration alike; a hook
  armed or a directory watched when an assertion fails is reset as it
  unwinds, and a failed assertion while served stops the server and
  the store serves again; the failure hooks act on the archive a test
  watches alone, every one armed while another is watched leaving a
  server of its own archive to upload, copy and stop as if none were
  and none taken, and every test that serves or arms one holds one
  lock; recovery grows its cache
  for `Busy("cache")` and `Busy("cache table")` alone; `remove_own`
  reports a name it cannot look at, other than a missing one, and so
  do a prune's look for `running` and a recovery's for a header in the
  directory given it; a failed
  directory sync after a segment's rename is retried and the archiver
  goes on, the stop draining and the archive verifying whole; an
  enable again over its own header syncs the epoch directory; an
  upload open when the server stops, orderly or failed with its
  generation ended first, has its unfinished copy removed with the
  epoch directory's lock still held, and at an orderly stop before the
  archiver drains, its connection's thread held between its loads of
  the generation's end and the server's state as the stop comes;
  `verify-archive` whose report is
  lost reads no blob past the header's line, nor one past the blob
  finding it could not write; the
  place check holds a backup at the archive's start, with and without
  segments, within a segment and across a boundary, to the commit and
  chain of the entry ending there, that entry's clock (or the segment
  header's) not past the backup's and the next one's not behind; a
  prune's links, at a limit of three, refuse only a new id past it,
  never a duplicate, and sort no more for duplicates once sorted; the
  budgets hold
  1,048,576 segments and links; and the budget is section 10's. As
  processes (`tests/process.rs`): a store archived while clients
  write, stopped and restarted between, recovers from its backup to a
  commit, a time and the end, each with the state, receipts and commit
  the online verify reported there, from the epoch directory or its
  parent; a commit past the archive and one before the backup are
  refused, the backup's own commit recovers the backup; a flipped
  byte, a truncated segment, one without its seal, a missing segment,
  a missing or damaged blob, and a segment of another epoch or store,
  re-sealed or another archive's file under its name, are each
  refused by `verify-archive` and by `recover`, which leaves nothing,
  another store's or epoch's segment `verify-archive`'s one finding,
  the archive's next segment not held to its end; a truncated segment
  and one without its seal, the segment linking a blob, count, in
  `verify-archive`'s summary, the entries and links a missing one does,
  and one without its seal whose blob is gone too counts the blob's
  finding with its own; a missing segment after the
  backup, replayed to the end, is said as a segment missing;
  `serve` refuses a configured archive the store does not have and an
  archived store configured without one, `archive-enable` and
  `archive-disable` refuse a served store, a second enable and a second
  history of the epoch, a disabled store keeps its archive, and a
  restore of an archived store's backup serves without one; a server
  killed mid-write leaves `seg.tmp`, an upload's temporary and
  `running`, a prune is refused, the next start removes them and goes
  on with no gap, and recovery reaches the last commit; a prune keeps
  the segments from the later backup's on and the one blob linked
  after it, refuses while served, recovers from that backup and not the
  earlier, and the removed files put back, as a crash after the header
  leaves them, verify and recover, a prune again removes them, and a
  server goes on from it; a segment missing just after the backup's
  place, or further after, refuses a prune with the archive unchanged
  and `verify-archive` still failing, as does an epoch directory others
  can read; so does one missing before the backup's place, the
  archive's first segment there or not, named as before the backup,
  and so with every segment to the place's own missing, and with the
  place's and the one before it missing; a recovery with every
  segment before the backup's gone recovers the state the whole
  archive does, and is refused, making nothing, while `prune.lock` is
  held alone or is a symlink, but not while the directory's lock, a
  server's, is held; a prune is refused, changing nothing, while
  `prune.lock` is held shared; `archive-enable` admits and keeps a
  `prune.lock` file and refuses a symlink under its name, the store
  unarchived; recoveries beside a server that keeps committing and
  uploading, one blob they read uploaded again and again, one to the
  commit the online verify reported with its state, one to the end
  naming the end it listed, make `prune.lock` empty and 0600, and the
  latter has the state a recovery to its commit has once the server
  stops, from the epoch directory made 0500 too; a recovery that stops
  before a last segment of another store's names no end from it;
  `recover` given `--to` and `prune-archive` given `--to-commit` exit 2
  and change nothing, and a unit test holds every command to the
  flags its usage lines name; a backup of a fork, at the LSN where a
  segment of the
  archive's history begins, is refused even to its own commit; a
  server refuses an archive whose end's clock is past its log's;
  `archive-enable` refuses a link's name with a trailing slash, an
  empty path, a 0755 directory, a relative path to a private one, one
  past 512 bytes and one with a space, making nothing, goes on at the
  same place over its own header, removing a crash's `archive.tmp` beside
  it and refused, the store unarchived and nothing changed, by a
  directory under that name, is refused while a server holds the epoch
  directory, and after commits made unarchived is refused over a
  directory holding only the header, which stays as it was; with
  standard output on `/dev/full`, enable and disable exit 1 having
  done their work, a prune stops once its start moved and a prune
  again finishes it, and a recovery exits 1 leaving nothing, saying
  so; a start
  refused for a missing segment leaves the crash's temporaries, one
  whose `running` is a directory is refused, and a start after removes
  them; a directory under a linked blob's name is a finding against
  that blob, every segment still read whole; `verify-archive` and
  `recover` in either form refuse a link to an archive directory and a
  0755 one; a backup at the archive's start whose clock is behind the
  start's is refused by `prune-archive` and `recover`, with no segment
  and with segments after it, a millisecond behind, the segments still
  verifying whole; a server whose
  `running` mark became a directory exits 1 at the stop; and
  a group of two transactions of 4,096
  updates on leaves of their own, from a primary of 32,768 frames,
  recovers in a grown cache to the primary's state; such a group
  again, the server killed before a checkpoint, is recovered in a grown
  cache by `archive-disable` and by `verify --store` on a copy.
- **Export and import** (section 17): the framing
  (`td-db/src/tests/export.rs`) reads back as written, two tables, a
  ledger row and blobs past a data frame and past an index frame, each
  found by the index; every byte flipped, every prefix, a byte after the
  trailer, each frame dropped and each pair swapped with the chain
  rewritten, each trailer count changed, a header state or schema digest
  changed, a row that does not decode and a blob's byte changed are
  refused, as are what a writer never writes: rows split where they fit
  one frame, a blob counting a reference no row makes or none, a row
  naming a blob the export lacks, a formats frame out of shape, a source
  past 1 MiB, a table of a store without a schema, an index frame of
  4,097 entries, a source in pieces short of a whole body but the last,
  and a lookup past the last frame number; a column's format asked past
  any is none; and 2,000 seeded mutations return without a panic. In the
  executor (`src/exec/tests/export.rs`), td-mta's store with blobs, a
  trigram index and rows of two formats after a migration exports with
  its audit's state digest, the same bytes again past a checkpoint and
  from a hold, and imports into its version, with a clock far behind the
  export's, to the same state digest and audit, a new epoch, the store
  id, the export's `now_ms` as its floor, the barrier set, no receipts
  and the old epoch's operation `Forgotten`; a later version with a
  dropped column, a nullable and a defaulted column added and an index
  added takes it with `--drop`, the new columns their null and default,
  and verifies clean, and refuses it without the drop, with a drop of a
  kept column or of nothing; a later check, unique index or narrower
  column the data violates is refused naming the table, the row and why,
  another type or a new column with no value naming the column, and
  through the command's path leaves no file under either name; 600
  accounts and 120 blobs import in bounded batches to the same state; a
  3,900-byte row under a 200-byte defaulted column added instantly
  imports into its version in its own row format; 200 rows of 3 KiB load
  into a 1 MiB log, a batch past its ring halved, one past what is left
  of it checkpointed; an imported store's blobs keep the trigram sets
  their uploads gave them, td-mta's bodies searched to the same rows
  with no `overflow` row and the index's trees the source's, and 58
  bodies, one of exactly 65,536 trigrams and one past them, imported
  into an 8 MiB and a 1 MiB log, whose batches halve, give the source's
  trees, the one past the bound alone `overflow`; an export of 300
  bodies at a version without a trigram index, imported into one with it
  on the blob column, indexes every body by its set, merged past 256
  pending; a table with the index then one whose blob column has none
  extract sets for the first's blobs alone, one body two of its rows
  name uploaded once and found by both; the export's digest asks
  whether to go on before its first byte, and stops; an export whose
  table frame omits a declared column, whose header's version is not its
  source's, whose ledger row does not decode or whose last ledger row
  names another source or a program its source does not declare is
  refused by the export's check and the import; an import running
  elsewhere is refused;
  a file at the temporary name with no lock beside it, held locked or
  not, is named and left as found, and the import is made once it is
  removed; an existing store is refused, and a damaged export refused
  before anything is made; with the imports' lock held, another import's
  file is left alone, and with it released both are named and left as
  found; the export as the import's own file is refused before anything
  is removed; a file put in place of the import's is never published;
  once linked, through the import, the temporary name and then the lock
  are removed before the directory's sync, a failed removal of either
  refusing saying the store is published, said once and still true once
  the import ends, and a store name naming another file after the link
  is said, left, synced and refused as linked, the temporary name and
  lock left with it; a lock left beside an existing store is named by
  the next import's refusal and left, and one held there refuses it as
  running; a store spelled as a directory (`new/`, `new/.`, `sub/..`),
  or with a directory past `PATH_MAX`, is refused with nothing made; the
  export's blob index asks whether to go on before each entry; a
  keepalive goes on while the writer holds the slot, the stream taken
  before the request is queued, so a writer that takes the slot at once
  does not stop it, its frames whole and before the answer, never holds
  up the post, and one that fails shuts the stream down; an answer
  posted by a writer that then ends is taken, never answered `Busy`; a
  row past the inline bound imports into overflow pages and audits
  clean; a `--drop` of a store without a schema is refused; and a
  target of an older version, one that does not validate and a drop of
  nothing are refused in a directory where nothing can be made; a
  version whose migration program ran imports into that version, the
  program not run again, to the export's state digest, a clean audit and
  a ledger row with its program's digest, and into a later version
  keeping it, while `Prepared::first` still refuses it, and one into a
  later version with a program of its own is refused, saying to import
  and then migrate online; a history the target cannot read, a nullable
  column added made required with no default, loads in the current
  layout and takes an ordinary insert into a populated and an empty
  table, as does a nullable column added ahead of an older one; a row of
  the largest key and row value, the value a default, exports and
  imports; a store is published only in a directory no other user can
  change, resolved: a private one inside one anyone can write, named
  through a link, is refused, and a private one named through a link in
  one anyone can write is taken; the schema's file at either of the
  import's names, and a store, an empty file of another mode or one just
  as an import makes its lock at the lock's, are refused and left whole;
  and the store's other name and the lock a crash after the link left
  are named and left by the next import, which, the lock removed,
  removes the other name, the store's own file, and refuses, any other
  file there left as found. In process: an export by the command line
  while a client writes holds exactly the rows committed at its commit,
  passes `verify-export` with the state and SHA-256 it reported, is the
  same bytes when taken twice quiet, agrees with the online verify and
  the offline export, and imports to that state, served behind the
  barrier under a new epoch with those rows once cleared; a flipped
  byte, a dropped frame, reordered frames, a truncated trailer and a
  changed header state are refused by `verify-export` and `import`,
  which leaves no file, and a relative store under a current directory
  its group can write is refused, and imported once it is private; and
  an import killed once its file exists leaves that file, its lock and
  no store, the next import naming both and leaving them, and once they
  are removed importing and verifying to the export's state; an offline
  export of a killed store it cannot open to recover leaves no `--out`;
  and of two backups sent at once one is held, the other refused with
  one checkpoint between them, and a backup, export or verify asked
  while it streams is refused without another.

### Soak

`simulate::run(&Config { seed, steps }, &Budget)` is one run: the seed
alone determines it, and it returns a `Summary` of what it did or a
`Failure` naming the oracle, the seed, the step and the replay command.
The run's own memory (the model, the workload's batch, the digests' and
checks' scratch) is the caller's budget; `td-db-sim` gives each run
`RUN_BUDGET` (512 MiB). The simulated disk, 4 to 12 MiB, owns its
allowance as above. The cache, reader tables and engine scratch use
the run's reservation allowance.

A run draws its plan from the seed: the store and log sizes (a 1 or 2
MiB ring), a cache of up to 255 frames above the engine's minimum, the
workload's shape (trees, key count, alphabet and padding, value sizes,
how often a value is large, up to 64 KiB in overflow pages, at most one
such a transaction to stay within a 1 MiB ring, ops and transactions
per group, drops, blobs
up to 200 KiB), and how often faults strike. Each of `steps` steps then,
seeded, does one of: a group of one to several transactions over up to
eight user trees (puts, deletes, tree creates and drops, blob uploads
and removals, growing and shrinking in phases so pages split and merge
and a dropped tree's blocks are reclaimed and reused), sent with a fault
armed or not; a checkpoint; a restart, clean or by crash; queries (point
gets, ranges both ways from a random start in small cursor steps, blob
reads whole and in pieces, some under read errors); a snapshot pinned
and later released against the model it was taken at; the clock moved on
or back; or damage the design tolerates (rot in one log copy, or in one
copy of a superblock pair). Armed faults are a failed sync, now or after
some more, failed or short writes, or the power cut after some writes;
lost and misdirected writes are past tolerance and come only in the
damaged phase. A crash decides every unsynced unit by one of: each drawn
alone, all kept, all dropped, all garbage, or a prefix of the write
order kept with the write at its edge torn. An open may itself be cut
part way, up to three times in a row, and crashed again; or, before the
damaged phase, up to three times in a row and never right after a cut
open, meet one scheduled read error among its first 16 reads (its
superblocks', free set's and directory's), refuse, and be retried: a
cut may leave the live superblock pair one copy, and that copy unread
is a second fault (no two faults past section 7's tolerance are drawn
together).

The oracles above hold throughout. After every group the content digest
and an order-free digest equal the model's. After every recovery: the
commit is at or after the last acknowledged one and at most the call in
flight's, whose transactions found by their receipts join the model; the
receipts agree with the transactions; the digests match; `verify`
passes; nothing is reserved; and no unit was written twice between syncs
by one process. An error is excused only when it is what a transient
fault the run injected since the step or open began makes the engine
answer, by the storage's counts: an I/O error of the kind the simulation
reports (`Os` or `Injected`, or `Short` for a write) of a read, write or
sync one failed, an injected one with the power off, or `Failed` once a
write or sync failed or the power went; a flaky open only by the `Os`
read error its scheduled failure caused. A read of a unit damaged for
good is never excused: past tolerance it is a refusal. Any other error
breaks an oracle. An open, checkpoint, upload or group that answers `Ok`,
or a checkpoint or upload refused `Space` or `Busy` with the store
running, after a write or sync failed or the power went since the step
began breaks the engine oracle: those are fatal (section 7). A checkpoint
refused `Space` or `Busy` lets the held snapshots go and the run take
its next step; the gate holds such refusals to a tenth of a run's steps.
Half of all runs end in a damaged phase past tolerance: a live tree's
root or other grid blocks rot or fail their reads, both copies of the
live superblock pair rot, or writes fail, misdirect and get lost at
random. There every answer is `Corrupt`, a refusal, or the model's at
some commit, never another; the summary says whether the store answered
or refused, a transaction rejected `Corrupt` included. There a failure
of the model, query, durability, receipt or structure oracle is named
the damage oracle's.

`td-db-sim`, a std-only binary of the crate:

```text
td-db-sim --seed N [--steps N]
td-db-sim --soak [--runs N | --seconds S] [--from SEED] [--steps N]
```

`--seed` replays one run and prints its summary. `--soak` runs seeds
`from`, `from + 1`, ... (`from` the clock's when not given) until the
runs or seconds are done, or for ever, printing progress every 10 s
and a summary line; at the first failure it prints the failure, the
failing seed and the command that replays it, and exits 1. A usage
error exits 2. Runs are sequential in one process, so a soak's memory
is one run's, well under run-capped's data limit.

The gate runs 18 fixed seeds of 400 steps, in three tests of six that
each must meet crashes and recovery cuts, failed syncs, writes and
power, tolerated damage, a wrapped ring, splits, merges, blobs and a
damaged phase; and four fresh seeds from the clock each gate run, each
printed before it runs and named with its replay command if it fails.
A fresh seed that fails is a finding to triage, not a flake: the seed
replays it.

## 20. Benchmarks and unsafe surfaces

`td-db-bench` (std `Instant`, no external harness) reports medians and
tails for:

- node search: binary search over full keys, the head-count loop, at
  16 to 500 keys per node; key comparison at 16, 32, 64 and 1,120 bytes;
- H128 of a block by td-primitives' runtime-chosen path (SHA-NI where
  the CPU has it), against a software CRC32C reference; sealing cost
  per group;
- trigram extraction (MiB/s), a text's by the writer and an upload's by
  its connection; intersection of sorted `u32` lists by merge,
  galloping and block, across length ratios;
- commit latency and throughput against group size; device sync
  latency; writer stall from cache misses; the cache's hit path, per
  get, for a program of 4,096 cached gets that aborts (the writer's)
  and for 4,096 gets through a snapshot's reader as a query's page
  reads, its age judged once, the tree's root read once and each value
  copied into a reused buffer (a reader's), each pass after an untimed
  warming one and refused should it read storage;
- td-mta shapes: receive one 75 KiB message (blob and its trigram
  set, a dozen rows, receipt); a 128-row keyset page; a body read of
  eight 64 KiB chunks; a 256-row flag update; route claim and
  heartbeat; substring search over 33,000 rows, and over the received
  bodies; 256 readers against a steady writer;
- recovery time against log volume; checkpoint, backup and export
  throughput; resident memory against the section 10 formula;
- a growth's fill (section 3) against its largest slice, 1 to 32 MiB,
  written and synced and as paced (section 16, "Growth"), and a writer pass,
  the growth's step and a one-put group, with no fill and beside a
  paced fill at slices of up to 1, 8 and 32 MiB. They set the largest at
  8 MiB: a slice costs a sync, so on the reference machine (btrfs,
  NVMe) 1 MiB slices fill at 90 MiB/s written, 45 paced, and double a
  pass's median; 8 MiB fills at 400 MiB/s, 210 paced, with the median
  pass unchanged and its p99 38 ms against 10 with no fill; 32 MiB
  gains 1.7 times the paced rate for a p99 of 113 ms. Each case beside
  a fill runs at least 64 slices: 190 passes at 8 MiB, 627 at 32;
- the checkpoint that publishes a growth, against the increment
  (`MIN_GROW`, 128 MiB) and the maximum (64 GiB, 1 TiB);
- the ceiling (`scale`): the free set of a 1 TiB store on a sparse
  file, 2^27 blocks: persisting every page and syncing, loading it,
  an upload's search from the top of a bitmap whose one free block is
  at the bottom, and of one whose every second block is free, page
  allocation on a nearly full bitmap, and a
  reclaim that closes a bulk generation and frees it; the release
  queue under one hold across checkpoints that change every bitmap
  page; and an engine's open of a 16 MiB store for maxima up to 1 TiB,
  with the process's data segment and resident memory while it is open
  against section 10's bitmaps.

Targets, each on its cases' median, as measured below and as
`td-db-bench` checks them (its `TARGETS`, printed in each run's
header):

| Target | Cases | Under |
|---|---|---|
| a commit, beside its one device sync | `commit/group of 1, beside its sync` | 1 ms |
| a cached point query, over the socket | `mta/cached point query` | 50 µs |
| a search answered in one page | `mta/search`, one page (330 hits, none) | 20 ms |
| a search of 3,300 hits, five pages | `mta/search`, more than one page | 25 ms |
| recovery of a full default ring | `recovery/scattered rows`, `recovery/clustered rows`, `recovery/large values`, a full default ring | 10 s |

PostgreSQL's GIN path measures 154 to 168 ms for the search.

### As built

`td-db-bench` is the binary `td-db-server/src/bin/td-db-bench.rs`; its
body is the library's `bench` module, so it reaches the crate's own
trigram extraction and posting intersections (re-exported `pub(crate)`
from `exec`), an upload's set as a connection extracts it (`server`'s
`Sets`), and its store-file helpers, and td-db's engine through its
public API. The `mta` group starts a real `td-db-server serve` process
on a store in the run's directory and drives it over its Unix sockets
with td-db-client. Its schema is a small td-mta-like one in the module
(accounts, messages with a body blob under a trigram index, mailbox
members keyed by `(account, mailbox, uid)`, addresses, a `text(1024)`
column under a trigram index, changes and routes), not td-mta's own.

```text
cargo build --release --manifest-path td-db-server/Cargo.toml
td-db-server/target/release/td-db-bench all --dir DIR
td-db-server/target/release/td-db-bench node trigram --quick
```

Groups are `node`, `checksum`, `trigram`, `commit`, `recovery`,
`grow`, `scale` and `mta`, or `all`; `--quick` runs each case once or a few times at small
sizes. Each case prints its samples, median, p99 and, from 1,000
samples, p99.9, then a note; a case with a target says `met` or
`MISSED`, and a miss is never a failure. The header names the CPU, the
governor, SHA-NI, the clock source and the cost of a clock read, the
store's file system and whether store files are no-copy-on-write. Exit
status is 0 for a completed run, 1 when a store, the server or a check
of a result fails, 2 for a usage error. Stores live in a `td_fs::TempDir`
under `--dir`, removed on return and on unwinding; the directory must
be short enough for the server's longest socket path, its admin
socket's (107 bytes). A full run
takes about 15 minutes and 600 MiB of disk; the server's data segment
peaked at 630 MiB with 260 connections, inside run-capped's limit. The
gate runs `all --quick` once (`td-db-server/tests/bench.rs`, about 7 s
in a debug build), checking that every case reports, never a timing;
the reader crowd stops only once every reader and the writer has
completed an operation, so a loaded gate cannot leave one empty.

Recovery is measured by filling the ring to each volume with no
checkpoint and dropping the engine, as a crash would, then timing
`Engine::open`; the full-ring figure extends the slope of the two
largest volumes to the default 128 MiB, or the largest volume's own
rate where that slope does not rise. The `mta` load inserts 33,000
rows of 48 random words (about 310 bytes in the `text(1024)` column)
64 to a transaction, timing each transaction, and waits for merges to
settle: until the writer's step counter stays still for four times the
longest gap between its steps, at least a second, or 600 s, which is
reported as not settled. Each later shape runs on a quiet writer.
A received body is 75 KiB of the same words, a rare one in one body
in ten, so that its trigram set is its own, some 6,000 trigrams; the
body read's 512 KiB of random bytes is `overflow`. The body search
times its candidate pages, then reads each candidate's body and
verifies it, untimed. Intersections are named by the ratio of the list
lengths drawn: the short list is drawn 4, 16, 64 and 256 times fewer,
and collisions leave 1:4, 1:14, 1:57 and 1:227.

### Results

One full run, 2026-12-06, on base `bde9b40ca` with this section's
change: AMD Ryzen 7 5700G (16 threads, `powersave`), NVMe under btrfs,
store files no-copy-on-write, clock source `hpet` (a clock read
1.35 µs), the file system 97% full. That run checked the search and
recovery targets against 20 ms and 10 s alone and printed 6 met, 2
missed. It printed the load per row; the table gives it per
transaction, 64 times that. The `commit` rows are a second run of that
group and `mta`, 2026-12-06, on base `ef17e9370` with a transaction
without a deadline reading no clock per call (section 12), on the same
host and clock source; it printed 5 met, 0 missed. The upload set's
row is a third run, of the `trigram` and `mta` groups, 2026-12-06, on
base `cbd7ade0e` with uploads carrying their trigram sets (section 14)
and the bench's received bodies 75 KiB of words under a trigram index,
on the same host and clock source, the file system 70% full; it
printed 4 met, 0 missed.
The `mta` rows are a fourth run, of that group alone, 2026-12-07, on
base `87e880623` with a query's page reading no clock per row (sections
10, 16) and its last rows and `Done` written together, on the same host
and clock source, the file system 92% full; it printed 4 met, 0 missed.
The readers' rows are a fifth run, of that group alone, 2026-12-07, on
base `0b73d69cc` with queries waiting for an executor (section 16), on
the same host and clock source; it printed 4 met, 0 missed, and its
other `mta` medians were within 5% of the fourth run's. The recovery
rows are the first of three runs of that group alone, 2026-12-07, on
base `baabf5055` with replay grouping entries (section 7), on the same
host and clock source, the file system 92% full; each printed 3 met, 0
missed, and their full-ring figures agree within 7%. The load, merge
step and receive rows are a sixth run, of the `mta` group alone,
2026-12-07, on base `b34e2cd97` with merges leaving deleted rows'
numbers to vacuum (section 14), on the same host and clock source, the
file system 92% full; it printed 4 met, 0 missed.

| Case | n | median | p99 | note |
|---|---|---|---|---|
| node: head-count search, 12 B keys, n=16 / 500 | 2000 | 22.4 / 159 ns | 30.0 / 194 ns | full-key search 4.1× / 1.2× slower |
| node: head-count search, 40 B keys, n=16 / 250 | 2000 | 35.7 / 110 ns | 51.6 / 138 ns | full-key search 3.3× / 1.9× slower |
| node: `Key::compare` 16 / 32 / 64 / 1,120 B | 2000 | 13.4 / 23.7 / 40.8 / 636 ns | 24.0 / 38.5 / 62.0 / 700 ns | `[u8]::cmp` 3.2× to 45.7× faster |
| H128 of a block, SHA-NI | 5000 | 4.23 µs | 4.64 µs | 1,849 MiB/s |
| CRC32C of a block, slicing by 8 | 5000 | 3.49 µs | 3.90 µs | 0.83× H128 |
| trigram extraction, rows filled to 1,024 / 65,535 B | 100 | 19.9 / 12.3 MiB/s | | 883 / 6,015 distinct a row |
| trigram: an upload's set, 75 KiB / 16 MiB of words | 100 / 10 | 298 µs / 53.1 ms | 322 µs / 53.6 ms | 246 / 301 MiB/s in 64 KiB frames; 6,084 / 6,698 distinct |
| intersect 88k:88k merge / gallop | 100 | 281 / 624 µs | 293 / 646 µs | `intersect` merges |
| intersect 6k:88k merge / gallop | 100 | 166 / 80.7 µs | 176 / 90.2 µs | `intersect` gallops (ratio 14) |
| intersect 390:88k merge / gallop | 100 | 157 / 10.5 µs | 166 / 15.4 µs | `intersect` gallops |
| commit, group of 1 | 1000 | 8.96 ms | 11.3 ms | sync 8.81 ms, 150 µs beside it |
| commit, group of 64 | 300 | 11.2 ms | 12.6 ms | 5,730 txn/s; 2.40 ms beside the sync, 79 pages sealed |
| device sync, 4 KiB `sync_data` | 1000 | 8.98 ms | 9.27 ms | p99.9 17.7 ms |
| checkpoint, 2,760 pages | 30 | 50.6 ms | 94.3 ms | 426 MiB/s |
| 16 puts, cached / scattered | 500 | 9.38 / 9.78 ms | 12.2 / 11.6 ms | 15.8 misses, 5.4 µs pread + 5.3 µs H128 each |
| recovery, scattered rows, 8 MiB | 1 | 325 ms | | 24.8 MiB/s; 3.80 s for 128 MiB, under 10 s: met |
| recovery, clustered rows, 32 MiB | 1 | 540 ms | | 59.3 MiB/s; 1.94 s for 128 MiB, under 10 s: met |
| recovery, large values, 32 MiB | 1 | 274 ms | | 118 MiB/s; 889 ms for 128 MiB, under 10 s: met |
| mta: load, a transaction of 64 indexed rows | 516 | 403 ms | 540 ms | mean 396 ms; 33,000 rows in 204 s, 6.20 ms a row (161/s); 9,907 `Busy` retries |
| mta: trigram merge step | | 19.9 ms mean | | 275 steps in the settle after the load |
| mta: receive a 75 KiB message | 300 | 20.4 ms | 51.8 ms | its Txn 10.3 ms (p99 41.6 ms), merge steps between; the body's set indexed |
| mta: cached point query | 20000 | 25.8 µs | 35.9 µs | p99.9 57.2 µs |
| mta: 128-row keyset page | 2000 | 106 µs | 159 µs | p99.9 196 µs |
| mta: body read, 8 × 64 KiB | 500 | 815 µs | 1.02 ms | 614 MiB/s |
| mta: 256-row flag update | 300 | 11.9 ms | 17.0 ms | |
| mta: route claim / heartbeat | 1000 | 9.30 / 9.02 ms | 13.0 / 15.0 ms | |
| mta: search, 330 / 3,300 / 0 hits | 200 | 0.70 / 7.14 / 0.097 ms | 0.98 / 9.13 / 0.12 ms | 1 / 5 / 1 pages; under 20 / 25 / 20 ms: met |
| mta: body search of 300 bodies, 30 / 0 hits | 200 | 1.45 / 1.94 ms | 1.93 / 2.50 ms | 31 / 1 candidates, the overflow body the one more |
| mta: 256 readers' point queries | 2606734 | 452 µs | 6.29 ms | 260,668/s; none answered `Busy`; p99.9 9.90 ms |
| mta: the steady writer beside them | 689 | 11.5 ms | 24.2 ms | |
| mta: backup / export | 3 | 153 / 369 ms | | 849 / 96 MiB/s |
| mta: memory after the readers | | 357 MiB resident | | 251 MiB charged of a 442 MiB ceiling |

The ceiling's rows are two runs, 2026-12-09, on base `327623b39` with
the ceiling at 1 TiB, on the same host and clock source, btrfs, store
files no-copy-on-write: the `grow` group's `grow/publish` rows, then
the `scale` group. They keep the ceiling at 1 TiB: a whole-bitmap
pass, at a reclaim that frees a bulk generation, is 2 ms; an upload's
search of a nearly full store 2 ms under the free-set mutex; an open's
share of the size 71 ms; and a hold queues no more than its own
checkpoint's pages.

An upload's search also costs about 12 ns for each free run, and the
writer and other uploads wait for it. The worst is 826 ms (p99 1.04 s),
measured on a slower host than the other rows, for a store made for
that row: 1 TiB of which every second block is free, 2^26 runs, and an
upload that they refuse. In proportion, not measured, it is 52 ms at the
default maximum of 64 GiB, and at 1 TiB with free and used runs of 16
blocks each. The ceiling stands all the same: the search refuses no
commit, only delays it, that store is all single blocks, and a lower
`max-size` bounds the time.

An open of a small store costs the same for any maximum, within the
noise of its recovery checkpoint's syncs. Over the open for the
store's own size, its data segment grows by section 10's bitmaps to
within 80 KiB, 96 MiB for 1 TiB, and its resident memory by none of
them: capacity past the store's size is untouched. Each open is
measured on its last rep, since the first open with large bitmaps
shows the heap earlier cases left resident, which its drop trims.

| Case | n | median | p99 | note |
|---|---|---|---|---|
| grow/publish +8 / +128 MiB, max 64 GiB | 3 | 18.8 / 18.8 ms | 18.9 / 19.1 ms | the publishing checkpoint |
| grow/publish +24 / +128 MiB, max 1 TiB | 3 | 19.2 / 18.3 ms | 19.2 / 20.2 ms | `MIN_GROW` 24 MiB: the size of the maximum costs nothing |
| freeset/1 TiB: persist every page | 10 | 41.0 ms | 46.4 ms | 2,069 pages, 394 MiB/s written and synced |
| freeset/1 TiB: load | 10 | 71.7 ms | 72.6 ms | each page read once and counted |
| freeset/1 TiB: a search, nearly full | 100 | 2.11 ms | 2.15 ms | an upload's search passes 16 MiB of bitmap to the one free block |
| freeset/1 TiB: a search, half free | 10 | 826 ms | 1.04 s | every second block: one pass over 2^26 runs, 12 ns each, refused; 52 ms in proportion at 64 GiB. From a slower host with other work, where the row above took 9.14 ms |
| freeset/1 TiB: alloc_low, nearly full | 20000 | 1.47 µs | 1.96 µs | a free block every 4,096 |
| freeset/1 TiB: reclaim's bulk pass | 10 | 2.40 ms | 2.68 ms | a generation closed, freed and cleared |
| hold/queue, 1 TiB, every page changed | 24 | 23.9 ms | 27.1 ms | a checkpoint's persist and reclaim; under a hold the queue held at most 2,069 releases, `need`, of 65,536 |
| open/free set, a 16 MiB store for 16 MiB / 64 GiB / 128 GiB | 20 | 37.6 / 46.2 / 46.2 ms | 38.2 / 64.2 / 130 ms | bitmaps 1 KiB / 6 / 12 MiB; data +0 / 6,148 / 12,296 KiB, resident +0 / 28 / 28 KiB over the first |
| open/free set, a 16 MiB store for 512 GiB / 1 TiB | 20 | 42.1 / 42.0 ms | 46.3 / 42.6 ms | bitmaps 48 / 96 MiB; data +49,192 / 98,384 KiB, resident +28 / 36 KiB; floor 1,036 / 2,069 blocks |

### Against PostgreSQL

A one-off comparison on the same host, 2026-12-06, measured at
`8f717e067`: PostgreSQL 17.10 configured as td-mta uses it (prepared
statements, a `pg_trgm` GIN index, `shared_buffers` 256MB, a Unix
socket) against the `mta` shapes as they then were, medians of three
runs each.

| Shape | td-db | PostgreSQL |
|---|---|---|
| 128-row keyset page | 490 µs | 78 µs |
| substring search, 330 hits, one page | 2.62 ms | 0.30 ms |
| substring search, 3,300 hits | 24.5 ms, five pages | 3.10 ms, one round trip |
| substring search, absent term | 426 µs | 87 µs |
| cached point query | 38 µs | 36 µs |

td-db then spent about 3.8 µs a returned row and PostgreSQL about
0.6 µs, while a single row was at parity: the difference was per row,
not per request. The fourth run's figures above are the same shapes
after the per-row clock readings went (below); PostgreSQL was not run
again.

### What the measurements say

- Commit: met. A one-transaction commit is the device sync plus
  150 µs; a group of 64 adds 2.4 ms, 0.4 ms of it sealing. This host's
  `fdatasync` costs 8.8 ms, so the sync, not the engine, bounds
  latency, and grouping is what buys throughput.
- Point query: met, 25.8 µs median over the socket, 36 µs at p99.
- Search: under 20 ms for a one-page answer (0.70 ms for 330 hits,
  0.10 ms for none) and under 25 ms for 3,300 hits over five pages
  (7.1 ms, p99 9.1 ms), which is the rows' cost, not the
  intersection's.
- Rows: a query's page read the clock twice a row, once to judge its
  deadline and once in each read of its snapshot to judge the age, 262
  readings in a 128-row page, 354 µs of its 491; a search hit took
  three or four, its number's get, its row's get and its deadline,
  1,223 in a page of 330 hits. That was 2.7 µs of the 3.8 µs a row
  cost, the rest the executor (0.6 µs a row: cursor step, key and row
  decode, items, the frame's copy), the frame's write and the client's
  read. A page now judges the age once (section 10) and the deadline at
  every 64th row (section 16), nine readings a page with the socket's;
  a get reads its tree's root from the page's handle, not the
  directory, a quarter of a search's cache lookups; and the last rows
  and `Done` go in one write, so a point query takes seven readings,
  not 16, and one `write` and one `setsockopt` fewer. The page is
  106 µs and the searches 0.70, 7.1 and 0.10 ms, against PostgreSQL's
  78 µs and 0.30, 3.10 and 0.087 ms. Of a hit's cost, the bench's own
  verification of each row, a naive substring scan, is 0.5 µs, which a
  server-side recheck would not show.
- The 3,300-hit search takes five pages because each get charges its
  tree's height against the page's 4,096 storage reads (section 13),
  cached or not: a hit's two gets charge five or six. Counted
  by cache misses alone it would take one page: measured once, 5.0 ms
  instead of 7.0, most of the 2 ms the caller's verification no longer
  waiting between pages, about 40 µs a continuation the server's. That
  bound keeps a page's storage reads, and so its time on a cold cache,
  bounded; a change to it is a change to section 13.
- Recovery: met. Replay was a writer group an entry, so each entry
  copied and sealed every leaf it touched and the next entry's copy of
  the same leaf left that one dead. Of an open replaying 8 MiB of
  scattered rows, 1.44 s timed through the engine, applying the ops
  took 927 ms (300 ms of it writing evicted dead pages back), sealing
  186 ms and the closing checkpoint 290 ms, nearly all of it syncing
  some 330 MiB of dead pages; reading the log took 18 ms. Consecutive
  entries now replay as one group (section 7), each page copied and
  sealed once: a full ring of scattered rows in 3.8 to 4.1 s against
  17.5 to 18.6 s before, clustered rows in 1.9 to 2.0 s against 4.3 to
  4.8 s and large values in 0.88 to 0.90 s against 1.6 to 1.7 s, three
  runs each, so the 10 s target holds for all three. What remains is
  applying the ops, some 1.9 µs a put through the B+tree, pass one's
  reads of both copies and its probe, and the checkpoint's syncs,
  about 40 ms. A full ring is the worst case only: the scattered load
  found a checkpoint due after 0.8 MiB of log.
- Trigram merges bound indexed writes. An insert finding 1,024 rows
  pending is answered `Busy` (section 14's cap), and rows leave pending
  only as a slice of 64 finishes, so the load runs at the merges' rate:
  33,000 rows of 48 random words (about 310 bytes) in 204 s, 161 a
  second, a transaction of 64 taking 403 ms at the median, most of it
  `Busy` retries, about one a merge step. A slice of such rows holds
  some 4,750 distinct trigrams. A rewrite reads only its list's last
  block and count, so every step reaches its whole slice of 256 lists,
  some 19 steps a slice, each logging about 2 MiB of rewritten blocks.
  Measured through the executor and engine without the socket, by a
  probe loading 12,288 such rows with a step after each client
  transaction (from 8,192 on, two runs), a step averaged 18.2 to 21.1
  ms: 9.6 to 10.2 ms of device sync and 8.6 to 10.8 ms the rest, with
  no storage read, the index cached. A rewrite that also read the
  mapping of each number in its list's last block, to drop deleted
  rows', averaged 29.9 to 31.3 ms there (9.4 ms of sync, 20 to 22 ms
  the rest, some 60,000 gets) and loaded 65 to 68 rows a second against
  128 to 153; in the bench, run the same day on the same host, 62 a
  second, its steps 40.7 ms. A receive's transaction may wait behind a
  step: 10.3 ms at the median and 41.6 ms at p99, against 36.2 and 56.4
  ms there.
- Vacuum under deletes. Deleting four rows in five of the probe's
  12,288, 64 a transaction with a maintenance step after each, takes
  120 vacuum steps of 27.7 to 31.4 ms each (9.1 to 9.8 ms of sync, the
  rest some 64,000 mapping gets over 67 blocks), dropping 2.8 million
  of the 3.5 million numbers postings held. The stale count matched a
  census of postings exactly, 198,595 when the deletes ended and 59,179
  after the pass: numbers in blocks the pass had read before their rows
  went, under a quarter of the 767,568 left, so not yet due.
- Clock: on `hpet` a read is a 1.35 µs system call. A vacuum step that
  read it at each call would read it some 65,000 times, 88 ms beside
  its 28 to 31 ms, as a merge step reading it 63,000 times once took
  135 ms and loaded 17 rows a second; a transaction without a deadline
  reads none (section 12). A client transaction still reads it at each
  call: 644 reads, 0.9 ms, in a 64-row load transaction of 13.5 ms,
  fewer in a receive; with commits bound by the sync that does not
  justify a later `Deadline` than its next call.
- What would load faster now is a change to section 16, not a
  constant. Merges leaving deleted rows' numbers to vacuum are built
  (section 14), at the cost of searches reading those numbers until a
  pass. Each step is still its own group, so half its time is a device
  sync: over the probe's rows, eight steps a group, one sync among
  them, measured 93 rows a second with rewrites that read mappings and
  277 with rewrites that do not, the writer then held 70 ms a group.
  Larger slices would carry more than the 3.4 numbers a list's rewrite
  now adds, each rewrite logging its whole last block.
- 256 readers saturate the 16 executors. A query finding none free was
  answered `Busy` at once: in the fourth run 229,000 answered a second
  at a median of 0.81 ms (p99 2.5 ms) and 984,000 refused, 30%, the
  writer's median 13.1 ms and p99 40 ms. Yet an executor is held under
  32 µs by 97% of queries and over 2 ms by 0.35%, at most 16 to 32 ms
  (a page's frame write), so the refused query's wait would have been
  short. Waiting for one, at most 100 ms (section 16), none is
  refused: 261,000 a second at 0.45 ms (p99 6.3 ms), the writer's
  median 11.5 ms and p99 24 ms. In a crowd over 640 rows, waiting
  answers 258,000 a second at 0.45 ms (p99 6.3 ms) with 256 readers
  and 311,000 at 0.17 ms with 64, none `Busy`; refused at once, 256
  readers had 218,000 answered and 986,000 `Busy`, 64 readers 287,000
  and 870,000, and 16 and 24 readers answer 273,000 and 288,000 a
  second either way (61,600 `Busy` at 24 refused at once). The tail is
  the queries an arrival overtakes, each woken one that loses waiting
  on within its cap. Handing a freed executor to the longest waiter
  instead, fair but waiting for that thread to run, answered 94,000 a
  second. Waiting queries spinning on the pool, measured and not built,
  answered 328,000 a second at 0.06 ms but left those asleep to their
  cap: a p99.9 of 100 ms, and some `Busy`.
- Intersection: `intersect` gallops past a length ratio of 6, where
  the two cost the same: over 512 distinct pairs of one block's 960
  numbers against a sixth, merge 1.85 µs and galloping 1.84 µs;
  galloping 1.2× faster at 1:8, 1.9× at 1:16 and twice as fast at 1:14
  over whole lists; merge 1.3× faster at 1:4. Timing one pair
  repeatedly lets the branch predictor learn it and favours galloping
  at every ratio.
- H128 without SHA-NI: 28.1 µs a block (p99 29.4 µs), 6.6× the
  SHA-NI path, measured once on this host with a scratch copy of
  td-primitives' scalar rounds that is not part of the harness. The
  harness measures only the path td-primitives chooses, since
  td-primitives exposes no scalar entry and the harness keeps no copy.
- Key comparison by parts costs 3× a slice comparison at 16 bytes and
  46× at 1,120; trigram extraction runs at 12 to 20 MiB/s.
- A body's trigram set costs its receive little. Its connection
  extracts it at 246 MiB/s, 0.3 ms of a 75 KiB body, 12 to 20 times
  the writer's rate for a text, which sorts every window; most of a
  body's windows repeat one just gathered and are skipped before the
  sort. Indexed, a receive is 46.5 ms and its transaction 35.8 ms, the
  body's seven pending parts among its writes, against 45.4 and 35.5 ms
  when every body was `overflow`. A search of the bodies then finds 30
  of 300 with 31 candidates, the one more the random body that is
  `overflow`, in 1.45 ms, some 240 bodies still pending and tested part
  by part; before, every body was a candidate.

### Unsafe surfaces

The btrfs flag of section 3 is admitted on correctness grounds, not
measurement. As built it is `td-db-server/src/nocow_sys.rs`: one
private syscall instruction under the crate's one scoped allowance,
reached by three wrappers (`fstatfs`, `ioctl` pinned to
`FS_IOC_GETFLAGS`, and `add_nocow`, whose one `FS_IOC_SETFLAGS` sets
the flags it read itself with `FS_NOCOW_FL` added) on a borrowed
`File`, with `file.rs` the only caller
(`unsafe/td-db-server.md`). Section 17's one caller of the safe
`td_fs::rename_entry` is pinned by the server's confinement test, and
`file.rs` alone asks the safe `td_fs::space` for `disk_free_bytes`.
The shared boundary remains in td-fs (`unsafe/td-editor.md`).
A proposal to add any other `unsafe` or
syscall surface (explicit SIMD through `std::arch`, hardware CRC,
`O_DIRECT`, `fallocate`, `io_uring`, `peer_cred` by syscall) must show
all of:

1. an end-to-end benchmark above in which the component is at least 10%
   of time or the cause of a missed target, or, for `O_DIRECT`, a
   demonstrated correctness or memory cost of buffered I/O that the
   owner declines to accept;
2. at least a 2× gain over the best safe form, after that form was
   restructured for autovectorization and its generated code inspected;
3. for instructions, td-primitives' proof pattern (`unsafe/td-primitives.md`):
   runtime detection, pointer-free intrinsics, the scalar path kept and
   differentially tested;
4. the `UNSAFE.md` amendment and this section's amendment in the same
   landing, with the owner's sign-off.

## 21. What td-mta uses, mapped

| PostgreSQL | td-db |
| --- | --- |
| `bytea` ids, digests; `bigint`; `text COLLATE "C"`; 8-byte BE sequences | `bytes(N)`, `i64`/`time`, `text(N)`, `u64` |
| `CHECK`, composite primary keys, partial unique indexes | `check`, `primary key`, `unique index .. where` |
| `DEFERRABLE INITIALLY DEFERRED` foreign keys, `ON DELETE CASCADE` | all foreign keys checked at transaction end; `cascade(N)` |
| `ON CONFLICT DO NOTHING / UPDATE` | `on conflict ignore / update set` |
| `unnest($n::bytea[])` batch DML, `WITH ORDINALITY` | `for x, n in $array` |
| Data-modifying CTEs, `RETURNING` | `let` and `returning` steps in one command |
| Keyset pages `(a,b) > ($1,$2) LIMIT n` | the same, rule 1 |
| `LIMIT/OFFSET` pages | none; td-mta changes to keyset continuation |
| `count(*)` over a bounded subselect | `count .. limit` |
| `array_agg`, `LATERAL` | none; td-mta issues the inner query per row or reshapes |
| `SELECT .. FOR UPDATE` on the account row | `require` on the account sequence, or a server-side `update .. returning` |
| `FOR SHARE` on `config_selection` | `require` on its generation |
| `FOR UPDATE SKIP LOCKED` claims | a claiming `update .. where lease_until < now() .. limit n returning`; the writer serializes claimants |
| READ COMMITTED multi-statement write, `synchronous_commit=on` | one `Txn`; always synchronous |
| REPEATABLE READ READ ONLY snapshot, 30 s | `Begin(30000)` |
| COMMIT outcome and receipt-table lookup | outcomes and `Resolve` (section 12); td-mta's receipt tables that exist only for this may go, those with domain meaning stay as tables |
| 64 KiB `bytea` chunk rows, 8 per round trip | `blob` column; `BlobRead` up to 256 KiB, chunk-verified |
| `clock_timestamp()` leases | `now()`, `Now` |
| `statement_timeout`, `lock_timeout`, idle-in-transaction | deadlines, no locks, snapshot idle limit |
| Advisory migration lock, shared for serving | `Prepare`/`Activate` and `SchemaChanged` |
| `LISTEN/NOTIFY` wake | `channel`, `notify`, `Wait` |
| `pg_trgm` GIN and `LIKE '%..%'` | `trigram index`, `contains` (candidates) |
| Logins, grants, `security_barrier` views, grant qualification | role sockets, `for <roles>`, `caller()`; the schema digest replaces catalog qualification |
| SCRAM passwords and connection files | none; group membership |
| Schema ledger with checksums and store epoch | section 15 |
| `pg_dump` / `pg_restore`, restore drills | export / import, state digest |
| `pg_basebackup`, `pg_receivewal`, recovery points | physical backup, log archive, point-in-time recovery |
| `pg_total_relation_size`, `pg_stat_activity` | `Stats` |
| Triggers, JSON, sequences, COPY, large objects, SERIALIZABLE, savepoints | absent in both |

Interactive transactions are the one structural difference: each
td-mta publication (lock, look up receipt, check policy and device,
compare state, write) becomes a snapshot read followed by one guarded
`Txn`.

Every td-mta key fits 1,120 bytes as declared but one. `imports` ends
its primary key in two variable source identifiers (up to 998 bytes
each, at most 999 together by a cross-column check the compiler does not
use as a bound); it is keyed by (account, source instance, source kind,
`source_ref bytes(32)`), where td-mta computes `source_ref` as the
SHA-256 of the length-prefixed pair and keeps the pair as row columns
that a lookup rechecks. `certificate_bindings` declares a bound on its
text key columns. The thread anchors and their email index, at 1,037
bytes, are the largest keys kept in natural form.

Porting td-mta's SQL is its own effort with its own contract
amendment in `td-mta/`.
