# td-db

td-db is td's own relational store: one preallocated file, owned by one
server process, reached over Unix sockets by programs that link
`td-db-client`. It is the database of td's own services.

This guide is for someone who wants to set up a td-db server and use it
from a program. [`DESIGN.md`](DESIGN.md) is the normative specification;
this guide explains and points into it as "§N Name". Where the two
disagree, DESIGN.md is the contract and the guide is wrong.

The commands below were run against this checkout on Linux x86-64
(btrfs, Ryzen 7 5700G) and their output is real: trimmed where marked
`...`, with long scratch paths replaced by short ones such as `$RUN`
and `/srv/tddb/archive`.

## Status

- [td-forge](../td-forge/DESIGN.md#local-branch-transactions) uses
  td-db for branch transactions and an inventory of external Git packs.
  td-mta keeps mail, accounts and its queue in it
  (`td-mta/SERVER.md`); DESIGN §21 "What td-mta uses, mapped" lists
  what it needs.
- **Shipped with the forge and the mail server.** The `td-db-server`
  recipe builds the server, and those two images install and supervise it.
  Elsewhere you build it from a checkout and run it under your own supervisor.
- **Linux x86-64 only.** `td-db-server` refuses to compile elsewhere
  (its one raw syscall sets the btrfs no-copy-on-write flag, §3).
- **Not built yet:** shipping the log to a follower. The admin's
  `Follow` request is answered `Denied` ("not built yet"). Backups, the
  log archive and point-in-time recovery are built (§17).

## What td-db is, and is not

td-db trades generality for bounds. Compared with PostgreSQL:

- **Declared statements only.** There is no SQL at run time. Every
  query and every write a client can make is declared in the store's
  schema file, validated, planned and bounded once, when that schema
  version activates. A client calls a statement by number with typed
  arguments. There is no ad-hoc query, no optimizer and no statistics.
- **Bounded everything.** The planner computes each statement's worst
  case (rows visited, rows written, log bytes, working memory, result
  size) and refuses a schema whose statement it cannot bound. The
  server allocates all its memory when it starts; nothing grows on a
  request path. A query that reaches its bound returns a partial page
  and a continuation instead of running on.
- **One writer.** Writes are one-shot transactions: a message of up to
  520 command calls, run in order by a single writer thread, all or
  none. There is no interactive `BEGIN ... COMMIT`; read-modify-write is
  a snapshot read followed by a command whose `require` guard checks
  what was read (§12 "Transactions").
- **Roles over a Unix socket.** Each role has its own socket, and the
  kernel's permission check on `connect` (the socket's group) is the
  authentication. There are no passwords, no network listener and no
  per-table grants: a role may call exactly the statements that name
  it.
- **One store, one file, one process.** The file grows while it is
  served, up to `max-size` (64 GiB by default), and never shrinks
  (export and import instead).

DESIGN §1 "Scope" lists the non-goals: ad-hoc SQL, a query optimizer,
interactive write transactions, multiple writers, network transports,
multi-store servers, at-rest encryption, triggers, user functions,
JSON, analytic scans and automatic repair.

## The pieces

| Crate | What it holds | Binaries |
| --- | --- | --- |
| `td-db` | The storage engine: the store file, copy-on-write B+trees, the commit log, checkpoints, blobs, the backup, archive and export formats | `td-db-sim`, the simulation soak |
| `td-db-types` | Column types, their worst-case widths, the borrowed `Value` both sides use | |
| `td-db-plan` | The planner: access paths, boundedness rules, derived bounds, `explain` | |
| `td-db-client` | The schema parser and validator, migration classification, the wire codec, the blocking `Client` | |
| `td-db-server` | The server process and its offline commands, the statement executor | `td-db-server`, `td-db-bench` |

A program that uses a store links `td-db-client` (`no_std`), with
`td-db-types` for values, `td-alloc` for its memory budget,
`td-primitives` for the schema's SHA-256 and `td-fs` to check the
socket before dialing. It never links the engine.

## Building

Each crate is its own Cargo workspace with no external dependencies,
so it builds offline:

```text
cargo build --release --manifest-path td-db-server/Cargo.toml
cargo build --release --manifest-path td-db/Cargo.toml --bin td-db-sim
```

The first gives `td-db-server/target/release/td-db-server` and
`td-db-server/target/release/td-db-bench`; the second
`td-db/target/release/td-db-sim`. They took 12 s and 5 s here. The
examples below assume both `target/release` directories are on `PATH`.

`cargo test` in these crates runs under the repository's memory-capped
test runner, which needs `target/release/td-builder` built first
(`TESTING.md`, "Test binaries run under a memory ceiling").

## Quick start

This builds a small mail store with two roles, `delivery` and
`reader`, starts a server, and talks to it from a Rust program.

### 1. Write a schema

Save this as `mail.tdb`. The section on schemas below explains it.

```text
-- A small mail store: accounts, their messages, and message bodies
-- kept as blobs.
store mail version 1;

role delivery;
role reader;
channel new_mail;
abort no_account = 1;

table accounts {
    id    u32,
    name  text(64),
    next  u64,
    primary key (id),
    unique index by_name (name),
}

table messages {
    account  u32,
    id       u64,
    received time,
    sender   text(256),
    subject  text(512),
    seen     bool default false,
    body     blob?,
    primary key (account, id),
    foreign key (account) references accounts on delete cascade(64),
    trigram index by_subject (account; subject),
}

command add_account(id u32, name text(64)) for delivery {
    insert accounts (id, name, next) values ($id, $name, 0);
}

command deliver(account u32, sender text(256), subject text(512),
                body blob) for delivery notify new_mail {
    require one accounts where id = $account else no_account;
    let n = update accounts set next = next + 1
        where id = $account returning next;
    insert messages (account, id, received, sender, subject, body)
        values ($account, n, now(), $sender, $subject, $body);
    return n;
}

command mark_seen(account u32, id u64) for reader {
    update messages set seen = true where account = $account and id = $id;
}

command drop_account(id u32) for delivery {
    delete from accounts where id = $id;
}

query account_by_name(name text(64)) for delivery, reader {
    select id, next from accounts using by_name where name = $name
}

query inbox(account u32, before u64) for reader {
    select id, received, sender, subject, seen from messages
    where account = $account and id < $before
    order by key desc limit 50
}

query message(account u32, id u64) for reader {
    select sender, subject, body from messages
    where account = $account and id = $id
}

query unseen(account u32) for reader {
    select count(*) from messages
    where account = $account and seen = false limit 4096 scan 4096
}

query search(account u32, term text(64)) for reader {
    select id, subject from messages
    where account = $account and subject contains $term
    limit 50 scan 1000
}
```

### 2. Create the store

```text
$ td-db-server create --store mail.store --size 256M --schema mail.tdb
$ ls -l mail.store
-rw------- 1 test users 268435456 Dec  8 16:56 mail.store
```

`create` writes the whole file (zero-filled; the default `--size` is
8 GiB, and the server grows it as it fills, "Disk full and growing"),
sets btrfs's no-copy-on-write flag when the file lies on btrfs, and
activates the schema as version 1. Without `--schema` the store has
no schema until the admin prepares one online ("Changing the schema").
It prints nothing on success.

### 3. Write a configuration

Each role the server serves needs a `role` line naming the numeric
group whose members may connect. Here both use the operator's own group
(`id -g` printed 998):

```text
# td-db.conf
connections 32
cache-frames 2048
role delivery group 998 reserve 4 quota 16
role reader group 998 quota 24
```

### 4. Start the server

The run directory holds the sockets. It must be the server user's and
writable by nobody else, and every directory above it must be root's
or the server user's and writable by neither group nor others, or
clients would refuse the sockets, so `serve` refuses to start (`/tmp`
fails this; `$XDG_RUNTIME_DIR` passes). Give it as an absolute path
with no `.` or `..` component and no trailing slash: socket paths are
checked as written, and are limited to 107 bytes, so keep it short.

This quick start runs everything as you, so a private run directory
under `$XDG_RUNTIME_DIR` will do. A server whose clients run as other
users needs its own account and a run directory they can reach
("Running it as a service user").

```text
$ RUN=$XDG_RUNTIME_DIR/mail-db
$ mkdir -m 700 $RUN
$ td-db-server serve --store mail.store --run $RUN \
      --config td-db.conf 2>td-db.log &
$ until td-db-server stats --run $RUN >/dev/null 2>&1; do sleep 0.1; done
$ td-db-server stats --run $RUN
version 1
commit_seq 1
log_used 0
log_capacity 33554432
...
memory_bytes 74823463
holds 0
barrier 0
connections delivery 0
connections reader 0
slot 32 role 2 requests 1 snapshot_age_ms 0
$ cat td-db.log
td-db-server: recovered to commit 1: 0 entries replayed
td-db-server: ready: 2 role sockets and the admin's
$ ls -l $RUN/*
.../admin:
srw------- 1 test users 0 Dec  8 16:56 socket
.../delivery:
srw-rw---- 1 test users 0 Dec  8 16:56 socket
.../reader:
srw-rw---- 1 test users 0 Dec  8 16:56 socket
```

`serve` runs in the foreground and logs to standard error. `stats`
exits 0 once the admin socket answers, which happens only after every
socket is bound, so it doubles as a readiness check. Run straight
after `serve`, it may fail with `.../admin/socket: No such file or
directory` while the server is still recovering: retry until it exits
0, as the loop above does.

### 5. Connect from Rust

A client program compiles the schema file in, presents its SHA-256 in
`Hello`, and calls statements by name. This is a complete program,
built beside the td crates in a checkout (so the paths are `../td-*`;
adjust them for yours). Its layout is `mail-demo/Cargo.toml`,
`mail-demo/mail.tdb` (the same file as above) and
`mail-demo/src/main.rs`.

```toml
[package]
name = "mail-demo"
version = "0.1.0"
edition = "2021"

[workspace]

[dependencies]
td-alloc = { path = "../td-alloc" }
td-db-client = { path = "../td-db-client" }
td-db-types = { path = "../td-db-types" }
td-fs = { path = "../td-fs" }
td-primitives = { path = "../td-primitives" }
```

