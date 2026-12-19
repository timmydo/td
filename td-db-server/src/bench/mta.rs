//! td-mta's shapes (DESIGN.md §20, §21), driven as td-mta will drive
//! them: a `td-db-server` process serving a store of [`SCHEMA`], reached
//! over its role socket by td-db-client's `Client`, and over its admin
//! socket for backup, export and stats.

use super::{at, contains, per_second, ps, Bench, Fail, Line, Ps, Rng, Samples, Words};
use crate::catalog::digest;
use crate::config::Config;
use crate::server::admin::{self as adm, Reply};
use crate::server::{budget_limit, FixedPath};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetVec};
use td_db_client::client::{Class, Client, Continuation, Error, Outcome, Refusal};
use td_db_client::client::{Transport, TransportError};
use td_db_client::schema::Schema;
use td_db_client::wire::{self, Admin, Arg, CallIn, Row, TxnHead, BLOB_DATA_MAX, BUF};
use td_db_types::Value;

/// A small schema shaped as td-mta's tables are, holding what the
/// shapes need: messages with a blob body, mailbox membership rows with
/// flags, addresses, an account sequence and its change log, a routing
/// table claimed under leases, and a trigram-indexed search text.
const SCHEMA: &str = "store bench version 1;

role mta;
abort lost = 1;

table accounts {
    id bytes(16),
    sequence u64,
    primary key (id),
}

table messages {
    account bytes(16),
    id bytes(16),
    received time,
    size u32,
    body blob,
    primary key (account, id),
    foreign key (account) references accounts,
    trigram index by_body (account; body),
}

table members {
    account bytes(16),
    mailbox u32,
    uid u32,
    id bytes(16),
    flags u32,
    primary key (account, mailbox, uid),
    foreign key (account) references accounts,
}

table addresses {
    account bytes(16),
    id bytes(16),
    n u32,
    addr text(320),
    primary key (account, id, n),
}

table search {
    account bytes(16),
    id bytes(16),
    words text(1024),
    primary key (account, id),
    trigram index by_words (account; words),
}

table changes {
    account bytes(16),
    sequence u64,
    id bytes(16),
    primary key (account, sequence),
}

table routes {
    queue u8,
    id bytes(16),
    owner u32,
    lease_until time,
    primary key (queue, id),
}

command open_account(id bytes(16)) for mta {
    insert accounts (id, sequence) values ($id, 0) on conflict ignore;
}

command add_route(queue u8, id bytes(16)) for mta {
    insert routes (queue, id, owner, lease_until) values ($queue, $id, 0, 0);
}

command load(account bytes(16), mailbox u32, uid u32, id bytes(16),
             words text(1024)) for mta {
    insert members (account, mailbox, uid, id, flags)
        values ($account, $mailbox, $uid, $id, 0);
    insert search (account, id, words) values ($account, $id, $words);
}

command receive(account bytes(16), id bytes(16), received time, size u32,
                body blob, mailbox u32, uid u32, words text(1024),
                addrs [text(320); 8]) for mta {
    let seq = update accounts set sequence = sequence + 1
        where id = $account returning sequence;
    insert messages (account, id, received, size, body)
        values ($account, $id, $received, $size, $body);
    insert members (account, mailbox, uid, id, flags)
        values ($account, $mailbox, $uid, $id, 0);
    insert search (account, id, words) values ($account, $id, $words);
    for a, n in $addrs {
        insert addresses (account, id, n, addr) values ($account, $id, n, a);
    }
    insert changes (account, sequence, id) values ($account, seq, $id);
    return seq;
}

command flag(account bytes(16), mailbox u32, uids [u32; 256], flags u32)
        for mta {
    let seq = update accounts set sequence = sequence + 1
        where id = $account returning sequence;
    for u in $uids {
        update members set flags = $flags
            where account = $account and mailbox = $mailbox and uid = u;
    }
    return seq;
}

command claim(queue u8, me u32) for mta {
    let got = update routes set owner = $me, lease_until = now() + 30000
        where queue = $queue and lease_until < now()
        limit 16 scan 4096 returning id;
    return got;
}

command heartbeat(queue u8, id bytes(16), me u32) for mta {
    require one routes where queue = $queue and id = $id and owner = $me
        else lost;
    update routes set lease_until = now() + 30000
        where queue = $queue and id = $id;
}

command release(queue u8, ids [bytes(16); 16]) for mta {
    for r in $ids {
        update routes set owner = 0, lease_until = 0
            where queue = $queue and id = r;
    }
}

query meta(account bytes(16), id bytes(16)) for mta {
    select received, size from messages where account = $account and id = $id
}

query body(account bytes(16), id bytes(16)) for mta {
    select body from messages where account = $account and id = $id
}

query page(account bytes(16), mailbox u32, after u32) for mta {
    select uid, id, flags from members
    where account = $account and mailbox = $mailbox and uid > $after
    order by key limit 128
}

query find_body(account bytes(16), term text(64)) for mta {
    select id from messages where account = $account and body contains $term
    limit 4096 scan 40000
}

query find(account bytes(16), term text(64)) for mta {
    select id, words from search
    where account = $account and words contains $term
    limit 4096 scan 40000
}
";

const ACCOUNT: [u8; 16] = [0xac; 16];
/// The mailbox the search rows are members of, and the one received
/// messages go to.
const LOADED: u32 = 1;
const INBOX: u32 = 2;
const QUEUE: u8 = 1;
const ROUTES: u32 = 256;
const ME: u32 = 7;
/// A received message's body, and the one read back in chunks.
const MESSAGE: usize = 75 << 10;
const CHUNK: usize = 64 << 10;
const CHUNKS: usize = 8;
/// Terms planted in the search rows: one in a hundredth of them, as a
/// rare word is, one in a tenth, and one in none.
const RARE: &[u8] = b"guix";
const COMMON: &[u8] = b"zebra";
const ABSENT: &[u8] = b"qqzx";

fn rare(uid: u32) -> bool {
    uid % 100 == 37
}

fn common(uid: u32) -> bool {
    uid % 10 == 3
}

/// A message id: a tag and a number.
fn id(tag: u8, n: u64) -> [u8; 16] {
    let mut out = [tag; 16];
    let (_, low) = out.split_at_mut(8);
    low.copy_from_slice(&n.to_be_bytes());
    out
}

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

/// The served store's process. Dropped while it runs, it is asked to
/// stop and, failing that, killed by the pid it was started as.
struct Server {
    child: Option<Child>,
    pid: u32,
    config: Config,
    socket: FixedPath,
    admin: FixedPath,
    log: FixedPath,
}