```rust
//! Connect to a td-db server as two roles, deliver a message with a
//! blob body, and read it back.
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use td_alloc::Budget;
use td_db_client::client::{Client, Continuation, Error, Outcome, Transport, TransportError};
use td_db_client::schema::Schema;
use td_db_client::wire::{self, Arg, CallIn, TxnHead};
use td_db_types::Value;
use td_primitives::sha::{Digest, Sha256};

/// The schema, compiled in: `Hello` presents the SHA-256 of these
/// exact bytes, which must be the source the server stores.
const SCHEMA: &[u8] = include_bytes!("../mail.tdb");

/// A Unix stream as the client's transport.
struct Sock(UnixStream);

impl Transport for Sock {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        self.0
            .write_all(bytes)
            .map_err(|e| TransportError::Failed(e.raw_os_error().unwrap_or(0)))
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
        self.0.read_exact(buf).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => TransportError::Closed,
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                TransportError::TimedOut
            }
            _ => TransportError::Failed(e.raw_os_error().unwrap_or(0)),
        })
    }
}

/// Dial `RUN/ROLE/socket` once td-fs agrees it is the server's.
fn dial<'s>(
    run: &Path,
    role: &str,
    schema: &'s Schema<'s>,
    budget: &Budget,
) -> Result<Client<'s, Sock>, Box<dyn std::error::Error>> {
    let path = run.join(role).join("socket");
    td_fs::check_server_socket(&path)?;
    let stream = UnixStream::connect(&path)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    Ok(Client::new(Sock(stream), schema, budget)?)
}

/// A fresh operation id: the key of the receipt `Resolve` reads if
/// the answer is lost.
fn op_id() -> [u8; 16] {
    let mut id = [0u8; 16];
    let _ = td_primitives::random::fill(&mut id);
    id
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let run = std::env::args().nth(1).ok_or("usage: mail-demo RUN-DIR")?;
    let run = Path::new(&run);
    let budget = Budget::new(16 << 20)?;
    let schema = Schema::parse(SCHEMA, &budget).map_err(|e| format!("mail.tdb:{e}"))?;
    let digest: [u8; 32] = Sha256::digest(SCHEMA);

    // As `delivery`: make an account, upload a body, deliver it.
    let mut d = dial(run, "delivery", &schema, &budget)?;
    let ready = d.hello(&digest, "mail-demo")?;
    println!(
        "connected: schema version {}, commit {}",
        ready.schema_version, ready.commit_seq
    );
    let head = |c: &mut Client<'_, Sock>| -> Result<TxnHead, Error> {
        Ok(TxnHead {
            op_id: op_id(),
            epoch: ready.store_epoch,
            expires_ms: c.now()? + 3_600_000,
            deadline_ms: 5_000,
        })
    };

    let add = d.statement("add_account").ok_or("no add_account")?;
    let args = [Arg::Value(Value::Uint(1)), Arg::Value(Value::Text("alice"))];
    let calls = [CallIn {
        statement: add,
        args: &args,
    }];
    let h = head(&mut d)?;
    match d.txn(&h, &calls) {
        Outcome::Committed { commit_seq, .. } => println!("add_account committed at {commit_seq}"),
        other => println!("add_account: {other:?}"),
    }

    let body = b"Hello Alice,\n\nThe quarterly report is attached.\n";
    let id: [u8; 32] = Sha256::digest(body);
    d.blob_begin(body.len() as u64, &id, 60_000)?;
    for chunk in body.chunks(wire::BLOB_DATA_MAX) {
        d.blob_data(chunk)?;
    }
    let ticket = d.blob_end()?;

    let deliver = d.statement("deliver").ok_or("no deliver")?;
    let args = [
        Arg::Value(Value::Uint(1)),
        Arg::Value(Value::Text("bob@example.org")),
        Arg::Value(Value::Text("Quarterly report")),
        Arg::Value(Value::Blob(&ticket)),
    ];
    let calls = [CallIn {
        statement: deliver,
        args: &args,
    }];
    let h = head(&mut d)?;
    match d.txn(&h, &calls) {
        Outcome::Committed { commit_seq, result } => {
            let mut n = 0;
            wire::results(&schema, &[deliver], result, &mut |_, row| {
                if let Some(Value::Uint(v)) = row.get(0) {
                    n = v;
                }
            })?;
            println!("delivered message {n} at commit {commit_seq}");
        }
        other => println!("deliver: {other:?}, {:?}", other.class(false)),
    }

    // As `reader`: page through the inbox.
    let mut r = dial(run, "reader", &schema, &budget)?;
    r.hello(&digest, "mail-demo-reader")?;
    let inbox = r.statement("inbox").ok_or("no inbox")?;
    let args = [
        Arg::Value(Value::Uint(1)),
        Arg::Value(Value::Uint(u64::MAX)),
    ];
    let mut cont = Continuation::new();
    loop {
        let done = r.query(inbox, &args, &mut cont, &mut |row| {
            println!(
                "inbox: {:?} {:?} {:?} {:?} {:?}",
                row.get(0),
                row.get(1),
                row.get(2),
                row.get(3),
                row.get(4)
            );
        })?;
        if !done.partial {
            break;
        }
    }

    // A blob is read inside a snapshot that returned its handle.
    let snap = r.begin(10_000)?;
    println!("snapshot at commit {}", snap.commit_seq);
    let message = r.statement("message").ok_or("no message")?;
    let args = [Arg::Value(Value::Uint(1)), Arg::Value(Value::Uint(1))];
    let mut handle = None;
    r.query(message, &args, &mut Continuation::new(), &mut |row| {
        if let Some(Value::Blob(h)) = row.get(2) {
            handle = Some(*h);
        }
    })?;
    if let Some(h) = handle {
        let mut out = vec![0u8; 4096];
        let n = r.blob_read(&h, 0, &mut out)?;
        print!("body: {}", String::from_utf8_lossy(&out[..n]));
    }
    r.end()?;

    // Substring search returns candidates; the caller verifies them.
    let search = r.statement("search").ok_or("no search")?;
    let args = [
        Arg::Value(Value::Uint(1)),
        Arg::Value(Value::Text("report")),
    ];
    r.query(search, &args, &mut Continuation::new(), &mut |row| {
        println!("search candidate: {:?} {:?}", row.get(0), row.get(1));
    })?;

    // A role calls only the statements that name it.
    let args = [Arg::Value(Value::Uint(2)), Arg::Value(Value::Text("eve"))];
    let calls = [CallIn {
        statement: add,
        args: &args,
    }];
    let h = head(&mut r)?;
    let class = r.txn(&h, &calls).class(false);
    println!("reader calling add_account: {class:?}, {:?}", r.message());
    Ok(())
}
```

### 6. Run it

```text
$ cargo build --release --manifest-path mail-demo/Cargo.toml
$ mail-demo/target/release/mail-demo $RUN
connected: schema version 1, commit 1
add_account committed at 2
delivered message 1 at commit 3
inbox: Some(Uint(1)) Some(Time(1796777801272)) Some(Text("bob@example.org")) Some(Text("Quarterly report")) Some(Bool(false))
snapshot at commit 3
body: Hello Alice,

The quarterly report is attached.
search candidate: Some(Uint(1)) Some(Text("Quarterly report"))
reader calling add_account: NotApplied, "not granted"
```

Run it a second time and `add_account` answers
`Aborted { reason: Constraint(0), call: 0 }`: account 1 exists, and a
primary key conflict without `on conflict` is an undeclared constraint,
code 0.

### 7. Stop the server

```text
$ td-db-server stop --run $RUN
the store is free at commit 3
$ cat td-db.log
...
td-db-server: stopped
```

`stop` has the writer checkpoint; the server then drains its archive
if it has one (checkpointing again to record it), removes its sockets
and exits 0. `stop` returns once the server has let the store and its
archive go, so an offline command run straight after it, such as
`verify --store` or `prune-archive`, finds them free. If that takes
more than 60 s it says so and exits 1. `stop` reports only that the
server let the store go; whether its last checkpoint and archive drain
succeeded is the server's exit status (0, or 1 with the error in its
log), which its supervisor sees.

## Configuration reference

The configuration file (§16 "Process") is at most 64 KiB of
`key value` lines. `#` starts a comment; a word ends at whitespace, a
control character or `#`. Every key but `role` may appear once. An
unknown key, a repeated key or a value out of range refuses the whole
file, naming the line, and `serve` exits 2.

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `connections` | 128 | 1 to 508 | Connection slots, one thread each, shared by every role's clients. The admin socket has two more of its own. |
| `executors` | the smaller of `connections` and 16 | 1 to `connections` | Query executors shared by all roles. A query finding none free waits up to 100 ms within its deadline, then is answered `Busy`. |
| `cache-frames` | 8192 (64 MiB) | 1,024 to 4,194,304 | Page cache frames, 8 KiB each plus bookkeeping (8,280 bytes in all); half of them are the distinct pages one transaction may read (`txn_pages`). |
| `snapshot-max-ms` | 30000 | 1 to 300,000 | The oldest a `Begin` snapshot may get; a longer `max_age_ms` is cut to it. |
| `statement-deadline-ms` | 5000 | 1 to 30,000 | A query's deadline, from its request's last byte. |
| `blob-max` | 67108864 (64 MiB) | 1 to 1,073,741,824 | The largest blob an upload may declare; larger is `TooLarge`. |
| `upload-timeout-ms` | 300000 | 1 to 3,600,000 | The longest an upload, or its ticket not yet used, is held. |
| `uploads-per-connection` | 2 | 1 to 24 | Uploads and unused tickets one connection may hold. |
| `write-timeout-ms` | 10000 | 1 to 600,000 | How long an answer may wait for the client to read it. |
| `admin-idle-ms` | 600000 | 1 to 86,400,000 | How long an admin connection may idle. |
| `backup-max-ms` | 3600000 | 1 to 86,400,000 | The longest a backup, export or online verify holds its checkpoint. |
| `clock-jump-ms` | 0 | 0 to 86,400,000 | When the wall clock jumps ahead by more than this against the time that has passed, the server does not follow it and stops, with status 0. 0: any clock is followed. |
| `archive` | none | an absolute path, at most 512 bytes, one word | The log archive's directory. Named exactly when the store's archive is enabled ("Log archive"). |
| `max-size` | 64G | 0, or 4M to 1T, in whole 8 KiB blocks | The largest the server grows the store to. A store already larger serves at its size and does not grow. 0: the store keeps its size. |
| `grow-step` | 1G | 0, or 8M to 1T, in whole 8 KiB blocks | What one growth adds, at most the store's size. 0: the store grows only when the admin asks (`grow --run`). |
| `grow-below` | the step | 0 to 1T, in whole 8 KiB blocks | The store grows when what ordinary writes can still take falls under this, or under a quarter of the store's size if that is less. |
| `role` | | at most 16 | One role's socket and shares; below. |

A `role` line is
`role NAME group GID [reserve N] [quota N] [idle-ms N] [uploads N] [executors N] [executor-reserve N]`:

| Setting | Default | Range | Meaning |
| --- | --- | --- | --- |
| `NAME` | | a name as the schema's grammar takes one for a role: a letter or `_`, then letters, digits and `_`, at most 64 bytes, case-sensitive, not a reserved word or `migration`; and not `admin` | The schema's role name, spelled as the schema spells it. |
| `group` | required | 1 to 4,294,967,294 | The numeric group that owns the role's socket; its members may connect. |
| `reserve` | 0 | 0 to 508 | Connection slots held for this role whatever others use. |
| `quota` | every slot | 1 to 508 | The most slots the role may hold. |
| `idle-ms` | 60000 | 1 to 86,400,000 | How long a connection may idle outside a snapshot (inside one the limit is 30 s). |
| `uploads` | 4 | 0 to 24 | Uploads and unused tickets the role's connections may hold together. |
| `executors` | the pool less the other roles' reserves | 1 to 508 | The most executors the role's queries hold at once. |
| `executor-reserve` | 1 when the pool has one per role, else 0 | 0 to 508 | Executors held for this role. |

Sizes are bytes, or take a `K`, `M`, `G` or `T` suffix.

The file is also checked as a whole, refused with "configuration line
0": `executors` past `connections`, a role's `reserve` past its
`quota`, the reserves past `connections`, the executor reserves past
`executors`, a role's `executors` below its `executor-reserve`,
a `grow-step` or `grow-below` other than 0 beside `max-size 0`,
`grow-below` beside `grow-step 0`, and `grow-step` or `grow-below` past
`max-size`.

Things to know:

- The store holds 24 uploads at once, so the roles' `uploads` only
  guarantee each role its share while they sum to 24 or less.
- A role the configuration names but the active schema does not declare
  gets its socket, and its `Hello` is answered `Denied` ("a role the
  schema does not declare"). A role the schema declares but the
  configuration does not name has no socket.
- The server gives each role's socket and directory the role's group,
  so it must run as a member of every role's group. It refuses to start
  as root, since clients refuse a root-owned socket ("Running it as a
  service user").

## Schema and statements

A store has one schema, a source file that declares everything a
client can do (§13 "Schema, statements and planning"). The server
stores the source in the store's catalog and serves only what it
declares; clients compile the same file into their binaries.

### Why statements are declared ahead of time

Because every statement is known when its schema activates, td-db can
check and plan it once and promise bounds before any client calls it:
the planner refuses a statement that could visit more than 65,536 rows,
write more than 4,096 rows, need more than 256 KiB of working memory,
and so on (§18 "Limits"). In return there is nothing to tune at run
time, no plan that changes under load, no query that can scan a table
by accident, and the grants are simply the list of roles each statement
names. The price is that a new query is a new schema version
("Changing the schema"); adding statements activates instantly.

### The file

The source is UTF-8, at most 1 MiB, with line feeds only (carriage
returns are refused, so a checkout's line-end conversion cannot change
it unseen). `--` starts a comment. Names are an ASCII letter or `_`
followed by letters, digits and `_`, at most 64 bytes, case-sensitive;
keywords are lowercase.
§13 "Grammar" is the full grammar, and its example is td-mta-like.

It begins `store NAME version N;` and then declares, in any order:

- `role NAME;`: a role. At most 16.
- `channel NAME;`: a wake-up channel a command can `notify`.
- `abort NAME = CODE;`: a named abort code for `require ... else NAME`.
- `table`, `query` and `command` declarations.

The client presents the SHA-256 of the exact bytes. Any changed byte,
even whitespace or a comment, is a different schema and needs the next
version number.

### Types

| Type | Holds |
| --- | --- |
| `bool` | true or false |
| `u8`, `u16`, `u32`, `u64` | unsigned integers (`Value::Uint`) |
| `i64` | signed integer (`Value::Int`) |
| `time` | milliseconds since the Unix epoch, an `i64` (`Value::Time`) |
| `bytes(N)` | exactly N bytes, 1 to 1,024 |
| `bytes(..N)` | at most N bytes, N up to 65,535 |
| `text(N)` | at most N bytes of UTF-8 without NUL, ordered bytewise |
| `blob` | a reference to a blob, by its 32-byte SHA-256 |

A trailing `?` makes a column nullable. `default LITERAL` gives the
value an insert that omits the column stores. Parameters may also be
arrays, `[T; N]`, of 1 to N ≤ 1,024 non-null elements. There is no
implicit conversion, and arithmetic overflow aborts.

### Tables, keys and indexes

```text
table messages {
    account  u32,
    id       u64,
    ...
    primary key (account, id),
    foreign key (account) references accounts on delete cascade(64),
    index by_sender (account, sender),
    unique index by_role (account, role) where role is not null,
    trigram index by_subject (account; subject),
    check (id > 0),
}
```

- Every table has a `primary key`; rows are stored in its order. A key
  column may be `desc`.
- `index NAME (cols)` is a secondary index; `unique index` also
  refuses duplicates. Either may be partial (`where ...`).
- `foreign key (cols) references TABLE` is checked at the end of the
  transaction. The referencing columns must lead the primary key or an
  index, so a parent's delete finds its children by a bounded range.
  Without `on delete cascade(N)` a parent with children cannot be
  deleted; with it, up to N children are deleted with it and an N+1th
  aborts the transaction.
- `check (expr)` is evaluated on every row written.

Key and row sizes are computed from the declared bounds: a key at most
1,120 bytes and 16 columns, a row at most 64 KiB, at most 64 columns
(§13 "Validation").

### Trigram indexes: substring search

`trigram index NAME (SCOPE; COLUMN)` indexes a `text` or `blob` column
for `COLUMN contains $term` within a scope that the query fixes by
equality, here an account (§14 "Trigram index"). Search is byte-exact:
no case folding or normalisation. Results are *candidates*: every row
containing the term is returned, but some returned rows may not contain
it, so the caller checks each one. A `contains` query needs `limit` and
`scan`, takes no `order by`, and searches only its first table. Indexed
writes go to a pending area that the writer merges in the background;
an insert that finds 1,024 rows pending is answered `Busy` until merges
catch up.

### Blobs

A `blob` column holds a reference to an immutable byte string stored in
the store file, identified by its SHA-256 and reference-counted (§11
"Blobs"). A client uploads the bytes first (`blob_begin`, `blob_data`,
`blob_end`), receives a ticket, and passes the ticket as a `blob`
argument to a command that stores it. Reading uses a handle a query
returned within a `Begin` snapshot. A blob is at most `blob-max` (64 MiB
by default, 1 GiB ceiling). A transaction gains or loses at most 1,024
blob references, one for each blob value a row it writes or deletes
sets or drops. A trigram index on a blob column indexes the bytes as
the connection uploads them, and an import as it loads them from the
export.

### Queries

A `query` is one `select`, with parameters and the roles that may call
it:

```text
query inbox(account u32, before u64) for reader {
    select id, received, sender, subject, seen from messages
    where account = $account and id < $before
    order by key desc limit 50
}
```

The boundedness rules (§13 "Boundedness rules"), in short:

- The access path is the primary key, or the index `using NAME` names.
  The `where` must fix a prefix of its columns by equality (or `in`),
  optionally followed by a range on the next column. Nothing else
  chooses a path; there are no statistics.
- A query that cannot return more than one row (its full primary or
  unique key fixed) needs nothing more. Anything else needs `limit N`,
  N ≤ 4,096.
- Any condition beyond the access path is a residual filter and needs
  `scan M`: at most M visits, where a row by the primary key is one,
  an index entry and its row two, and a cursor's end one, so N rows
  read whole by an index take 2N + 1. A query that reaches M first
  returns what it has, marked partial, with a continuation.
- `order by key` or `order by key desc` is the only ordering: the
  access path's.
- Joins (`join T on ...`) and `exists(select ...)` are nested lookups
  with their own bounds, at most four deep.
- `count(*)` counts at most its `limit`.

### Commands

A `command` is a sequence of steps run inside the writer:

| Step | Does |
| --- | --- |
| `require one T where ... else CODE;` | Aborts with the named code unless a row matches. `require none` is the opposite. |
| `let x = select ...;` or `let x = update ... returning ...;` | Binds up to 1,024 rows (one, when used as a value). |
| `for x, n in $array { ... }` | Loops over an array parameter or a let's rows. |
| `insert T (cols) values (...) [on conflict ignore \| on conflict update set ...];` | Inserts one row. |
| `update T set ... where ...;` | Updates the rows the bounded `where` finds. |
| `delete from T where ...;` | Deletes them (and cascades). |
| `return e, ...;` or `return x;` | The command's result, read with `wire::results`. |

`notify CHANNEL` after the roles wakes clients waiting on that channel
when the transaction commits. `now()` is the store's clock for the
whole transaction, and `caller()` the calling role's name. A
transaction may call up to 520 commands; they run in order and commit
all or none.

### Checking a schema before you use it

`create --schema` and the online `prepare` refuse a schema with its
first error: the step (validate, plan, or for `prepare` the migration),
the kind of rule, the line and column, and the message. To check a
draft without a store, and to see every statement's plan and bounds,
parse and plan it yourself with the same code. This program prints the
first error with its line and column, or every statement's plan:

```rust
use td_alloc::Budget;
use td_db_client::schema::Schema;
use td_db_plan::Plans;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: schema-check SCHEMA")?;
    let source = std::fs::read(&path)?;
    let budget = Budget::new(64 << 20)?;
    let schema = Schema::parse(&source, &budget).map_err(|e| format!("{path}:{e}"))?;
    let plans = Plans::new(&schema, &budget).map_err(|e| format!("{path}:{e}"))?;
    for i in 0..schema.statements().len() {
        let mut text = String::new();
        plans.explain(&schema, u16::try_from(i)?, &mut text)?;
        println!("{text}");
    }
    Ok(())
}
```

It needs `td-db-plan = { path = "../td-db-plan" }` beside the
dependencies above. It caught two bounds in drafts of the example
schema, which first had `on delete cascade(4096)`, then `cascade(400)`:

```text
$ schema-check draft1.tdb
Error: "draft1.tdb:50:5: a command's statement over 65,535 row visits"
$ schema-check draft2.tdb
Error: "draft2.tdb:50:5: over 4 MiB of log"
```

`create` says the same of the first draft, naming the kind of rule:

```text
$ td-db-server create --store mail.store --size 256M --schema draft1.tdb
td-db-server: mail.store: schema: does not plan at 50:5 (Bounds): a command's statement over 65,535 row visits
```

A transaction writes at most 4 MiB of log, and each cascaded message's
delete may log some 11.3 KiB, most of it its subject's trigram entries,
so `cascade(361)` is the most this table allows. Each message also
drops a blob reference, of a transaction's 1,024. The schema keeps
`cascade(64)`; an account with more messages has them deleted in
batches first. With the schema accepted, `explain` shows each
statement's path and bounds:

```text
command deliver
  bounds: visits 6, row writes 2, tree ops 74, log 277783 B, blob changes 1, fk checks 1, result 1 rows 13 B, memory 6921 B
  require one else no_account
  ...
  insert messages: rows 1
    bounds: visits 4, row writes 1, tree ops 73, log 277691 B, blob changes 1, fk checks 1, result 0 rows 0 B
    probes primary key; entries by_subject (trigram); checks 0; parent checks 1; blob links 1
  return n

query search
  bounds: visits 1113, row writes 0, tree ops 0, log 0 B, blob changes 0, fk checks 0, result 50 rows 26150 B, memory 5284 B
  select (2 items): rows 50, visits 1113
    lookup messages by trigram index by_subject, limit 50, scan 1000: rows 50, visits 1113
      fix account = $account
      term $term
```

## Roles and access

The role is the socket (§16 "Roles"). For each `role` line the server
makes `RUN/NAME/` (mode 0750) and binds `RUN/NAME/socket` (mode 0660),
both owned by the server's user and the role's group. Anyone the kernel
lets connect is that role: the server's user, root, and members of the
group. Processes that share a group share a role and are not told
apart. The admin socket, `RUN/admin/socket`, is 0600 in a 0700
directory: only the server's user can use it, and it is what the
`td-db-server` admin commands dial.

A client should check the socket before dialing, as the quick start's
`dial` does with `td_fs::check_server_socket`: the socket must be 0660
in a 0750 directory, both owned by one non-root user and one group, and
every directory above must be root's or that user's and writable by
neither group nor others. The check also refuses a caller that is not
the server's user, root or a member of the socket's group. It stops
another user from planting a socket of their own under a shared
directory, and it is why the server refuses to run as root: its
sockets would be root's, and every checked client would refuse them.
The server checks its own sockets the same way once it has bound them,
and refuses to start if a client would refuse one.

Within that, the configuration divides the server's capacity:

- **Slots.** `connections` slots serve every role. A role may hold at
  most its `quota`. Its `reserve` slots are always available to it;
  beyond them it competes for the unreserved ones. A connection past
  these is closed after one `Busy` ("connections").
- **Executors.** Queries run on a shared pool of `executors`. A role
  may use at most its `executors` and always has its
  `executor-reserve`; by default each role reserves one when there are
  enough. A query that finds no executor its share allows waits up to
  100 ms, then is answered `Busy` ("the role's executors are in use").
- **Uploads.** A connection holds at most `uploads-per-connection`
  uploads and unused tickets, a role's connections together at most its
  `uploads`, and the store 24. A role none of whose statements takes a
  `blob` parameter cannot upload at all.
- **Statements.** A role may call exactly the queries and commands that
  name it in `for`. Anything else is `Denied` ("not granted").

## Using it from Rust

The quick start's program shows every call; this section says what to
expect from each. The client is blocking, holds one 256 KiB frame
buffer taken from your `Budget` when it is made, allocates nothing
after that, and has one request outstanding at a time. Use one
`Client` per connection, and as many connections as you need threads.

### Connecting

1. Parse the schema with `Schema::parse(SCHEMA, &budget)`, and compute
   its digest with `td_primitives::sha::Sha256::digest(SCHEMA)`.
2. Dial the role's socket, check it with `td_fs::check_server_socket`,
   set read and write timeouts, and wrap it in your `Transport`.
3. `Client::new(transport, &schema, &budget)`, then
   `hello(&digest, name)`. The name (at most 64 bytes) is for the
   server's observation. `Ready` gives the store's id and epoch, the
   schema version, the current commit and the server's limits.
4. Look statements up by name with `statement("inbox")`; the number is
   the declaration index, stable for this schema file.

A transport error, or an answer that does not decode, leaves the
connection's state unknown: every later call on that client returns
`Error::Closed`. Drop it and connect again.

### Queries and paging

`query(statement, &args, &mut cont, &mut sink)` calls `sink` once per
row and returns `Done { partial, rows, work }`. When `partial` is true,
`cont` holds the continuation; call again with the same arguments and
the same `cont` for the next page. A whole page empties it. A
continuation is tamper-proof and bound to its statement and arguments;
it survives the connection but not a server restart or a schema
activation, after which the query starts again.

Rows give `row.get(i)` as a `Value`: `Uint` for every unsigned type,
`Int`, `Time`, `Bool`, `Bytes`, `Text`, `Blob`, or `Null`. A `count(*)`
returns one row whose only item is a `Uint`.

If a query fails after some rows reached `sink`, that page is
incomplete: discard those rows.

### Snapshots: `begin` and `end`

A query outside `begin` reads its own fresh snapshot, so successive
pages may see commits in between. `begin(max_age_ms)` pins one
snapshot for every following query and blob read until `end()`; its
age is limited to `snapshot-max-ms`, and a connection idle more than
30 s inside one is closed. Once the snapshot is too old (or the server
revoked it), the next query or blob read is answered `Busy` with the
message `snapshot expired`, and the server has already ended the
snapshot; start the `begin` block again rather than resending the
query, which would read a new snapshot of its own. A test program that
called `begin(1)` and queried 50 ms later saw:

```text
begin: Snapshot { commit_seq: 14, now_ms: 1796777543126 }
query in the old snapshot: Err(Refused(Busy)), "snapshot expired"
query again: Ok(Done { partial: false, rows: 12, work: 13 })
```

### Transactions

`txn(&head, &calls)` sends up to 520 `CallIn { statement, args }` as one
transaction. The `TxnHead` holds:

- `op_id`: 16 bytes naming this operation. The server keeps a receipt
  under it, so a resend of the same operation is answered from the
  receipt instead of running twice. Use fresh random bytes per
  operation, and the same bytes when resending it. All zeros means no
  receipt, for operations that are idempotent by construction.
- `epoch`: `Ready::store_epoch`. A restore, recovery or import gives a
  store a new epoch, and an old one aborts `EpochChanged`.
- `expires_ms`: when the operation stops being valid, on the store
  clock, at most 24 hours ahead; `Client::now()`, which reads the store
  clock, plus a margin is the usual base. A resend carries the
  original's.
- `deadline_ms`: 1 to 10,000 ms, queueing included.

The answer is an `Outcome`, and `outcome.class(resend)` says what to do
(§16 "Protocol"; the table is also in `td-db-client/src/client.rs`):

| `Class` | Meaning | What to do |
| --- | --- | --- |
| `Committed` | Durable at `commit_seq`. | Read results with `wire::results`. |
| `NotApplied` | Definitely not applied: an abort, `Denied`, `TooLarge`, `SchemaChanged`, or a request that did not encode. | For `ReadBudget` a bounded resend can use the cached pages (§12). Otherwise fix the cause first. |
| `Retry` | Not applied, and no earlier send exists: `Busy`, or the request was not wholly sent. | Send the same request again after a pause, on a new connection if this one failed. |
| `Resolve` | Unknown: the answer was lost, or `Deadline`, `Corrupt` or `Fatal`, or an answer `txn` does not take (such as `Barrier`), which also leaves the connection unusable. | Call `resolve` with the operation's id, epoch and expiry, on a new connection if this one failed. |

Pass `resend = true` once you are resending an operation an earlier
send left unresolved: then only `Committed` and an abandoned abort are
definite, and everything else needs `resolve`.

`resolve(&Resolve { op_id, epoch, expires_ms })` answers `Committed`
(with the result), `Aborted(Abandoned)`, `Absent` (never applied, and
now fenced so it never will be), `Forgotten` (no proof either way:
reconcile from your own data), or `Refused`/`Lost` (ask again). A test
program against a store with the quick start's schema sent one
`add_account` twice under one `op_id`, resolved it and an id never
sent, then sent that fenced id:

```text
first send: Committed { commit_seq: 4, result: [] }
resend: Committed { commit_seq: 4, result: [] }
resolve: Committed { commit_seq: 4, result: Some([]) }
resolve an unsent op: Absent
sending the fenced op: Aborted { reason: Abandoned, call: 0 } class NotApplied
```

An `Aborted { reason, call }` names the call that stopped. Its
`AbortReason` is `Constraint(code)` (a `require ... else` code, or 0
for a key, check, foreign key or overflow), `Budget` (a fixed bound),
`ReadBudget` (another cache miss would exceed this send's reads),
`Deadline`, `Space` (full store or fragmented upload), `Invalid`, `Expired`,
`Abandoned`, `Mismatch` (another operation holds that id),
`EpochChanged` or `Footprint`. A program over `Ready`'s
`limits.txn_pages` (half the cache) gets `Footprint` at that call.
A transaction that alone exceeds the writer's allocation, unsealed
cache or release queue limit gets `Footprint` during application,
at call 0. Reduce the transaction before retrying.

### Uploads and blobs

1. `blob_begin(length, &sha256, timeout_ms)` reserves room.
2. `blob_data(chunk)` for each chunk of at most `wire::BLOB_DATA_MAX`
   (64 KiB), in order; these have no answer.
3. `blob_end()` checks the length and digest (`Aborted(Invalid)` if
   either differs) and returns the ticket.
4. Pass `Value::Blob(&ticket)` to a command on the same connection
   before the ticket's timeout.

To read, run a query inside `begin` that returns the blob column, then
`blob_read(&handle, offset, &mut buf)` for up to 262,140 bytes at a
time. Outside a snapshot a read is `Aborted(Invalid)`. A snapshot
grants up to 1,024 distinct handles. If a page would exceed this
limit, the query aborts with `Handles`. Discard the entire page.
Earlier grants remain valid. To read more handles, start a new
snapshot and recheck application state.

### Waiting for changes

`wait(&[(channel, since)], timeout_ms, &mut counters)` blocks up to
30 s until a channel's counter moves past `since` (`schema.channel(...)`
gives the channel's index). A command with `notify` moves it on commit.
Counters start at a random value each time the server starts, so a
restart reads as a wake-up. They are hints: poll on your own period as
well.

`Client::now()` returns the store clock in milliseconds. That is what
`now()` reads inside a statement: the wall clock read once per commit
group, recorded in the log and never behind an earlier group's, even
when the wall clock steps back (§16 "Wake hints, clock, observation").
`Client::now()` answers it as a group would read it at that moment:
never behind the `now()` of the last commit a read can see, so never
behind a commit already answered; `stats` reports how far the
wall clock is behind it as `clock_gap_ms`. Compare leases and expiries
in statements, against `now()` there, which is one value for the whole
transaction.

### Refusals and what to do

Any request may be refused. `Error::Refused(r)` carries a `Refusal`;
`client.message()` has the server's text until the next call.

| Refusal | Meaning | What to do |
| --- | --- | --- |
| `Busy` | Not run; nothing applied. The message says why, among others: `connections`, `the role's executors are in use`, `the connection's uploads`, `the role's uploads`, `log full`, `the archive`, `a commit holds the room`, `the uploads hold the room`, `space awaits a checkpoint`, `the schema is changing`, `a migration is pending`, `trigram index pending full`, `the server is stopping`, `snapshot expired`. | Pause and send again within your own deadline; the client never retries by itself. For `snapshot expired`, restart the `begin` block. |
| `Deadline` | The request's deadline passed. | For a query, retry; for a transaction, the outcome is unknown: resolve. |
| `Denied` | Not permitted: `not granted`, `a role the schema does not declare`, `no statement of the role's takes a blob`, `a deadline past 10 s`, `Hello first`, `protocol`. | A configuration or code error; do not retry. |
| `TooLarge` | Past a server limit, such as `blob-max`. | Do not retry. |
| `SchemaChanged` | The store's schema is not the one this client presented, or changed since `Hello`. | Reconnect with the new schema's digest (a new build of the client). |
| `Barrier` | Answered to `Hello`: the store was restored, recovered or imported, or the operator set the barrier, and new connections wait for the operator. | Wait; the operator clears it. |
| `Corrupt` | The store found damage, in a blob's chunk if named. | Report it; the operator verifies and restores. |
| `Fatal` | The store failed (an I/O error). | The server exits; reconnect after it is restarted. |

`Error::Aborted(reason)` from a query is `Budget`, `Invalid` (a
continuation not this call's), `Handles` or `Constraint`. From
`blob_begin` it is `Space` if the store lacks room or if the free
blocks are too fragmented for the upload's 64 extents. Either can start
automatic growth ("Disk full and growing"): send the upload again after
it. A store that cannot grow by itself needs an operator, or a smaller
upload. Room a commit holds, room
uploads hold (your own unlinked uploads and tickets among them), or
room deletes free at the next checkpoint is `Busy` ("a commit holds the
room", "the uploads hold the room", "space awaits a checkpoint")
instead: send it again after a pause, having linked or dropped your
own.
`Error::Request` means
the call did not encode (a wrong argument type, for instance) and
nothing was sent.

## Changing the schema

A new schema version is prepared, possibly begun, and activated, all
online over the admin socket (§15 "Migration", §16 "Admin requests").
Each version declares the next number and names the same store.

What can change online:

- **Instantly:** new tables (with their indexes and constraints); new
  nullable or defaulted columns at the end of an existing table;
  removing an index, a check or a foreign key; a cascade bound; and any
  change to statements, roles, channels and abort codes.
- **With a build:** a new or changed index, check or foreign key on an
  existing table. The server builds it in the background while serving.
- **Not online:** removing a table or column, changing a column's type,
  nullability or position, a new column before an old one, changing a
  primary key or a trigram index's scope or column, or changing the
  default of a column a migration added. Do these by export and import
  ("Export and import"). A trigram index on an existing table's blob
  column cannot be built online either: import an export into the
  version that adds it.

Steps, for version 2 of the quick start's schema adding
`index by_sender (account, sender)` and a query that uses it, on a
store with some mail in it (`RUN` is its run directory):

```text
$ td-db-server prepare --run $RUN --schema mail-v2.tdb
prepared version 2, to begin; changes: indexes built 1, statements added 1
$ td-db-server activate --run $RUN
td-db-server: refused: begin it first
$ td-db-server begin --run $RUN
begin: commit 5 version 2
$ td-db-server activate --run $RUN
td-db-server: refused: its builds are not done
$ td-db-server stats --run $RUN | grep migration
migration ready
$ td-db-server activate --run $RUN
activate: commit 8 version 2
```

`prepare` validates and plans the new source against the active one
and prints what it changes, each count that is not zero by name (any
of tables added, columns added, indexes of new tables, indexes built,
indexes removed, checks validated, checks removed, foreign keys
validated, foreign keys removed, statements added, statements removed,
roles added, roles removed, channels added, channels removed and
migration commands), or `none`. "to begin" means it has builds. While a migration is begun, writes keep the new index up to
date, and `stats` shows `migration begun`, then `ready` once the builds
are done.

`cancel` abandons a begun migration. Later on the same store, a version
3 adding another index was begun and cancelled, and a version 3 that
only adds a query, with nothing to build, activated straight after
`prepare`:

```text
$ td-db-server prepare --run $RUN --schema mail-v3b.tdb
prepared version 3, to begin; changes: indexes built 1
$ td-db-server begin --run $RUN
begin: commit 13 version 3
$ td-db-server cancel --run $RUN
cancel: commit 15 version 2
$ td-db-server prepare --run $RUN --schema mail-v3c.tdb
prepared version 3; changes: statements added 1
$ td-db-server activate --run $RUN
activate: commit 16 version 3
```

A `prepare` replaces a prepared migration not yet begun, and is refused
while one is begun. A refused one says why, as `create` does, or which
change cannot be made online:

```text
$ td-db-server prepare --run $RUN --schema mail-v2-nocol.tdb
td-db-server: refused: the migration is refused at 18:1 (Offline): removing a column is not online
$ td-db-server prepare --run $RUN --schema mail-v1-again.tdb
td-db-server: refused: the migration is refused (Lineage): the active version again: declare the next
```

At activation every connection that said `Hello` with the old digest is
answered `SchemaChanged` from then on (the server logs
`activated version 2`); a client built against the old file gets:

```text
Error: Refused(SchemaChanged)
```

So deploy in this order: activate the new version, then restart clients
built with the new file. A snapshot taken before activation keeps
serving the old schema until it ends. A server restarted during a begun
migration resumes it.

A build that meets a row the new rule refuses (a duplicate for a new
unique index, a false new check, a missing parent) fails the
migration: `stats` shows `migration failed`, it can no longer activate,
and `cancel` ends it. A version may also declare migration commands,
`command NAME() for migration { ... }`, which the writer runs once each,
in order, after the builds and before activation is admitted (§15
"Migration", its **Program** item); `create` refuses a first version
that declares one.

## Operations

Commands that take `--run DIR` talk to a running server over its admin
socket; commands that take `--store FILE` need the store not served and
refuse with "another process holds the store" while it is. `--run`,
for `serve` and every admin command alike, must be an absolute path
with no `.` or `..` component and no trailing slash, or the socket path
under it is refused. `serve` checks this, the socket paths' length and
the directories above the run directory (as its clients will) before
it opens the store or touches anything under the run directory, and
checks each socket again once bound; a refused start leaves no
directory it made:

```text
$ td-db-server stats --run relrun
td-db-server: relrun/admin/socket: invalid Unix socket pathname
$ td-db-server serve --store mail.store --run relrun --config td-db.conf
td-db-server: relrun: the run directory must be absolute, with no . or .. component and no trailing slash, within 107 bytes
$ td-db-server serve --store mail.store --run /run/user/1001/tddb2/run/ --config td-db.conf
td-db-server: /run/user/1001/tddb2/run/: the run directory must be absolute, with no . or .. component and no trailing slash, within 107 bytes
$ td-db-server serve --store mail.store --run /run/user/1001/xxx...xxx --config td-db.conf
td-db-server: /run/user/1001/xxx...xxx/delivery/socket: past the 107 bytes a socket path takes: use a shorter run directory
$ td-db-server serve --store mail.store --run /tmp/tdx-open/run --config td-db.conf
td-db-server: /tmp/tdx-open/run: clients would refuse it: every directory above the run directory must be root's or the server's, and written by no group or other: a directory above is not root's or the server's, or a group or others may write it
```

Sizes accept `K`, `M`, `G` and `T` suffixes. Exit status is 0 on success, 1
when the store or request failed, 2 for a usage or configuration error.

### Running it as a service user

Outside the forge image td ships no service definition for td-db, so this
is the layout to give your supervisor. The server runs as a dedicated, non-root account
that is a member of every role's group; each client program runs as a
user in its role's group. With roles `delivery` and `reader`, as root:

```text
# groupadd --system tddb-delivery
# groupadd --system tddb-reader
# useradd --system --user-group --no-create-home \
      --groups tddb-delivery,tddb-reader tddb
# usermod --append --groups tddb-delivery mailer    # the delivery program's user
# usermod --append --groups tddb-reader webmail     # the reader program's user
# install -d -o tddb -g tddb -m 0700 /var/lib/td-db
# install -d -o tddb -g tddb -m 0755 /run/td-db
# install -d -m 0755 /etc/td-db
# install -o root -g tddb -m 0640 td-db.conf /etc/td-db/
# runuser -u tddb -- td-db-server create \
      --store /var/lib/td-db/mail.store --size 1G --schema mail.tdb
```

- `/var/lib/td-db` holds the store (which `create`, run as `tddb`,
  makes 0600) and, if you use one, the 0700 archive directory; only
  `tddb` needs them.
- `/run/td-db` is the run directory. It is `tddb`'s and written by no
  one else, and `/run` above it is root's and not group- or
  other-writable, as clients require. It must be searchable by the
  clients (0755 or 0711), which is why a private `$XDG_RUNTIME_DIR`
  serves only clients running as the server's own user. The server
  makes `delivery/` and `reader/` in it, 0750 with the role's group,
  and the 0660 sockets inside them.
- `/run` is emptied at boot, so the supervisor must make `/run/td-db`
  as above before each start.
- The configuration names the groups by number:
  `role delivery group GID` with `getent group tddb-delivery`'s GID.
- Run the server (in the foreground, under the supervisor) and the
  admin commands as `tddb`; the admin socket is 0600 and `tddb`'s
  alone:

```text
# runuser -u tddb -- td-db-server serve --store /var/lib/td-db/mail.store \
      --run /run/td-db --config /etc/td-db/td-db.conf
# runuser -u tddb -- td-db-server stats --run /run/td-db
```

Give the server no file-size limit (`ulimit -f`, systemd's
`LimitFSIZE=`), or one above `max-size`: a growth that writes past it
gets `SIGXFSZ`, which the server does not catch, and dies, as safely as
a crash and to be restarted, but every time the store grows that far.
Give the filesystem room for `max-size`, and for an archive beside it.

The server refuses to start as root ("the server must not run as root:
every client refuses a socket root owns; run it as a user of its
own"): its sockets would be root's, and every client that checks the
socket with `td_fs::check_server_socket` refuses them.

A role `group` the server's user is not a member of refuses the start:

```text
td-db-server: /run/td-db/delivery: the socket directory's group: Operation not permitted (os error 1)
```

### Stats

On a store with a log archive, just after a start:

```text
$ td-db-server stats --run $RUN
version 2
commit_seq 9
log_used 0
log_capacity 8388608
clock_gap_ms 0
checkpoints 0
checkpoint_parts 0
groups 0
maintenance 0
migration none
snapshots 0
cache_frames 2048
cache_dirty 0
uptime_ms 2820
memory_bytes 83238616
holds 0
barrier 0
size_bytes 67108864
size_max_bytes 68719476736
prefix_bytes 16809984
used_bytes 229376
pending_bytes 49152
upload_bytes 0
free_bytes 50020352
reserve_bytes 3440640
usable_bytes 46579712
space_refusals 0
grow_state idle
grow_target_bytes 0
grow_filled_bytes 0
grows 0
grow_failures 0
disk_free_bytes 33889746944
archive /.../archive/4ac4152a4840eef4f41c22a129d5b876-d12ca9802e04ae842c57c7243678f386
archive_start_lsn 36864
archived_lsn 36864
archive_behind_bytes 0
archive_segments 0
archive_stalled 0
connections delivery 0
connections reader 0
slot 33 role 2 requests 1 snapshot_age_ms 0
```

`log_used` against `log_capacity` is the commit log ring's fill;
`clock_gap_ms` is how far the wall clock is behind the store clock;
`checkpoints`, `groups` (writer commit groups) and `maintenance` count
since start; `checkpoint_parts` counts the syncs in which pages were
written ahead of a checkpoint, commits between them;
`migration` is `none`, `prepared`, `begun`, `ready` or
`failed`; `holds` counts backups, exports and verifies holding a
checkpoint; `barrier` is 1 while new connections are kept out. The
`archive` lines appear only with an archive. Each occupied connection
slot gets a `slot` line with its role's index (the admin's is the one
past the configured roles), its request count and its snapshot's age.

The space lines are in bytes:

- `size_bytes`: the store's size. The file can be longer while a
  growth fills it.
- `size_max_bytes`: the largest the server grows it to: `max-size`, or
  the store's size if that is larger or `max-size` is 0.
- `prefix_bytes`: the superblocks and the log area, ahead of the data.
- `used_bytes`: holding the newest state: rows, indexes, blobs.
- `pending_bytes`: freed by writes, and free again after a checkpoint,
  or once the snapshot, backup or export that needs it ends.
- `upload_bytes`: held by uploads in progress and tickets not yet used.
- `free_bytes`: free now.
- `reserve_bytes`: kept back from ordinary writes, for deletes,
  maintenance and checkpoints.
- `usable_bytes`: free less the reserve: what ordinary writes can
  still take.
- `space_refusals`: transactions and uploads refused `Space` since the
  server started.

`prefix_bytes`, `used_bytes`, `pending_bytes`, `upload_bytes` and
`free_bytes` add up to `size_bytes` exactly.

Then the growth ("Disk full and growing"):

- `grow_state`: `idle`; `filling` while a growth appends to the file;
  `waiting` after the filesystem refused a fill, or after a start that
  found a growth unfinished; `at-max` once the store is within the
  least growth ("Disk full and growing") of `size_max_bytes`; `off`
  under `max-size 0`.
- `grow_target_bytes`: the size a growth fills toward, 0 when none.
- `grow_filled_bytes`: appended past `size_bytes` and not yet the
  store's; a checkpoint makes it so.
- `grows`: publishes that raised `size_bytes` since start. A growth is
  published at its end, and in part by any checkpoint during its fill
  that can publish the least growth or more and leave as much for the
  end, so one growth can count more than once. It is counted when the
  server sees the publish, which can be a moment after `size_bytes`
  shows it.
- `grow_failures`: fills the filesystem refused since start.
- `disk_free_bytes`: left on the disk of the store, for a growth or for
  a copy, 0 if it does not say.

To see fullness coming: `usable_bytes` falling toward 0, against
`size_max_bytes` less `size_bytes` for what growth can still add. Once
`free_bytes` is under `reserve_bytes`, so that `usable_bytes` is 0,
every insert is refused. Some are refused a little sooner: a
transaction with a receipt, as every client's is, or one the server
commits in a group after others, can be refused with about 17 blocks
(136 KiB) usable for each table, index or receipt tree its group
changed.
`pending_bytes` high while `holds` or `snapshots` is not 0 says a
reader is keeping space from being reused.

`space_refusals` counts full-store and fragmented-upload
refusals. It includes only the
refusals that `Space` answers. A refusal for room that a checkpoint
or a reader's end would give back is answered `Busy` and not counted:
for that, watch `usable_bytes` at 0 while `pending_bytes` is high.

### Verify

`verify --run` checks a served store from a held checkpoint;
`verify --store` checks one no process serves. Both walk every tree,
blob and receipt and print a state digest, which is the same for the
same logical content in any copy, restored or imported:

```text
$ td-db-server verify --run $RUN
tree 0 kind 0: 13 rows, 1 pages, 702 bytes
...
physical: 13 trees, 12 pages, 24 rows, 1 blobs of 48 bytes, 3 receipts, 2067 blocks reached, 0 findings
schema: 3 rows, 1 blobs, 0 problems
commit 4
state fff78cebb5963db314427ad23f7fa09b0fbd5a5a64d305c1979d7e5a324a3ee9
receipts 64f5a00e118fa10dcae07b7f54a441a710fe23bf34d244fd4e93fd19c1b066b3
findings 0
verify: commit 4 findings 0 state fff78ceb... receipts 64f5a00e...
```

Any finding exits 1. The digest and the per-tree report are §17's.

### Backup and restore

A backup is a physical image of a checkpoint, streamed while the server
keeps writing (§17 "Backup, shipping and export"). It is written to a
new 0600 file, removed unless the stream completes:

```text
$ td-db-server backup --run $RUN --out mail.bak
backup of commit 4: 6 frames, 15 blocks
$ td-db-server verify-backup --in mail.bak
backup of store 4ac4152a4840eef4f41c22a129d5b876 at commit 4: 6 frames, 3 runs, 15 blocks, chain 2926b9d7218e52bb53b99d4ca8bfc118
$ td-db-server restore --in mail.bak --store restored.store
...
findings 0
restored commit 4 of store 4ac4152a4840eef4f41c22a129d5b876: 15 blocks; the barrier is set
```

Only one backup, export or online verify runs at a time. The checkpoint
a backup holds keeps the blocks it replaced until the backup ends or
`backup-max-ms` passes; under space pressure the server revokes the
hold rather than refuse writes, and the backup fails.

A restored store has a new epoch and its **barrier** set: it serves,
but every client's `Hello` is refused `Barrier` until the operator
clears it, so nothing writes to a restored copy by accident. Clients
must reconnect and use the new epoch:

```text
$ td-db-server barrier --run $RUN --clear
barrier set or cleared at commit 4
```

`--set` sets it on a running server, but it only refuses new `Hello`s:
connections already bound keep working. To shut clients out at once,
set it and then restart the server (or the clients).

`restore` makes the new store the backup's size; `--size` makes it
larger (a smaller size is refused: "a size of 8388608 bytes under the
backup's store of 16777216").

### External immutable files

For services with the `external_objects` inventory in [§17](DESIGN.md#17-backup-shipping-and-export),
back up the logical export and the files named by that exact export
together. Keep the source files immutable and suspend any collection
until copying completes. Writers may continue to register new files.

```sh
td-db-server export --run "$RUN" --out saved.export
td-db-server copy-objects --in saved.export --dir objects --out saved.objects
td-db-server verify-objects --in saved.export --dir saved.objects
```

Use a fresh destination in a private parent. To restore, verify the
saved files, import the paired export and make the saved files
available to the service before clearing the barrier. The physical
`backup` command by itself contains only the database. A later export
can describe different files from those a physical backup or archived
commit needs.

### Export and import

An export is a canonical logical dump: schema, rows by table in key
order, and the blobs they reference. The same state gives the same
bytes. It is the way to shrink a store, move to a schema change that
cannot be made online, or check one store against another.

```text
$ td-db-server export --run $RUN --out mail.export
export of commit 4: 17 frames, 3567 bytes, state fff78ceb..., sha256 4a6e726d...
$ td-db-server verify-export --in mail.export
export of store 4ac4152a4840eef4f41c22a129d5b876 at commit 4 version 1: 17 frames, 2 tables, 3 rows, 1 blobs, state fff78ceb..., sha256 4a6e726d...
$ td-db-server import --in mail.export --store imported.store --size 64M
...
imported commit 4 of store 4ac4152a4840eef4f41c22a129d5b876: 2 tables, 3 rows, 0 left out, 1 uploads; epoch c742427c8f867dcf48d5a8957d822b89, state fff78ceb...; the barrier is set
```

`export --store FILE --out FILE` exports a stopped store. `import`
creates a new store (`--size` and `--log` as for `create`) and loads
every row through the normal insert path, so every index and constraint
is rebuilt and checked. A trigram index on a blob column is rebuilt from
each blob's bytes as a client's upload of them builds it: a search finds
an imported row by its trigrams, and only a blob past 65,536 distinct
trigrams is a candidate of every search. The state digest matches the
export's when the schema is the same. With `--schema FILE` it imports
into a later version, matching columns by name; columns or tables the
new version removed must be named with `--drop`:

```text
$ td-db-server import --in mail.export --store v3.store --schema mail-v3.tdb
td-db-server: v3.store: a column the target schema lacks, not dropped
column messages.seen: the target schema's table has none; --drop messages.seen to leave it out
$ td-db-server import --in mail.export --store v3.store --schema mail-v3.tdb --drop messages.seen
imported commit 4 of store 4ac4152a4840eef4f41c22a129d5b876: 2 tables, 3 rows, 0 left out, 1 uploads; epoch d0580e07...; the barrier is set
```

Receipts are not exported. An imported store has a new epoch and its
barrier set, as a restored one does. The new store's directory must be
private to the importing user (§17 lists the exact rule).

### Log archive and point-in-time recovery

With the archive on, the server copies every durable commit log entry,
and the blobs they link, into an archive directory as it goes. A backup
plus the archive since it can rebuild the store as of any later commit
or time (§17, its **Log archive** and **Point-in-time recovery**
items).

Turn it on with the server stopped, then name the directory in the
configuration. The directory must be absolute and private to the
server's user:

```text
$ mkdir -m 700 /srv/tddb/archive
$ td-db-server archive-enable --store mail.store --dir /srv/tddb/archive
archived from LSN 36864, commit 9, into /srv/tddb/archive/4ac4152a4840eef4f41c22a129d5b876-d12ca9802e04ae842c57c7243678f386
$ echo 'archive /srv/tddb/archive' >> td-db.conf
```

The archive lives in a subdirectory named for the store and its epoch.
A store and its configuration must agree; starting with the flag set
and no `archive` line is refused:

```text
td-db-server: mail.store: the store's log is archived and the configuration names no archive: name its directory, or archive-disable the store
```

Take a backup as the base, let the server run, and recover into a new
store whenever needed, to the end of the archive, to a commit, or to a
time in milliseconds since the epoch. Recovery may run beside the
server:

```text
$ td-db-server backup --run $RUN --out base.bak
backup of commit 9: 5 frames, 16 blocks
$ td-db-server verify-archive --dir /srv/tddb/archive/4ac4152a...-d12ca980...
archive: store 4ac4152a4840eef4f41c22a129d5b876, epoch d12ca9802e04ae842c57c7243678f386, from LSN 36864, commit 9
segment seg-0000000000009000: 1 entries, LSN 36864 to 40960, commits 9 to 10
segment seg-000000000000a000: 1 entries, LSN 40960 to 45056, commits 10 to 11
segment seg-000000000000b000: 1 entries, LSN 45056 to 49152, commits 11 to 12
segments 3, entries 3, blob links 0, to LSN 49152, commit 12, findings 0
$ td-db-server recover --backup base.bak --archive /srv/tddb/archive --store pitr.store --to-commit 11
...
findings 0
the archive as listed ends at LSN 49152, commit 12
recovered from commit 9 to commit 11 (2 entries, clock 1796777448465) under epoch d26fba1f2ca78104305a3a38c4a089c5; the barrier is set
$ td-db-server recover --backup base.bak --archive /srv/tddb/archive --store pitr2.store --to-time 1796777448479
...
```

`--archive` takes the archive directory or its epoch subdirectory, and
`--size` grows the recovered store as for `restore`. The recovered
store has a new epoch, its barrier set, and no archive.

The recovered store starts at the backup's size (or `--size`) and grows
as the replay needs room, so a backup taken before the server's store
grew needs no `--size`. When an entry does not fit, even after a
checkpoint, or the free space is in too many pieces for one of its
blobs, the recovery grows the store by the most of an eighth of its
size, the least growth ("Disk full and growing"), and the entry's blobs
plus the least growth, and says so. The last line below is a 24 MiB blob
replayed into an 8 MiB store:

```text
$ td-db-server recover --backup base.bak --archive /srv/tddb/archive --store pitr.store
an entry past the store's room: growing it from 8388608 to 17301504 bytes, at most 17301504
an entry past the store's room: growing it from 17301504 to 26214400 bytes, at most 34603008
...
an entry past the store's room: growing it from 8388608 to 41943040 bytes, at most 41943040
```

"At most" is the largest size that pass's memory is sized for: twice
the store's size, or the growth's target when that is more. The first
pass's is the store's own size, so a recovery's memory follows the
store, and a primary that never grew recovers at its size.

`--max-size N` caps the growth (whole 8 KiB blocks, by default and at
most the 1 TiB ceiling). As with a server's `max-size`, one at or
under the backup's size, `0` among them, means the store never grows,
and `--size` past it is refused. A replay that needs more than it
allows is refused, and nothing is made:

```text
td-db-server: pitr.store: the replay needs more room than --max-size 16777216 allows, the store at 16777216 bytes: nothing is made; recover with a larger --max-size
```

`prune-archive` removes what recovery from a given backup (and later
ones) no longer needs. It needs the server stopped; while it runs it
answers "another process holds the archive":

```text
$ td-db-server prune-archive --dir /srv/tddb/archive/4ac4152a...-d12ca980... --before base.bak
pruned 0 segments and 1 blobs; the archive starts at LSN 36864, commit 9
```

`archive-disable --store FILE` turns the archive off on a stopped
store and leaves the directory as it is:

```text
$ td-db-server archive-disable --store mail.store
the log is no longer archived
```

There is no best-effort archive. A failed archive step is logged,
`stats` shows `archive_stalled 1`, and it is retried every second; the
log ring is never reclaimed past what the archive holds, so a long
stall fills the log and writes are refused `Busy` (`log full`) rather
than lose history.

### Checkpoints

The server checkpoints by itself: when the log ring is a quarter used,
half the cache is dirty, a minute has passed with commits pending, and
on a few other triggers (§6 "Checkpoint"). `checkpoint` takes one now,
as `stop`, `backup`, `export`, `verify --run` and `barrier` each do, and
says at which commit; `stats` counts them:

```text
$ td-db-server checkpoint --run $RUN
checkpointed at commit 3
$ td-db-server stats --run $RUN | grep checkpoints
checkpoints 1
```

The log area defaults to a quarter of the
file, at most 256 MiB, at least 1 MiB (`--log` on `create` and
`import`); the ring holds half of it.

### Crashes and recovery

The store is crash-safe by construction: pages are copy-on-write and
never overwritten in place, every block and log entry carries a
checksum, and a commit is acknowledged only after its log entry is
synced (§7 "Recovery and I/O failure"). A killed server needs no repair
step. Its next start replays the log written since the last checkpoint
and replaces its stale sockets:

```text
$ kill -9 $SERVER_PID          # after commits 5 and 6 were acknowledged
$ td-db-server serve --store restored.store --run $RUN --config plain.conf
td-db-server: recovered to commit 6: 2 entries replayed
td-db-server: ready: 2 role sockets and the admin's
```

Damage a crash cannot explain (a durable log entry or page that fails
its checksum) is refused as `Corrupt` rather than guessed at; repair is
restore or point-in-time recovery. Any failed write or sync is fatal:
the store stops writing, answers every client `Fatal`, and the server
exits 1 for its supervisor to restart. SIGTERM is not caught; it is as
safe as a crash, and so is a stop in the middle of a growth.

### Disk full and growing

A served store grows by itself, up to `max-size` (64 GiB by default).
Every growth adds at least the least growth: 8 MiB, or 16 or 24 MiB
under a `max-size` past 507 / 1,014 GiB (what a checkpoint may need of
the free set at the maximum, in whole 8 MiB slices). Everywhere in
this guide "the least growth" is that figure.
When the room ordinary writes can still take falls under `grow-below`
(1 GiB by default, at most a quarter of the store), the server appends
`grow-step` of zeros to the file (1 GiB by default, at most the
store's size) and makes them the store's with a checkpoint. So the
default 8 GiB store grows a GiB at a time to 64 GiB, and a 16 MiB one
by 16 MiB whenever under 4 MiB is left. Room that a checkpoint or a
reader's end will give back counts as room here: deleting and writing
as much again does not grow the store.

A transaction or `blob_begin` that lacks blocks requests growth of at
least the shortfall and at least a step, and the server holds it until
there is room: a transaction up to its deadline, an upload up to its
timeout, at most 9 s. The client need not send it again and sees only a
slow answer. It is answered `Space` when that time is over, as it can be
before the least growth is filled on a disk under 1.2 MB/s, or under
2.2 MB/s for a transaction of 5 s: send it again after the growth. It is
answered `Space` at once when no growth can help: growth is off, the
store is at `max-size`, or the filesystem has no space.

An upload that the 64 largest runs of free blocks do not
hold requests growth by its whole size, and is held likewise: the
log says "an upload found its room in too many pieces". One refused while
another growth fills waits for that one first. With
`blob-max` up to 64 MiB, the default, such uploads grow the store by
little more than what is written meanwhile, deleted or given up blobs
included; with a larger one they grow it by more, and from near 512 MiB
on to `max-size`, if small uploads arrive all the time. At `max-size` a
store with scattered free blocks refuses large uploads until deletions
join some.

A refusal for room a checkpoint will free (`Busy`, "space awaits a
checkpoint") makes the server checkpoint at once; if a snapshot,
backup or export keeps that room from coming back, the store grows by
what is still lacking, rather than end a backup for space. Such a request
is held as above, and answered `Busy` if there is no room in time. A test
delivering half-MiB blobs into an 8 MiB store with `max-size 32M` logged:

```text
td-db-server: growing from 8388608 to 16777216 bytes: under grow-below
td-db-server: grew to 16777216 bytes in 41 ms
td-db-server: growing from 16777216 to 33554432 bytes: under grow-below
td-db-server: grew to 33554432 bytes in 86 ms
td-db-server: at max-size 33554432: the store will not grow again
td-db-server: space is low: 8380416 bytes usable of 33554432; the store cannot grow
td-db-server: a request was refused for space (1 since start)
```

The server appends up to 8 MiB at a time between commit groups, each
slice written and synced. The first is 128 KiB, and the next ones are
sized by the disk's speed to take about half a second, so that a commit
waits behind the bytes of at most one slice, 1 s of them at most on a
disk of 256 KiB/s or more. The next slice starts only once as long as the
last one took has passed, at most 1 s, or an eighth of that while a
request is held for the room, so a growth nobody waits for takes at most
half the writer's time (DESIGN §20 measured a commit's median unchanged
and its p99 at 65 ms beside a fill). Any
checkpoint during a fill, such as a busy writer's, publishes what is
filled up to the least growth short of the target, once that is the
least growth or more, so a growth can be published in parts, each a
"grew to" line naming the size so far. `stats` shows a growth:
`grow_state` `filling`, `grow_target_bytes`, and `grow_filled_bytes`
appended and not yet the store's. A request that lacks more than the
growth under way will give raises its target, and the log says "growth
raised to N bytes".

To grow now, or past what the triggers would, ask the server:

```text
$ td-db-server grow --run $RUN --to 48M --wait
growing from 16777216 to 50331648 bytes, at most 68719476736
grew to 50331648 bytes
```

Without `--wait` it returns at once; with it, it reads `stats` each
second until the size is reached (exit 0), or exits 1 saying why not:
the growth waits for the filesystem, growth is off, the store is at its
maximum, or the growth ended short (idle with nothing filled at two
readings in a row, or idle and unchanged for 30 s). A store filled to
`--to` but not yet published says that, and `--wait` waits for the
checkpoint, which publishes once at least the least growth is filled
past the size (otherwise `--wait` ends saying the growth ended short). A
store already at least `--to` with no growth under way says so, and
`--wait` returns at once:

```text
$ td-db-server grow --run $RUN --to 8M --wait
already 16777216 bytes, at most 33554432
```

`--to` at or under what is already filled ends a growth under way
there, and the log says "growth ended at N bytes by the admin's
request". It does not stop automatic growth, which starts again while
its trigger holds. Here a growth waited on a full filesystem:

```text
$ td-db-server grow --run $RUN --to 16M
the growth under way ended at what it filled, 16777216 bytes or more; the store is 16777216 bytes until a checkpoint publishes it, at most 33554432; automatic growth starts again while a trigger holds (grow-step 0 stops it)
```

`--to` past the maximum, less than the least growth past the store's
size, not in whole 8 KiB blocks, or under `max-size 0` is refused,
saying which: under `max-size 1T`, `--to 16M` from 8 MiB is less than
the least growth, 24 MiB.

To turn growth off, set `max-size 0` and restart: the store keeps its
size, `grow_state` says `off`, and a full store refuses with `Space`
and nothing more. `grow-step 0` stops automatic growth and leaves
`grow --run`. A `max-size` under the store's size serves the store at
its size, and the start says so:

```text
td-db-server: max-size 4194304 is under the store's 8388608: the store will not grow
```

With no `max-size` line, a store created past the default 64 GiB says
instead `the store's N bytes are past the default max-size,
68719476736: it will not grow unless a max-size line names more`. A
store that grows to within the least growth of `max-size` without
reaching it
stays there, and says `within the least growth of max-size N, at M`.

When the filesystem is full, a slice it refuses (`ENOSPC`, `EDQUOT` or
`EFBIG`) leaves the store serving at its size. The growth waits 1 s,
then 2, doubling to 60 s, and tries again toward the same target, so it
takes space as you free it. What it filled is published up to the least
growth short of the target, if that amounts to the least growth; an
orderly stop ends the growth and publishes all it filled, but for less
than the least growth, which stays past the store's size and the stop
line says. A failed sync is fatal, as any failed sync is. Here a
file-size limit stood in for a full filesystem, at 20 MiB under a 16 MiB
store:

```text
$ td-db-server grow --run $RUN --to 32M --wait
growing from 16777216 to 33554432 bytes, at most 67108864
td-db-server: the growth waits: no space on the filesystem, at 16777216 bytes of the 33554432 asked for
$ td-db-server stop --run $RUN
the store is free at commit 0
$ cat td-db.log
...
td-db-server: growing from 16777216 to 33554432 bytes: the admin's request
td-db-server: growth stopped at 16777216 of 33554432 bytes: no space on the filesystem; again in 1 s
td-db-server: stopping: growth to 33554432 left at 16777216
td-db-server: stopped
```

An orderly stop publishes what a growth filled, whole slices, and says
the target it did not reach. A growth that did not finish, refused
or killed part way, leaves bytes past the store's size in the file. They are never read.
The next start logs their length and waits 60 s before growing again,
in case what stopped the growth would stop it again at once; `grow
--run` ends the wait, and the next growth writes over them. Nothing
shortens the file:

```text
td-db-server: 4194304 bytes past the store's size, 16777216: a growth did not finish; growth waits 60 s
td-db-server: ready: 2 role sockets and the admin's
$ td-db-server grow --run $RUN --to 32M --wait
growing from 16777216 to 33554432 bytes, at most 67108864
grew to 33554432 bytes
```

A growth that kills the server every time, such as one past a
file-size limit ("Running it as a service user"), restarts and waits a
minute each time; set `max-size 0` or `grow-step 0` until it is fixed.

Raise `max-size` before the store is full. A store keeps free a block
for each page of the free set at its maximum, 131 blocks (1 MiB) at
64 GiB and 2,069 (16 MiB) at 1 TiB, and grows by at least that in
whole 8 MiB slices. Restarted with a larger `max-size`, a store with
less free than that refuses writes, deletes too, until it has grown,
which it starts at once by itself (with `grow-step 0`, by `grow
--run`): so an 8 MiB store under `max-size 1T` first grows by at least
24 MiB.

To grow past `max-size`, raise it and restart, or stop the server and
grow the file offline (4 MiB to 1 TiB, by at least the least growth
at the new size, in whole 8 KiB blocks;
`restore` and `recover` with a larger `--size` grow the same way, and
refuse a `--size` that growth would refuse before they copy anything;
`recover` also grows as its replay needs, up to `--max-size`):

```text
$ td-db-server stop --run $RUN
the store is free at commit 5
$ td-db-server grow --store small.store --to 16M
```

The offline `grow` appends 8 MiB at a time with no pause and makes the
new size the store's with a checkpoint every 1 GiB and at the end. If
the filesystem runs out of room part way, `grow` stops with an error
naming the size the store kept, and the store serves at that size.

The store keeps a reserve (2% of the store, more for a small one and at
most 2.56 GiB) that ordinary writes never take and receipt-less deletes
and maintenance may use, so a full store can still free space (§6 "Free
set"). To shrink a store, export it and import into a smaller one.

### Memory

The server takes all its memory when it starts, sized from the
configuration and the schema limits (§10 "Memory"), and `stats` reports
it as `memory_bytes`. With the default configuration and the example
schema it was 154,736,935 bytes (resident 229 MiB, 136 threads); with
the quick start's 32 connections and 2,048 cache frames, 74,823,463.
The main levers are `connections` (each slot has about 821 KiB of
buffers and a 1 MiB thread stack) and `cache-frames` (8,280 bytes each).
A transaction stopped by its 256 storage reads gets
`Aborted(ReadBudget)`. A bounded resend can make progress while
those pages stay cached. A fixed `Budget` refusal, including a
foreign key limit, needs a smaller transaction. A program that
reads more distinct pages than half of `cache-frames`, the
`txn_pages` that `Ready`'s limits report, is `Aborted(Footprint)`
instead, at that page and at every send after: send a smaller
transaction, or serve it with a larger cache (§12, the resend
contract). During application the unsealed writes also have half
the cache. Size it for the larger of the read and write allowances
needed. A transaction exceeding a fresh group's allocation allowance
or filling an empty release queue can also get `Footprint` at call 0.
Shrink the transaction for these fixed limits.
The free set is sized at start for `max-size`: 96 KiB for each GiB of
it, 6 MiB at the default 64 GiB and 96 MiB at the 1 TiB ceiling, of
which the part past the store's size is touched only as the store
grows into it. A backup, export or verify holds a bit for each block
more, 16 KiB a GiB; the budget's 8 MiB for it covers stores up to
481 GiB, and past that the server admits it for `max-size`, 8.5 MiB
more at 1 TiB.
An exhausted arena answers `Busy`, `Budget` or `TooLarge`; nothing grows
under load.

### Logs

The server logs to standard error, one line per event, cut at 255
bytes and at most 32 lines a second; nothing is logged per request.
The lines seen in this guide's runs:

```text
td-db-server: recovered to commit 4: 0 entries replayed
td-db-server: ready: 2 role sockets and the admin's
td-db-server: activated version 2
td-db-server: stopped
```

Growth logs each start and why, each growth published, and what goes
wrong ("Disk full and growing" has them in context):

```text
td-db-server: growing from 8388608 to 16777216 bytes: under grow-below
td-db-server: growing from 8388608 to 16777216 bytes: a request lacked 1916928
td-db-server: growing from 16777216 to 25165824 bytes: 4276224 still lacking after a checkpoint
td-db-server: growing from 16777216 to 50331648 bytes: the admin's request
td-db-server: grew to 50331648 bytes in 183 ms
td-db-server: growth stopped at 16777216 of 33554432 bytes: no space on the filesystem; again in 1 s
td-db-server: growth raised to 41943040 bytes
td-db-server: growth ended at 16777216 bytes by the admin's request
td-db-server: at max-size 33554432: the store will not grow again
td-db-server: within the least growth of max-size 33554432, at 29360128: the store will not grow again
td-db-server: space is low: 8380416 bytes usable of 33554432; the store cannot grow
td-db-server: a request was refused for space (1 since start)
td-db-server: stopping: growth to 33554432 left at 16777216
td-db-server: stopping: 8388608 bytes filled past the store's size left unpublished
td-db-server: 4194304 bytes past the store's size, 16777216: a growth did not finish; growth waits 60 s
td-db-server: max-size 4194304 is under the store's 8388608: the store will not grow
```

"Growth stopped" is said at the first refusal of a growth and then at
most once a minute; "space is low" once, and again only after usable
space has been over twice the threshold. All space refusals share one
log line at most once a minute, those that start a growth among them.
Check the client result and `space_refusals` for refusals between lines.

A failed start says what failed and exits 1 (2 for configuration
errors); see "Troubleshooting".

## Performance

DESIGN §20 "Benchmarks and unsafe surfaces" records full runs on a
Ryzen 7 5700G with NVMe under btrfs. In short:

| Measure | Median |
| --- | --- |
| Commit of one transaction | the device sync (8.8 ms there) plus 150 µs |
| Group of 64 transactions | 11.2 ms, 5,730 transactions a second |
| Cached point query over the socket | 25.8 µs |
| 128-row keyset page | 106 µs |
| Substring search, 330 hits / 3,300 hits (5 pages) / none | 0.70 / 7.14 / 0.097 ms |
| Receive a 75 KiB message (upload, rows, index, receipt) | 20.4 ms |
| 256 readers' point queries | 260,668 a second, none `Busy` |
| Recovery of a full default log ring | 0.9 to 3.8 s |
| Backup / export | 849 / 96 MiB/s |

The device sync bounds a commit, so throughput comes from grouping
concurrent transactions. Trigram-indexed inserts are bound by the
background merge: a bulk load ran at 161 rows a second. Against
PostgreSQL 17 on the same host, a single point query was at parity and
per-row costs were higher as then measured; td-db has since cut its
per-row cost and PostgreSQL was not run again (§20, "Against
PostgreSQL").

Run the benchmark yourself:

```text
td-db-bench --quick all --dir $XDG_RUNTIME_DIR
td-db-bench all --dir DIR
```

`--quick` runs every case a few times at small sizes and checks that
each reports, in about a second; its figures mean nothing, and its
extrapolated recovery targets print `MISSED`. A full run takes about 15
minutes and 600 MiB of disk in `DIR` (`grow` a further 400 MiB at
once). Groups are `node`, `checksum`, `trigram`, `commit`,
`recovery`, `grow` and `mta`; `mta` starts a real server,
so `--dir` must be short enough for its socket paths
("the server's socket paths pass 107 bytes: give a shorter --dir") and
pass the server's run directory checks (`$XDG_RUNTIME_DIR` does,
`/tmp` does not). Put
`--dir` on the disk you mean to measure: the header says which file
system the stores were on.

## Testing and reliability

td-db is tested in the style of TigerBeetle: a deterministic simulation
drives the engine over a simulated disk that crashes, tears writes,
fails syncs, cuts power and rots sectors, while an in-memory model of
the expected contents runs beside it (§19 "Testing"). After every group
and every recovery the oracles check that the contents match the model,
that every acknowledged commit survived, that receipts agree with what
was applied, and that `verify` passes. Half of all runs end with damage
past what the design tolerates, where every answer must be the model's,
`Corrupt` or a refusal, never a wrong one.

`td-db-sim` runs it outside the test suite:

```text
$ td-db-sim --seed 42
td-db-sim: ok seed 42 steps 424: 263 groups, 383 commits, 0 refused, 34 checkpoints (0 refused), 21 restarts (18 crashes, 0 recovery cuts), faults: 15 power, 7 sync, 8 write, 9 tolerated damage; 104 queries, 29 blobs, 2 splits, 2 merges, ring wrapped; damaged: answered
$ td-db-sim --soak --seconds 20 --from 1000
td-db-sim: soak from seed 1000, 400 steps a run
td-db-sim: 34 runs, seeds 1000..=1033, 10 s
td-db-sim: 64 runs, seeds 1000..=1063, 20 s
td-db-sim: ok 64 runs, seeds 1000..1064, 20 s: 43546 commits, 1279 crashes, 161 recovery cuts, 1009 power, 617 sync and 417 write faults, 644 tolerated damage, 32 damaged runs (11 refused)
```

`--soak` without `--runs` or `--seconds` runs until stopped. A failure
prints the seed and the command that replays it; a run is determined by
its seed alone. The crates' own tests add crash-point enumeration,
planner and executor models, the wire codec, and end-to-end tests of
the server binary (`td-db-server/tests/process.rs`).

## Troubleshooting

Messages are as the programs print them.

| Message | Meaning |
| --- | --- |
| `schema: does not validate at L:C (KIND): ...` / `schema: does not plan at L:C (KIND): ...` (from `create`), `the target schema: does not validate at ...` / `does not plan at ...` (from `import --schema`), `refused: the source does not validate at ...` / `does not plan at ...` (from `prepare`) | The schema's first error, at line L, column C, with the kind of rule it broke (§13). |
| `... does not fit a schema's memory to validate` / `... to plan` | The source is too large for the memory a schema is given (32 MiB on a server): split long statements or drop unused ones. |
| `refused: the migration is refused at L:C (KIND): ...` / `refused: the migration is refused (Lineage): ...` (from `prepare`) | `Lineage`: not the next version, or another store's (of the whole source, so no place); `Offline`: a change that cannot be made online ("Changing the schema"); `Build`: an index it cannot build; `Program`: a migration command of the last version declared again. |
| `the catalog does not fit a schema's memory` (from `prepare`, `create` or `import --schema`) | The new version's catalog does not fit the memory a schema is given (32 MiB on a server): shrink the schema. |
| `its trees pass the 4,093 a store holds` | The schema's tables and indexes need more trees than a store holds: shrink the schema. |
| `role ids` / `statement ids` / `row formats` / `tree ids past u32` (from `prepare`) | The store has used up a kind of persistent id over its migrations: export it and import it into a new store. |
| `a store's first version declares no migration command` (from `create`) | A store's first version declares its migration commands only in a later version. |
| `refused: the catalog: ...` / `a catalog of unknown format N` (from `prepare`) | The server could not read the store's own catalog: a damaged store, or one a newer server wrote. Run `verify`. |
| `refused: begin it first` / `refused: its builds are not done` | The prepared migration has builds: run `begin`, then wait for `migration ready` in `stats`. |
| `unsupported store format: superblock format` (at open) | A td-db of another store format made the store (§3): a build opens only its own. Export it with the build that made it and import the export with this one. |
| `a malformed backup: a superblock of another store format` (from `restore` or `verify-backup`) | The backup was taken by a td-db of another store format (§3), and is refused before anything is written. Restore it with the build that took it, export, and import the export with this one. |
| `another process holds the store` | A server (or another command) has the store open. Stop it; `stop` returns once the store is free. |
| `another process holds the archive` | `prune-archive` while the server runs. Stop it first. |
| `a btrfs store must be no-copy-on-write (DESIGN.md §3)` | The file was copied with `cp` or similar onto btrfs and lost the flag. Use backup and restore, or export and import, to move a store. |
| `invalid: store size` / `invalid: log size` | `--size` outside 4 MiB to 1 TiB, or `--log` outside 1 MiB to a quarter of the store; or a `grow --to` past 1 TiB. |
| `create: File exists (os error 17)` / `the store exists` | `create`, `restore`, `import` and `recover` make a new file and never overwrite one. |
| `configuration line N: ...` | The configuration's line N; line 0 is a whole-file rule ("Configuration reference"). |
| `the store's log is archived and the configuration names no archive: ...` | Add the `archive` line, or `archive-disable` the store. |
| `DIR: not a directory of the server's that only it writes` | The run directory must be the server user's (not one root made and did not hand over) and not group- or other-writable. |
| `the run directory must be absolute, with no . or .. component and no trailing slash, within 107 bytes`, `past the 107 bytes a socket path takes` (from `serve`), `.../admin/socket: invalid Unix socket pathname` (from an admin command) | The `--run` path is relative, has a `.` or `..` component or a trailing slash, or makes a socket path past 107 bytes. Give an absolute, plain, short one. |
| `a directory above the run directory: ...` (`No such file or directory` or `Permission denied`) (from `serve`) | A directory above `--run` is missing or cannot be searched. Make it, or give another `--run`. |
| `clients would refuse it: ...` (from `serve`) | The run directory sits under a directory a group or others can write, such as `/tmp`, or one owned by another user. Move it ("Running it as a service user"). |
| `the server must not run as root` | Run it as a user of its own ("Running it as a service user"). |
| `the server's user could not be determined` | `/proc/self` reads as root's while the process runs as another user: it is not dumpable (a setuid or capability-raised start). Start it plainly as its own user. |
| `Unix socket is neither private nor a trusted group-shared endpoint` (client) | `td_fs::check_server_socket` refused the socket: the client is neither the server's user, root nor a member of the role's group, or the run directory changed after the server started ("Running it as a service user"). |
| `RUN/admin/socket: No such file or directory` | No server serves that run directory, or it is still starting: retry. |
| `RUN/ROLE: the socket directory's group: Operation not permitted` | The server's user is not a member of that role's `group`. |
| `Busy: connections` | The role's quota, or the free slots, are used up. |
| `Refused(SchemaChanged)` at `Hello` | The client's schema file is not the store's active version (or the store has none). |
| `Refused(Denied)`, `a role the schema does not declare` | The configuration names a role the schema lacks. |
| `Refused(Denied)`, `not granted` | The role is not in the statement's `for` list. |
| `Refused(Barrier)` | At `Hello`: the store was restored, recovered or imported, or the operator ran `barrier --set`; clear it with `barrier --clear`. |
| `Aborted(Space)` from `blob_begin`, or a transaction aborted `Space` | Too few blocks are free, or an upload would need more than 64 extents of them. The store grows by itself for either: retry after the growth. If `grow_state` is `off` or `at-max`, raise `max-size` and restart, or grow it offline ("Disk full and growing"); a smaller upload may also fit. For a block shortage at `blob_begin`, nothing held or awaiting a checkpoint would free room either; a transaction's `Space` does not count room uploads hold, so dropping your own unlinked uploads, or letting them expire, may let it fit (linking does not free room). |
| `refused: growth is off: max-size 0` / `refused: past the maximum, N bytes` / `refused: less than the least growth: at least N bytes` / `refused: a size in whole 8 KiB blocks` (from `grow --run`) | The `--to` the server cannot grow to: raise `max-size` and restart for the first two, or give a size at least the one named, in whole 8 KiB blocks. |
| `the growth waits: no space on the filesystem, ...` (from `grow --run --wait`), `growth stopped at ... no space on the filesystem` (log) | The filesystem refused the fill. Free space or grow the filesystem: the growth tries again by itself, within a minute. |
| `N bytes past the store's size, ...: a growth did not finish; growth waits 60 s` (log) | A growth was stopped, killed or refused part way. Nothing is lost; the store grows again after a minute, or at once with `grow --run`. If it recurs at every start, look for a file-size limit or a filesystem that fails writes ("Running it as a service user"). |
| `max-size N is under the store's M: the store will not grow`, `the store's M bytes are past the default max-size, ...` (log) | The store is larger than `max-size`; it serves at its size. Name a larger `max-size` to let it grow. |
| `the replay needs more room than --max-size N allows, ...` (from `recover`) | The replay grew the store as far as `--max-size` lets it and still needs more. Nothing was made; recover again with a larger `--max-size`, or none (the ceiling). |
| `--max-size N: in whole 8 KiB blocks, at most ... bytes` / `--size N is past --max-size M` (from `recover`) | Give a `--max-size` in whole 8 KiB blocks up to the ceiling, and at least `--size`. |
| `the filesystem refused space to grow the store for the replay: nothing is made: ...` (from `recover`) | The recovered store's filesystem is full, or a file-size limit applies: free space there, or recover onto another filesystem. |
| `the archive: the store refused an entry busy, REASON, after a checkpoint: nothing is made` (from `recover`) | A refusal a larger store does not mend, such as `release queue full`. Report it with the reason. |
| `configuration line 0: grow-step past max-size` and the other growth rules | See "Configuration reference": `max-size 0` takes no `grow-step` or `grow-below`, and neither may pass `max-size`. |
| `Busy: a commit holds the room` (from `blob_begin`) | A commit in progress counted on the room; it is back when the commit ends. Send it again after a pause. |
| `Busy: the uploads hold the room` (from `blob_begin`) | Uploads and tickets not yet linked hold the room, your own among them. Link or drop yours, or send it again after a pause. |
| `Busy: space awaits a checkpoint` (from `blob_begin` or a transaction) | Deletes freed the room and the checkpoint the refusal starts will reclaim it. Send it again after a pause. |
| `Busy`, `snapshot expired` | The `begin` snapshot is past its age; start the block again. |
| `Aborted { reason: Constraint(0), .. }` | A primary key, unique index, check or foreign key refused the write. A non-zero code is the schema's `abort` code. |

## Further reading

All in [`DESIGN.md`](DESIGN.md): §2 for the architecture on one page,
§3 for the store file, §12 for transactions and receipts, §13 for the
schema language and planning, §15 for migration, §16 for the server and
its protocol, §17 for backup, archive and export, §18 for every limit,
§19 for testing, §20 for measurements, and §21 for td-mta's mapping.