impl Server {
    fn start(b: &Bench<'_>, connections: u32, size: u64, log: u64) -> Result<Self, Fail> {
        let schema = at(b.dir, "schema.tdb")?;
        let conf = at(b.dir, "server.conf")?;
        let store = at(b.dir, "mta.store")?;
        let run = at(b.dir, "r")?;
        let socket = at(b.dir, "r/mta/socket")?;
        let admin = at(b.dir, "r/admin/socket")?;
        let (schema, conf, store, run) = (
            schema.as_path(),
            conf.as_path(),
            store.as_path(),
            run.as_path(),
        );
        // The admin's socket is the longest the server binds.
        let longest = [&socket, &admin]
            .iter()
            .map(|p| p.as_path().as_os_str().len())
            .max()
            .unwrap_or(0);
        if longest > td_fs::SocketPath::MAX_LEN {
            return Err(Fail::Msg(
                "the server's socket paths pass 107 bytes: give a shorter --dir",
            ));
        }
        std::fs::write(schema, SCHEMA).map_err(|e| Fail::Io("the schema file", e))?;
        let gid = std::fs::metadata("/proc/self")
            .map_err(|e| Fail::Io("/proc/self", e))?
            .gid();
        let mut text = Line::new();
        // A fixed store, as the recorded runs measured (DESIGN.md §20).
        let _ = write!(
            text,
            "connections {connections}\nmax-size 0\nrole mta group {gid}\n"
        );
        let config = Config::parse(text.as_str()).map_err(|_| Fail::Msg("the server config"))?;
        std::fs::write(conf, text.as_str()).map_err(|e| Fail::Io("the server config", e))?;
        let (mut sz, mut lg) = (Line::new(), Line::new());
        let _ = write!(sz, "{size}");
        let _ = write!(lg, "{log}");
        let created = Command::new(b.server)
            .arg("create")
            .arg("--store")
            .arg(store)
            .arg("--size")
            .arg(sz.as_str())
            .arg("--log")
            .arg(lg.as_str())
            .arg("--schema")
            .arg(schema)
            .stdin(Stdio::null())
            .status()
            .map_err(|e| Fail::Io("td-db-server create", e))?;
        if !created.success() {
            return Err(Fail::Msg("td-db-server create failed"));
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(run)
            .map_err(|e| Fail::Io("the run directory", e))?;
        let log = at(b.dir, "server.log")?;
        let out = std::fs::File::create(log.as_path()).map_err(|e| Fail::Io("server.log", e))?;
        let child = Command::new(b.server)
            .arg("serve")
            .arg("--store")
            .arg(store)
            .arg("--run")
            .arg(run)
            .arg("--config")
            .arg(conf)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(out)
            .spawn()
            .map_err(|e| Fail::Io("td-db-server serve", e))?;
        let mut s = Server {
            pid: child.id(),
            child: Some(child),
            config,
            socket,
            admin,
            log,
        };
        let until = Instant::now() + Duration::from_secs(60);
        while UnixStream::connect(s.admin.as_path()).is_err() {
            let exited = match s.child.as_mut() {
                Some(c) => c.try_wait().map_err(|e| Fail::Io("the server", e))?,
                None => None,
            };
            let late = Instant::now() > until;
            if exited.is_some() || late {
                // Settled here, so the drop neither waits nor logs again:
                // an exited child is reaped, a late one killed by the pid
                // recorded at its spawn.
                if let Some(mut c) = s.child.take() {
                    if exited.is_none() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
                server_log(s.log.as_path());
                return Err(Fail::Msg(if late {
                    "the server did not start within 60 s"
                } else {
                    "the server exited at its start"
                }));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(s)
    }

    /// Admin request `kind` with `body` on a connection of its own, its
    /// answer read as `adm::call` reads it, each read waiting at most
    /// `wait`; and how long the admitted connection's call took. The
    /// server frees an admin slot only once that connection's thread
    /// sees its close, so one the harness closed a moment ago (the call
    /// before, or the start's probe) can still hold one of the admin's
    /// two, the longer the busier the host: the server then answers
    /// `Busy("connections")` before reading anything, and the request
    /// is made again on a new connection.
    fn call(
        &self,
        kind: Admin,
        body: &[u8],
        wait: Duration,
        buf: &mut [u8],
        sink: &mut dyn FnMut(&[u8]),
    ) -> Result<(Reply, Duration), Fail> {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let mut a = UnixStream::connect(self.admin.as_path())
                .map_err(|e| Fail::Io("the admin socket", e))?;
            a.set_read_timeout(Some(wait))
                .map_err(|e| Fail::Io("the admin socket", e))?;
            let t = Instant::now();
            let r = adm::call(&mut a, kind, body, buf, sink).map_err(|e| match e {
                adm::CallError::Io(e) => Fail::Io("an admin request", e),
                adm::CallError::Wire => Fail::Msg("an admin request: a malformed frame"),
            })?;
            let took = t.elapsed();
            match r {
                Reply::Other(wire::Kind::Busy, n)
                    if buf.get(..n) == Some(&b"connections"[..]) && Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                r => return Ok((r, took)),
            }
        }
    }

    /// `Stats`' value for `name`.
    fn stat(&self, budget: &Budget, name: &str) -> Result<u64, Fail> {
        let mut buf = BudgetVec::filled(budget, BUF, 0u8)?;
        let mut text = td_alloc::BudgetVec::with_capacity(budget, 64 << 10)?;
        let mut full = false;
        let (r, _) = self.call(
            Admin::Stats,
            &[],
            Duration::from_secs(600),
            &mut buf,
            &mut |b| {
                full |= text.try_extend_from_slice(b).is_err();
            },
        )?;
        if full || !matches!(r, Reply::Status(_)) {
            return Err(Fail::Msg("Stats"));
        }
        let value = text
            .split(|&c| c == b'\n')
            .filter_map(|l| std::str::from_utf8(l).ok())
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
            .and_then(|v| v.parse().ok());
        value.ok_or(Fail::Msg("a Stats line"))
    }

    /// Resident, peak resident and data-segment bytes (what
    /// `RLIMIT_DATA` counts), from `/proc`.
    fn memory(&self) -> Option<(u64, u64, u64)> {
        let mut path = Line::new();
        let _ = write!(path, "/proc/{}/status", self.pid);
        let status = td_fs::read_bounded(Path::new(path.as_str()), 64 << 10).ok()?;
        let kb = |key: &str| {
            status
                .split(|&c| c == b'\n')
                .filter_map(|l| std::str::from_utf8(l).ok())
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.trim().strip_suffix("kB"))
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|v| v << 10)
        };
        Some((kb("VmRSS:")?, kb("VmHWM:")?, kb("VmData:")?))
    }

    /// The orderly stop: the admin's `Checkpoint` with `STOP`, then the
    /// process's exit.
    fn stop(mut self) -> Result<(), Fail> {
        let r = self.end();
        self.child = None;
        r
    }

    fn end(&mut self) -> Result<(), Fail> {
        if self.child.is_none() {
            return Ok(());
        }
        let mut buf = [0u8; 4096];
        let _ = self.call(
            Admin::Checkpoint,
            &[adm::STOP],
            Duration::from_secs(60),
            &mut buf,
            &mut |_| {},
        );
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(_)) => {
                    server_log(self.log.as_path());
                    return Err(Fail::Msg("the server exited with a failure"));
                }
                Ok(None) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    // Its own pid, recorded at its start.
                    let _ = child.kill();
                    let _ = child.wait();
                    server_log(self.log.as_path());
                    return Err(Fail::Msg("the server did not stop; killed"));
                }
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// The server's log, to stderr, when it failed.
fn server_log(path: &Path) {
    if let Ok(text) = td_fs::read_bounded(path, 64 << 10) {
        let _ = std::io::stderr().write_all(b"td-db-bench: the server's log:\n");
        let _ = std::io::stderr().write_all(&text);
    }
}

/// A role connection, with what its transactions carry.
struct Conn<'s> {
    c: Client<'s, Sock>,
    epoch: [u8; 16],
    /// The store clock at connect, and when that was.
    now_ms: u64,
    at: Instant,
    /// Operation ids: a random half per connection, a counter.
    tag: [u8; 8],
    next: u64,
}

fn connect<'s>(socket: &Path, schema: &'s Schema<'s>, budget: &Budget) -> Result<Conn<'s>, Fail> {
    let s = UnixStream::connect(socket).map_err(|e| Fail::Io("the role socket", e))?;
    s.set_read_timeout(Some(Duration::from_secs(60)))
        .map_err(|e| Fail::Io("the role socket", e))?;
    let mut c =
        Client::new(Sock(s), schema, budget).map_err(|_| Fail::Memory("a client's buffer"))?;
    let ready = c
        .hello(&digest(SCHEMA.as_bytes()), "td-db-bench")
        .map_err(|e| Fail::Client("Hello", e))?;
    let now_ms = c.now().map_err(|e| Fail::Client("Now", e))?;
    let mut tag = [0u8; 8];
    td_primitives::random::fill(&mut tag).map_err(|_| Fail::Msg("no random source"))?;
    Ok(Conn {
        c,
        epoch: ready.store_epoch,
        now_ms,
        at: Instant::now(),
        tag,
        next: 0,
    })
}

impl Conn<'_> {
    fn statement(&self, name: &str) -> Result<u16, Fail> {
        self.c
            .statement(name)
            .ok_or(Fail::Msg("a statement the schema declares"))
    }

    /// One transaction of `calls`, with a receipt unless `bare`, sent
    /// again while the first send is answered `Busy`; each row of its
    /// result to `rows`.
    fn txn(
        &mut self,
        calls: &[CallIn<'_>],
        bare: bool,
        rows: &mut dyn FnMut(Row<'_>),
    ) -> Result<u32, Fail> {
        let mut op_id = [0u8; 16];
        if !bare {
            self.next += 1;
            let (t, n) = op_id.split_at_mut(8);
            t.copy_from_slice(&self.tag);
            n.copy_from_slice(&self.next.to_be_bytes());
        }
        let elapsed = u64::try_from(self.at.elapsed().as_millis()).unwrap_or(0);
        let head = TxnHead {
            op_id,
            epoch: self.epoch,
            expires_ms: self.now_ms + elapsed + 3_600_000,
            deadline_ms: 10_000,
        };
        let mut statements = [0u16; wire::CALLS_MAX];
        for (s, c) in statements.iter_mut().zip(calls) {
            *s = c.statement;
        }
        let statements = statements.get(..calls.len()).unwrap_or_default();
        let schema = self.c.schema();
        let mut busy = 0u32;
        loop {
            match self.c.txn(&head, calls) {
                Outcome::Committed { result, .. } => {
                    wire::results(schema, statements, result, &mut |_, r| rows(r))
                        .map_err(|_| Fail::Wrong("a transaction's result"))?;
                    return Ok(busy);
                }
                // A lost connection is the server gone: not retried.
                Outcome::NotSent(e) | Outcome::Unknown(e) => {
                    return Err(Fail::Client("a transaction", e))
                }
                o if o.class(false) == Class::Retry && busy < 100_000 => {
                    busy += 1;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Outcome::Aborted { .. } => return Err(Fail::Wrong("a transaction aborted")),
                Outcome::Refused(r) => {
                    return Err(Fail::Client("a transaction", Error::Refused(r)))
                }
            }
        }
    }

    /// Upload `data`: its ticket.
    fn upload(&mut self, data: &[u8]) -> Result<[u8; 32], Fail> {
        let e = |e| Fail::Client("an upload", e);
        self.c
            .blob_begin(data.len() as u64, &digest(data), 60_000)
            .map_err(e)?;
        for chunk in data.chunks(BLOB_DATA_MAX) {
            self.c.blob_data(chunk).map_err(e)?;
        }
        self.c.blob_end().map_err(e)
    }
}

/// What the load planted, to check the searches by.
struct Planted {
    rows: u32,
    rare: u32,
    common: u32,
}

pub(crate) fn run(b: &mut Bench<'_>) -> Result<(), Fail> {
    let readers = b.pick(256u32, 4);
    let connections = readers + 4;
    let server = Server::start(
        b,
        connections,
        b.pick(512 << 20, 24 << 20),
        b.pick(128 << 20, 4 << 20),
    )?;
    let schema =
        Schema::parse(SCHEMA.as_bytes(), b.budget).map_err(|_| Fail::Msg("the bench schema"))?;
    let words = Words::new(b.budget)?;
    let mut rng = Rng::new(7);
    let mut conn = connect(server.socket.as_path(), &schema, b.budget)?;
    setup(&mut conn)?;
    let planted = load(b, &mut conn, &words, &mut rng)?;
    settle(b, &server)?;
    memory(b, &server, "after the load")?;
    let received = receive(b, &mut conn, &words, &mut rng)?;
    // The shapes after it each on a quiet writer: a merge step between
    // client groups would add to whichever it preceded.
    settle(b, &server)?;
    point(b, &mut conn, &mut rng, received)?;
    page(b, &mut conn, &mut rng, planted.rows)?;
    body(b, &mut conn, &mut rng)?;
    flags(b, &mut conn, &mut rng, planted.rows)?;
    routes(b, &mut conn)?;
    settle(b, &server)?;
    search(b, &mut conn, &planted)?;
    body_search(b, &mut conn, received)?;
    drop(conn);
    crowd(
        b,
        server.socket.as_path(),
        &schema,
        readers,
        received,
        planted.rows,
    )?;
    memory(b, &server, "after the readers")?;
    stream(b, &server)?;
    server.stop()
}

fn value_arg(v: Value<'_>) -> Arg<'_> {
    Arg::Value(v)
}

fn setup(conn: &mut Conn<'_>) -> Result<(), Fail> {
    let open = conn.statement("open_account")?;
    let args = [value_arg(Value::Bytes(&ACCOUNT))];
    conn.txn(
        &[CallIn {
            statement: open,
            args: &args,
        }],
        false,
        &mut |_| {},
    )?;
    let add = conn.statement("add_route")?;
    for batch in 0..u64::from(ROUTES / 64) {
        let ids: [[u8; 16]; 64] = std::array::from_fn(|i| id(0x52, batch * 64 + i as u64));
        let args: [[Arg<'_>; 2]; 64] = std::array::from_fn(|i| {
            [
                value_arg(Value::Uint(u64::from(QUEUE))),
                value_arg(Value::Bytes(ids.get(i).map_or(&[][..], |x| &x[..]))),
            ]
        });
        let calls: [CallIn<'_>; 64] = std::array::from_fn(|i| CallIn {
            statement: add,
            args: args.get(i).map_or(&[][..], |a| &a[..]),
        });
        conn.txn(&calls, false, &mut |_| {})?;
    }
    Ok(())
}

/// The search rows, each a member of one mailbox: the rows td-mta's
/// search index holds, and a mailbox to page.
fn load(
    b: &mut Bench<'_>,
    conn: &mut Conn<'_>,
    words: &Words,
    rng: &mut Rng,
) -> Result<Planted, Fail> {
    const BATCH: usize = 64;
    const TEXT: usize = 1024;
    let rows = b.pick(33_000u32, 100);
    let st = conn.statement("load")?;
    let mut texts = BudgetVec::filled(b.budget, BATCH * TEXT, 0u8)?;
    let mut planted = Planted {
        rows,
        rare: 0,
        common: 0,
    };
    let samples = (rows as usize).div_ceil(BATCH);
    let mut s = Samples::new(b.budget, samples)?;
    let mut busy = 0u64;
    let mut bytes = 0u64;
    let start = Instant::now();
    let mut uid = 1u32;
    while uid <= rows {
        let k = (rows - uid + 1).min(BATCH as u32) as usize;
        let mut lens = [0usize; BATCH];
        for (i, (t, len)) in texts
            .chunks_mut(TEXT)
            .zip(lens.iter_mut())
            .enumerate()
            .take(k)
        {
            let u = uid + i as u32;
            let term = if rare(u) {
                planted.rare += 1;
                Some(RARE)
            } else if common(u) {
                planted.common += 1;
                Some(COMMON)
            } else {
                None
            };
            *len = words.text(rng, 48, term, t);
        }
        let ids: [[u8; 16]; BATCH] = std::array::from_fn(|i| id(0x6d, u64::from(uid) + i as u64));
        let args: [[Arg<'_>; 5]; BATCH] = std::array::from_fn(|i| {
            let u = uid + i as u32;
            let at = i * TEXT;
            let len = lens.get(i).copied().unwrap_or(0);
            let text = texts.get(at..at + len).unwrap_or_default();
            [
                value_arg(Value::Bytes(&ACCOUNT)),
                value_arg(Value::Uint(u64::from(LOADED))),
                value_arg(Value::Uint(u64::from(u))),
                value_arg(Value::Bytes(ids.get(i).map_or(&[][..], |x| &x[..]))),
                value_arg(Value::Text(std::str::from_utf8(text).unwrap_or(""))),
            ]
        });
        let calls: [CallIn<'_>; BATCH] = std::array::from_fn(|i| CallIn {
            statement: st,
            args: args.get(i).map_or(&[][..], |a| &a[..]),
        });
        bytes += lens.iter().take(k).sum::<usize>() as u64;
        let t = Instant::now();
        busy += u64::from(conn.txn(calls.get(..k).unwrap_or_default(), true, &mut |_| {})?);
        s.time(t.elapsed(), 1)?;
        uid += k as u32;
    }
    let took = ps(start.elapsed());
    let sm = s.summary();
    let n = samples.max(1) as u64;
    b.report.row(
        format_args!("mta/load, a transaction of {BATCH} search rows"),
        &sm,
        format_args!(
            "mean {} a transaction, {} a row; {rows} rows of {} B mean in {} \
             ({:.0}/s); {busy} Busy retries while merges ran",
            Ps(took / n),
            Ps(took / u64::from(rows.max(1))),
            bytes / u64::from(rows.max(1)),
            Ps(took),
            per_second(f64::from(rows), took)
        ),
    )?;
    Ok(planted)
}

/// Wait for the writer's maintenance (trigram merges, vacuums) to go
/// quiet, and report the steps it ran meanwhile.
fn settle(b: &mut Bench<'_>, server: &Server) -> Result<(), Fail> {
    let start = Instant::now();
    let first = server.stat(b.budget, "maintenance")?;
    let mut last = first;
    // A quick run does not wait: its figures mean nothing.
    if b.quick {
        return Ok(());
    }
    // Quiet is the step counter still for four times the longest gap
    // seen between its changes, and at least a second: a step under
    // way when the wait began, or a slow one, cannot pass for quiet.
    let mut changed = start;
    let mut longest = Duration::ZERO;
    let settled = loop {
        std::thread::sleep(Duration::from_millis(50));
        let now = server.stat(b.budget, "maintenance")?;
        let at = Instant::now();
        if now != last {
            longest = longest.max(at.duration_since(changed));
            changed = at;
            last = now;
        } else if at.duration_since(changed) >= (4 * longest).max(Duration::from_secs(1)) {
            break true;
        }
        if start.elapsed() > Duration::from_secs(600) {
            break false;
        }
    };
    let steps = last.saturating_sub(first);
    let busy = ps(changed.duration_since(start));
    let each = Ps(busy.checked_div(steps).unwrap_or(0));
    if settled {
        b.report.say(format_args!(
            "maintenance settled after {:.1} s: {steps} steps, {each} each",
            start.elapsed().as_secs_f64()
        ))
    } else {
        b.report.say(format_args!(
            "WARNING: maintenance did not settle within 600 s ({steps} steps, \
             {each} each): later cases share the writer with it"
        ))
    }
}

/// Resident memory against the section 10 ceiling.
fn memory(b: &mut Bench<'_>, server: &Server, when: &str) -> Result<(), Fail> {
    let charged = server.stat(b.budget, "memory_bytes")?;
    let (rss, peak, data) = server.memory().unwrap_or((0, 0, 0));
    let mib = |v: u64| v as f64 / f64::from(1u32 << 20);
    let size = server.stat(b.budget, "size_bytes")?;
    let ceiling = budget_limit(&server.config, size / td_db::layout::BLOCK64) as u64;
    b.report.say(format_args!(
        "memory {when}: resident {:.0} MiB, peak {:.0} MiB, data {:.0} MiB; budget \
         charged {:.0} MiB of the section 10 ceiling {:.0} MiB ({} connections, \
         {} executors)",
        mib(rss),
        mib(peak),
        mib(data),
        mib(charged),
        mib(ceiling),
        server.config.connections,
        server.config.executors
    ))?;
    // Resident memory past the ceiling is memory the budget does not
    // account for: the cache, stacks and the allocator's own.
    let cache = u64::from(server.config.cache_frames) * 8280;
    if peak > ceiling + cache + (256 << 20) {
        b.report.say(format_args!(
            "WARNING: peak resident memory is past the ceiling plus the cache"
        ))?;
    }
    Ok(())
}

/// Whether received message `n`'s body holds [`RARE`]: one in ten, the
/// first among them.
fn rare_body(n: u64) -> bool {
    n.is_multiple_of(10)
}

/// A received message's body: 75 KiB of words, as a mail's text is, so
/// that its trigram set is its own and not `overflow`; [`RARE`] in one
/// in ten.
fn mail_body(words: &Words, rng: &mut Rng, n: u64, body: &mut [u8]) {
    body.fill(b' ');
    words.text(rng, body.len(), None, body);
    if rare_body(n) {
        let at = rng.below((body.len() - RARE.len() - 2) as u64) as usize;
        if let Some(d) = body.get_mut(at..at + RARE.len() + 2) {
            let (s, rest) = d.split_at_mut(1);
            s.fill(b' ');
            let (w, e) = rest.split_at_mut(RARE.len());
            w.copy_from_slice(RARE);
            e.fill(b' ');
        }
    }
}

/// Receive a 75 KiB message: its upload, its body's trigram set
/// extracted as it arrives, then one transaction of a dozen rows, the
/// body's trigram document and a receipt. The count received.
fn receive(
    b: &mut Bench<'_>,
    conn: &mut Conn<'_>,
    words: &Words,
    rng: &mut Rng,
) -> Result<u64, Fail> {
    let samples = b.pick(300, 1);
    let st = conn.statement("receive")?;
    let mut body = BudgetVec::filled(b.budget, MESSAGE, 0u8)?;
    let mut text = [0u8; 400];
    let addrs = [Value::Text("someone.with.a.long.name@example.org"); 8];
    let mut whole = Samples::new(b.budget, samples)?;
    let mut txn = Samples::new(b.budget, samples)?;
    for n in 0..samples as u64 {
        mail_body(words, rng, n, &mut body);
        let len = words.text(rng, 40, None, &mut text);
        let t = Instant::now();
        let ticket = conn.upload(&body)?;
        let mid = Instant::now();
        let msg = id(0x72, n);
        let args = [
            value_arg(Value::Bytes(&ACCOUNT)),
            value_arg(Value::Bytes(&msg)),
            value_arg(Value::Time(conn.now_ms as i64)),
            value_arg(Value::Uint(MESSAGE as u64)),
            value_arg(Value::Blob(&ticket)),
            value_arg(Value::Uint(u64::from(INBOX))),
            value_arg(Value::Uint(1_000_000 + n)),
            value_arg(Value::Text(
                std::str::from_utf8(text.get(..len).unwrap_or_default()).unwrap_or(""),
            )),
            Arg::Array(&addrs),
        ];
        conn.txn(
            &[CallIn {
                statement: st,
                args: &args,
            }],
            false,
            &mut |_| {},
        )?;
        txn.time(mid.elapsed(), 1)?;
        whole.time(t.elapsed(), 1)?;
    }
    let (w, t) = (whole.summary(), txn.summary());
    b.report.row(
        format_args!("mta/receive a 75 KiB message"),
        &w,
        format_args!(
            "upload with its trigram set, then 13 rows, the body's trigram \
             document, a blob link and a receipt in one Txn"
        ),
    )?;
    b.report.row(
        format_args!("mta/receive, its Txn"),
        &t,
        format_args!("the transaction alone, its sync included"),
    )?;
    Ok(samples as u64)
}

/// A cached point query: one received message's row, again and again.
fn point(b: &mut Bench<'_>, conn: &mut Conn<'_>, rng: &mut Rng, n: u64) -> Result<(), Fail> {
    let samples = b.pick(20_000, 5);
    let st = conn.statement("meta")?;
    let mut s = Samples::new(b.budget, samples)?;
    for _ in 0..samples {
        let msg = id(0x72, rng.below(n));
        let args = [
            value_arg(Value::Bytes(&ACCOUNT)),
            value_arg(Value::Bytes(&msg)),
        ];
        let mut rows = 0;
        let t = Instant::now();
        conn.c
            .query(st, &args, &mut Continuation::new(), &mut |_| rows += 1)
            .map_err(|e| Fail::Client("a point query", e))?;
        s.time(t.elapsed(), 1)?;
        if rows != 1 {
            return Err(Fail::Wrong("a point query's row"));
        }
    }
    let sm = s.summary();
    let met = b.report.target(&super::POINT, sm.median);
    b.report.row(
        format_args!("mta/cached point query"),
        &sm,
        format_args!("a round trip over the socket; {met}"),
    )
}

/// A 128-row keyset page of the loaded mailbox.
fn page(b: &mut Bench<'_>, conn: &mut Conn<'_>, rng: &mut Rng, rows: u32) -> Result<(), Fail> {
    let samples = b.pick(2000, 3);
    let st = conn.statement("page")?;
    let mut s = Samples::new(b.budget, samples)?;
    for _ in 0..samples {
        let after = rng.below(u64::from(rows.saturating_sub(128)).max(1));
        let args = [
            value_arg(Value::Bytes(&ACCOUNT)),
            value_arg(Value::Uint(u64::from(LOADED))),
            value_arg(Value::Uint(after)),
        ];
        let mut got = 0u64;
        let mut ordered = true;
        let mut prev = after;
        let t = Instant::now();
        conn.c
            .query(st, &args, &mut Continuation::new(), &mut |r| {
                if let Some(Value::Uint(u)) = r.get(0) {
                    ordered &= u > prev;
                    prev = u;
                }
                got += 1;
            })
            .map_err(|e| Fail::Client("a page", e))?;
        s.time(t.elapsed(), 1)?;
        let want = 128.min(u64::from(rows) - after);
        if got != want || !ordered {
            return Err(Fail::Wrong("a keyset page"));
        }
    }
    let sm = s.summary();
    b.report.row(
        format_args!("mta/128-row keyset page"),
        &sm,
        format_args!("(account, mailbox, uid) > (.., after) order by key limit 128"),
    )
}

/// A body read: a snapshot, the message's blob handle, eight 64 KiB
/// chunks, the snapshot's end.
fn body(b: &mut Bench<'_>, conn: &mut Conn<'_>, rng: &mut Rng) -> Result<(), Fail> {
    let samples = b.pick(500, 1);
    let size = CHUNK * CHUNKS;
    let mut data = BudgetVec::filled(b.budget, size, 0u8)?;
    rng.fill(&mut data);
    let ticket = conn.upload(&data)?;
    let msg = id(0x62, 0);
    let st = conn.statement("receive")?;
    let addrs = [Value::Text("a@example.org"); 1];
    let args = [
        value_arg(Value::Bytes(&ACCOUNT)),
        value_arg(Value::Bytes(&msg)),
        value_arg(Value::Time(conn.now_ms as i64)),
        value_arg(Value::Uint(size as u64)),
        value_arg(Value::Blob(&ticket)),
        value_arg(Value::Uint(u64::from(INBOX))),
        value_arg(Value::Uint(3_000_000)),
        value_arg(Value::Text("a large message")),
        Arg::Array(&addrs),
    ];
    conn.txn(
        &[CallIn {
            statement: st,
            args: &args,
        }],
        false,
        &mut |_| {},
    )?;
    let q = conn.statement("body")?;
    let mut out = BudgetVec::filled(b.budget, CHUNK, 0u8)?;
    let mut s = Samples::new(b.budget, samples)?;
    let mut reads = Samples::new(b.budget, samples)?;
    for n in 0..samples {
        let args = [
            value_arg(Value::Bytes(&ACCOUNT)),
            value_arg(Value::Bytes(&msg)),
        ];
        let t = Instant::now();
        conn.c.begin(10_000).map_err(|e| Fail::Client("Begin", e))?;
        let mut handle = None;
        conn.c
            .query(q, &args, &mut Continuation::new(), &mut |r| {
                if let Some(Value::Blob(h)) = r.get(0) {
                    handle = Some(*h);
                }
            })
            .map_err(|e| Fail::Client("a body query", e))?;
        let h = handle.ok_or(Fail::Wrong("a body's handle"))?;
        let r = Instant::now();
        for c in 0..CHUNKS {
            let got = conn
                .c
                .blob_read(&h, (c * CHUNK) as u64, &mut out)
                .map_err(|e| Fail::Client("a blob read", e))?;
            if got != CHUNK
                || (n == 0 && data.get(c * CHUNK..(c + 1) * CHUNK) != Some(out.as_slice()))
            {
                return Err(Fail::Wrong("a body chunk"));
            }
        }
        reads.time(r.elapsed(), 1)?;
        conn.c.end().map_err(|e| Fail::Client("End", e))?;
        s.time(t.elapsed(), 1)?;
    }
    let (sm, rm) = (s.summary(), reads.summary());
    b.report.row(
        format_args!("mta/body read, 8 x 64 KiB"),
        &sm,
        format_args!(
            "Begin, the handle, 8 BlobReads, End: {:.0} MiB/s",
            per_second(size as f64 / f64::from(1u32 << 20), sm.median)
        ),
    )?;
    b.report.row(
        format_args!("mta/body read, its 8 BlobReads"),
        &rm,
        format_args!("each chunk verified against its hash"),
    )
}

/// A 256-row flag update in one transaction.
fn flags(b: &mut Bench<'_>, conn: &mut Conn<'_>, rng: &mut Rng, rows: u32) -> Result<(), Fail> {
    let samples = b.pick(300, 1);
    let st = conn.statement("flag")?;
    let mut s = Samples::new(b.budget, samples)?;
    for n in 0..samples {
        let from = rng.below(u64::from(rows.saturating_sub(256)).max(1)) + 1;
        let k = 256.min(u64::from(rows)) as usize;
        let uids: [Value<'_>; 256] = std::array::from_fn(|i| Value::Uint(from + i as u64));
        let args = [
            value_arg(Value::Bytes(&ACCOUNT)),
            value_arg(Value::Uint(u64::from(LOADED))),
            Arg::Array(uids.get(..k).unwrap_or_default()),
            value_arg(Value::Uint(n as u64 & 0xff)),
        ];
        let t = Instant::now();
        conn.txn(
            &[CallIn {
                statement: st,
                args: &args,
            }],
            false,
            &mut |_| {},
        )?;
        s.time(t.elapsed(), 1)?;
    }
    let sm = s.summary();
    b.report.row(
        format_args!("mta/256-row flag update"),
        &sm,
        format_args!("one Txn: the account's sequence and 256 member rows"),
    )
}

/// Route claims and heartbeats: claim 16 expired leases, renew one,
/// then release them (unmeasured) for the next claim.
fn routes(b: &mut Bench<'_>, conn: &mut Conn<'_>) -> Result<(), Fail> {
    let samples = b.pick(1000, 1);
    let (claim, beat, release) = (
        conn.statement("claim")?,
        conn.statement("heartbeat")?,
        conn.statement("release")?,
    );
    let mut cs = Samples::new(b.budget, samples)?;
    let mut hs = Samples::new(b.budget, samples)?;
    for _ in 0..samples {
        let mut got = [[0u8; 16]; 16];
        let mut k = 0;
        let args = [
            value_arg(Value::Uint(u64::from(QUEUE))),
            value_arg(Value::Uint(u64::from(ME))),
        ];
        let t = Instant::now();
        conn.txn(
            &[CallIn {
                statement: claim,
                args: &args,
            }],
            false,
            &mut |r| {
                if let (Some(Value::Bytes(v)), Some(d)) = (r.get(0), got.get_mut(k)) {
                    if v.len() == 16 {
                        d.copy_from_slice(v);
                        k += 1;
                    }
                }
            },
        )?;
        cs.time(t.elapsed(), 1)?;
        if k != 16 {
            return Err(Fail::Wrong("a claim's routes"));
        }
        let args = [
            value_arg(Value::Uint(u64::from(QUEUE))),
            value_arg(Value::Bytes(got.first().map_or(&[][..], |g| &g[..]))),
            value_arg(Value::Uint(u64::from(ME))),
        ];
        let t = Instant::now();
        conn.txn(
            &[CallIn {
                statement: beat,
                args: &args,
            }],
            false,
            &mut |_| {},
        )?;
        hs.time(t.elapsed(), 1)?;
        let ids: [Value<'_>; 16] =
            std::array::from_fn(|i| Value::Bytes(got.get(i).map_or(&[][..], |g| &g[..])));
        let args = [value_arg(Value::Uint(u64::from(QUEUE))), Arg::Array(&ids)];
        conn.txn(
            &[CallIn {
                statement: release,
                args: &args,
            }],
            false,
            &mut |_| {},
        )?;
    }
    let (c, h) = (cs.summary(), hs.summary());
    b.report.row(
        format_args!("mta/route claim"),
        &c,
        format_args!("update .. where lease_until < now() limit 16 returning"),
    )?;
    b.report.row(
        format_args!("mta/route heartbeat"),
        &h,
        format_args!("require the owner, renew the lease"),
    )
}

/// Substring search over the loaded rows: every candidate page, each
/// candidate verified by the caller as td-mta does.
fn search(b: &mut Bench<'_>, conn: &mut Conn<'_>, planted: &Planted) -> Result<(), Fail> {
    let samples = b.pick(200, 1);
    let st = conn.statement("find")?;
    for (term, want, what) in [
        (RARE, planted.rare, "rare, a row in 100"),
        (COMMON, planted.common, "common, a row in 10"),
        (ABSENT, 0, "absent"),
    ] {
        let t = std::str::from_utf8(term).unwrap_or("");
        let args = [value_arg(Value::Bytes(&ACCOUNT)), value_arg(Value::Text(t))];
        let mut s = Samples::new(b.budget, samples)?;
        let (mut candidates, mut pages) = (0u64, 0u64);
        for _ in 0..samples {
            let mut cont = Continuation::new();
            let (mut found, mut seen) = (0u32, 0u64);
            pages = 0;
            let start = Instant::now();
            loop {
                let done = conn
                    .c
                    .query(st, &args, &mut cont, &mut |r| {
                        seen += 1;
                        if let Some(Value::Text(w)) = r.get(1) {
                            found += u32::from(contains(w.as_bytes(), term));
                        }
                    })
                    .map_err(|e| Fail::Client("a search", e))?;
                pages += 1;
                if !done.partial {
                    break;
                }
            }
            s.time(start.elapsed(), 1)?;
            candidates = seen;
            if found != want {
                return Err(Fail::Wrong("a search found other rows than planted"));
            }
        }
        let sm = s.summary();
        let target = if pages > 1 {
            &super::SEARCH_PAGES
        } else {
            &super::SEARCH_PAGE
        };
        let met = b.report.target(target, sm.median);
        b.report.row(
            format_args!("mta/search {} rows, {what}", planted.rows),
            &sm,
            format_args!("{want} found of {candidates} candidates, {pages} pages; {met}"),
        )?;
    }
    Ok(())
}

/// Substring search over the received messages' bodies, by the trigram
/// sets their uploads carried: every candidate page, timed; then each
/// candidate's body read and verified by the caller, as td-mta does,
/// untimed. The large body of [`body`], random bytes, is `overflow`, a
/// candidate of every search.
fn body_search(b: &mut Bench<'_>, conn: &mut Conn<'_>, received: u64) -> Result<(), Fail> {
    let samples = b.pick(200, 1);
    let (st, meta, q) = (
        conn.statement("find_body")?,
        conn.statement("meta")?,
        conn.statement("body")?,
    );
    let rare = (0..received).filter(|&n| rare_body(n)).count() as u32;
    let mut whole = BudgetVec::filled(b.budget, CHUNK * CHUNKS, 0u8)?;
    let mut ids = td_alloc::BudgetVec::with_capacity(b.budget, 4096)?;
    for (term, want, what) in [(RARE, rare, "rare, a body in 10"), (ABSENT, 0, "absent")] {
        let t = std::str::from_utf8(term).unwrap_or("");
        let args = [value_arg(Value::Bytes(&ACCOUNT)), value_arg(Value::Text(t))];
        let mut s = Samples::new(b.budget, samples)?;
        let mut pages = 0u64;
        let mut full = false;
        for _ in 0..samples {
            let mut cont = Continuation::new();
            ids.clear();
            pages = 0;
            let start = Instant::now();
            loop {
                let done = conn
                    .c
                    .query(st, &args, &mut cont, &mut |r| {
                        if let Some(Value::Bytes(v)) = r.get(0) {
                            if let Ok(id) = <[u8; 16]>::try_from(v) {
                                full |= ids.push_within_capacity(id).is_err();
                            }
                        }
                    })
                    .map_err(|e| Fail::Client("a body search", e))?;
                pages += 1;
                if !done.partial {
                    break;
                }
            }
            s.time(start.elapsed(), 1)?;
        }
        if full {
            return Err(Fail::Memory("a body search's candidates"));
        }
        // The caller's verification: each candidate's body read whole.
        let mut found = 0u32;
        for id in ids.iter() {
            let args = [
                value_arg(Value::Bytes(&ACCOUNT)),
                value_arg(Value::Bytes(id)),
            ];
            let mut size = None;
            conn.c
                .query(meta, &args, &mut Continuation::new(), &mut |r| {
                    if let Some(Value::Uint(n)) = r.get(1) {
                        size = Some(n as usize);
                    }
                })
                .map_err(|e| Fail::Client("a candidate's size", e))?;
            let size = size.ok_or(Fail::Wrong("a candidate's size"))?;
            conn.c.begin(10_000).map_err(|e| Fail::Client("Begin", e))?;
            let mut handle = None;
            conn.c
                .query(q, &args, &mut Continuation::new(), &mut |r| {
                    if let Some(Value::Blob(h)) = r.get(0) {
                        handle = Some(*h);
                    }
                })
                .map_err(|e| Fail::Client("a candidate's body", e))?;
            let h = handle.ok_or(Fail::Wrong("a candidate's handle"))?;
            let text = whole
                .get_mut(..size)
                .ok_or(Fail::Wrong("a candidate past the largest body"))?;
            for (c, out) in text.chunks_mut(CHUNK).enumerate() {
                let got = conn
                    .c
                    .blob_read(&h, (c * CHUNK) as u64, out)
                    .map_err(|e| Fail::Client("a candidate's read", e))?;
                if got != out.len() {
                    return Err(Fail::Wrong("a candidate's read"));
                }
            }
            conn.c.end().map_err(|e| Fail::Client("End", e))?;
            found += u32::from(contains(text, term));
        }
        if found != want {
            return Err(Fail::Wrong("a body search found other bodies than planted"));
        }
        let sm = s.summary();
        b.report.row(
            format_args!("mta/body search {received} bodies, {what}"),
            &sm,
            format_args!(
                "{want} found of {} candidates, {pages} pages; the caller's reads untimed",
                ids.len()
            ),
        )?;
    }
    Ok(())
}

/// Readers against a steady writer: each reader a connection of its
/// own running point queries, the writer a one-row flag update every
/// 2 ms, for a while.
fn crowd(
    b: &mut Bench<'_>,
    socket: &Path,
    schema: &Schema<'_>,
    readers: u32,
    received: u64,
    rows: u32,
) -> Result<(), Fail> {
    let run = Duration::from_millis(b.pick(10_000, 200));
    let go = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let ready = AtomicU64::new(0);
    // Roles that completed an operation: a stop waits for every one, so
    // a short run under load still measures each.
    let working = AtomicU64::new(0);
    let budget = b.budget;
    let reader = |seed: u64| -> Result<(Samples, u64), Fail> {
        let mut conn = connect(socket, schema, budget)?;
        let st = conn.statement("meta")?;
        let mut rng = Rng::new(seed);
        let mut s = Samples::new(budget, 16 << 10)?;
        let mut busy = 0u64;
        let mut first = true;
        ready.fetch_add(1, Ordering::SeqCst);
        while !go.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        while !stop.load(Ordering::Relaxed) {
            let msg = id(0x72, rng.below(received));
            let args = [
                value_arg(Value::Bytes(&ACCOUNT)),
                value_arg(Value::Bytes(&msg)),
            ];
            let t = Instant::now();
            match conn
                .c
                .query(st, &args, &mut Continuation::new(), &mut |_| {})
            {
                Ok(_) => {
                    s.time(t.elapsed(), 1)?;
                    if std::mem::take(&mut first) {
                        working.fetch_add(1, Ordering::SeqCst);
                    }
                }
                Err(Error::Refused(Refusal::Busy)) => busy += 1,
                Err(e) => return Err(Fail::Client("a reader's query", e)),
            }
        }
        Ok((s, busy))
    };
    let writer = || -> Result<Samples, Fail> {
        let mut conn = connect(socket, schema, budget)?;
        let st = conn.statement("flag")?;
        let mut rng = Rng::new(9);
        let mut s = Samples::new(budget, 8 << 10)?;
        let mut first = true;
        ready.fetch_add(1, Ordering::SeqCst);
        while !go.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        while !stop.load(Ordering::Relaxed) {
            let uid = [Value::Uint(rng.below(u64::from(rows)) + 1)];
            let args = [
                value_arg(Value::Bytes(&ACCOUNT)),
                value_arg(Value::Uint(u64::from(LOADED))),
                Arg::Array(&uid),
                value_arg(Value::Uint(1)),
            ];
            let t = Instant::now();
            conn.txn(
                &[CallIn {
                    statement: st,
                    args: &args,
                }],
                false,
                &mut |_| {},
            )?;
            s.time(t.elapsed(), 1)?;
            if std::mem::take(&mut first) {
                working.fetch_add(1, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(s)
    };
    let mut all = Samples::new(b.budget, 1 << 20)?;
    let mut busy = 0u64;
    let mut failed: Option<Fail> = None;
    let mut writes = None;
    let mut took = Duration::ZERO;
    std::thread::scope(|sc| {
        let mut handles = match td_alloc::BudgetVec::with_capacity(budget, readers as usize) {
            Ok(h) => h,
            Err(_) => {
                failed = Some(Fail::Memory("the readers"));
                return;
            }
        };
        for r in 0..readers {
            let spawned = std::thread::Builder::new()
                .stack_size(256 << 10)
                .spawn_scoped(sc, move || reader(100 + u64::from(r)));
            match spawned {
                Ok(h) => {
                    if handles.try_push(h).is_err() {
                        failed = Some(Fail::Memory("the readers"));
                        break;
                    }
                }
                Err(e) => {
                    failed = Some(Fail::Io("a reader thread", e));
                    break;
                }
            }
        }
        let w = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn_scoped(sc, writer);
        // A role ends only once stopped, so one finished early failed
        // (its join says how), as did a writer that never started.
        let ended = |handles: &[std::thread::ScopedJoinHandle<'_, _>]| {
            w.as_ref().map_or(true, |h| h.is_finished()) || handles.iter().any(|h| h.is_finished())
        };
        let want = u64::from(readers) + 1;
        let wait = |count: &AtomicU64, handles: &[_]| {
            let until = Instant::now() + Duration::from_secs(60);
            loop {
                if count.load(Ordering::SeqCst) >= want {
                    return true;
                }
                if ended(handles) || Instant::now() > until {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let mut ok = failed.is_none() && wait(&ready, handles.as_slice());
        // A failed start stops the roles before letting them go, so that
        // none issues an operation.
        if !ok {
            stop.store(true, Ordering::SeqCst);
        }
        let start = Instant::now();
        go.store(true, Ordering::SeqCst);
        if ok {
            std::thread::sleep(run);
            ok = wait(&working, handles.as_slice());
            if !ok && !ended(handles.as_slice()) {
                failed.get_or_insert(Fail::Msg("a crowd role completed no operation within 60 s"));
            }
        } else if failed.is_none() && !ended(handles.as_slice()) {
            failed = Some(Fail::Msg("the crowd did not connect within 60 s"));
        }
        stop.store(true, Ordering::SeqCst);
        took = start.elapsed();
        for h in handles.into_iter() {
            match std::thread::ScopedJoinHandle::join(h) {
                Ok(Ok((s, n))) => {
                    busy += n;
                    if let Err(e) = all.absorb(&s) {
                        failed.get_or_insert(e);
                    }
                }
                Ok(Err(e)) => {
                    failed.get_or_insert(e);
                }
                Err(_) => {
                    failed.get_or_insert(Fail::Msg("a reader panicked"));
                }
            }
        }
        match w {
            Ok(h) => match std::thread::ScopedJoinHandle::join(h) {
                Ok(Ok(s)) => writes = Some(s),
                Ok(Err(e)) => {
                    failed.get_or_insert(e);
                }
                Err(_) => {
                    failed.get_or_insert(Fail::Msg("the writer panicked"));
                }
            },
            Err(e) => {
                failed.get_or_insert(Fail::Io("the writer thread", e));
            }
        }
    });
    if let Some(e) = failed {
        return Err(e);
    }
    let mut w = writes.ok_or(Fail::Msg("the writer"))?;
    let (r, ws) = (all.summary(), w.summary());
    b.report.row(
        format_args!("mta/{readers} readers' point queries"),
        &r,
        format_args!(
            "{:.0} queries/s over {:.1} s, {busy} answered Busy",
            per_second(r.n as f64, ps(took)),
            took.as_secs_f64()
        ),
    )?;
    b.report.row(
        format_args!("mta/the steady writer beside them"),
        &ws,
        format_args!("a one-row flag update every 2 ms"),
    )
}

/// Backup and export throughput, streamed over the admin socket and
/// counted, not stored.
fn stream(b: &mut Bench<'_>, server: &Server) -> Result<(), Fail> {
    let samples = b.pick(3, 1);
    let mut buf = BudgetVec::filled(b.budget, BUF, 0u8)?;
    for (kind, name) in [(Admin::Backup, "backup"), (Admin::Export, "export")] {
        let mut s = Samples::new(b.budget, samples)?;
        let mut bytes = 0u64;
        for _ in 0..samples {
            bytes = 0;
            let (r, took) = server.call(
                kind,
                &[],
                Duration::from_secs(600),
                &mut buf,
                &mut |chunk| {
                    bytes += chunk.len() as u64;
                },
            )?;
            s.time(took, 1)?;
            let (kind, message) = match r {
                Reply::Status(n) => match adm::status(buf.get(..n).unwrap_or_default()) {
                    Ok(_) => continue,
                    Err(m) => (wire::Kind::Status, m),
                },
                Reply::Other(k, n) => (
                    k,
                    std::str::from_utf8(buf.get(..n).unwrap_or_default()).unwrap_or("?"),
                ),
            };
            // Which answer and why, beside the failure it returns: a
            // `Fail` carries only static text.
            let _ = writeln!(
                std::io::stderr(),
                "td-db-bench: the {name} was answered {kind:?}: {message}"
            );
            return Err(Fail::Msg("a backup or export refused"));
        }
        let sm = s.summary();
        let mib = bytes as f64 / f64::from(1u32 << 20);
        b.report.row(
            format_args!("mta/{name}"),
            &sm,
            format_args!(
                "{mib:.0} MiB streamed: {:.0} MiB/s",
                per_second(mib, sm.median)
            ),
        )?;
    }
    Ok(())
}
