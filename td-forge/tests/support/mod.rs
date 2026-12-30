use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};
use td_db_client::wire::{Admin, Kind, Ready, BUF};
use td_db_server::config::Config;
use td_db_server::file::{self, NewStore};
use td_db_server::server::{self, admin, Exit, Options};
use td_fs::TempDir;

#[allow(clippy::panic)]
#[path = "../../../td-db-server/tests/support/mod.rs"]
mod sockets;

#[path = "../../src/appliance/migration.rs"]
mod migration;

/// Only a hang lasts this long, however busy the machine is. A wait ends as
/// soon as its state comes, so the length costs time only when it fails.
pub const HANG: Duration = Duration::from_secs(600);

/// Whether `ready` comes true. False is a hang.
pub fn comes(mut ready: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + HANG;
    while !ready() {
        if Instant::now() > until {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    true
}

#[track_caller]
pub fn wait_for(ready: impl FnMut() -> bool) {
    assert!(comes(ready), "this did not come in {HANG:?}");
}

/// The schema this build serves.
pub const SCHEMA: &[u8] = include_bytes!("../../forge.tdb");

/// The schema of `version`, as the probe carries it.
pub fn earlier(version: u64) -> &'static [u8] {
    migration::schema(version, schema_version(), SCHEMA).unwrap()
}

/// The version `SCHEMA` declares on its first line.
pub fn schema_version() -> u64 {
    let line = std::str::from_utf8(SCHEMA).unwrap().lines().next().unwrap();
    let n = line.strip_prefix("store forge version ").unwrap();
    n.strip_suffix(';').unwrap().parse().unwrap()
}

/// The versions whose migration builds before it activates.
const BUILDS: &[u64] = &[2, 3, 4, 7, 12, 13, 16, 17, 23, 27, 29];

/// The steps `Database::migrate` takes from a store at `from` with the
/// restarts `interrupt` names at each version.
pub fn migration_steps(from: u64, interrupt: &[&str]) -> Vec<&'static str> {
    let mut steps = Vec::new();
    let restart = |step| interrupt.contains(&step).then_some("restart");
    for version in from + 1..=schema_version() {
        // A restart forgets the prepared schema: the probe prepares again.
        steps.extend(
            restart("prepare")
                .map(|r| ["prepare", r])
                .into_iter()
                .flatten(),
        );
        if BUILDS.contains(&version) {
            steps.push("begin");
            steps.extend(restart("begin"));
        } else {
            steps.push("prepare");
        }
        steps.push("activate");
        steps.extend(restart("activate"));
    }
    steps
}

// Bound server memory and concurrent store writes even with more test
// threads. The gate's thread count (Cargo.toml) matches this.
static FREE_SLOTS: Mutex<usize> = Mutex::new(8);
static SLOT_AVAILABLE: Condvar = Condvar::new();
// A restore's export and import run in this harness, under its data
// limit, each with its own page cache: one at a time.
static RESTORE: Mutex<()> = Mutex::new(());

struct ServerSlot;

impl ServerSlot {
    fn acquire() -> Self {
        let free = FREE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut free = SLOT_AVAILABLE
            .wait_while(free, |n| *n == 0)
            .unwrap_or_else(|e| e.into_inner());
        *free -= 1;
        Self
    }
}

impl Drop for ServerSlot {
    fn drop(&mut self) {
        let mut free = FREE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        *free += 1;
        SLOT_AVAILABLE.notify_one();
    }
}

// Even two overlapping servers can exhaust the harness's data limit as
// allocator arenas accumulate. Each child inherits the same limit.
#[test]
#[ignore = "private database child"]
fn database_server() {
    let Some(store) = env::var_os("TD_FORGE_TEST_STORE") else {
        return;
    };
    let path = Path::new(&store);
    let run = env::var_os("TD_FORGE_TEST_RUN").unwrap();
    // A killed harness cannot run the fixture's destructor.
    let _watch = thread::spawn(|| {
        let _ = std::io::stdin().read(&mut [0]);
        std::process::exit(1);
    });
    if let Some(version) = env::var_os("TD_FORGE_TEST_CREATE") {
        let size = 64 << 20;
        file::create(
            path,
            &NewStore {
                size,
                log_bytes: file::default_log(size),
                schema: Some(match version.to_str() {
                    Some("current") => SCHEMA,
                    Some(n) => earlier(n.parse().unwrap()),
                    None => SCHEMA,
                }),
            },
        )
        .unwrap();
    }
    let group = fs::metadata("/proc/self").unwrap().gid();
    let config = Config::parse(&format!(
        "connections 8\ncache-frames 2048\nmax-size 128M\nrole forge group {group} quota 8\n"
    ))
    .unwrap();
    let opts = Options {
        store: path,
        run: Path::new(&run),
        config,
    };
    // A concurrent fork during restore can hold the lock until exec.
    let until = Instant::now() + HANG;
    loop {
        match server::serve(&opts) {
            Err(server::Fail::File(file::FileError::Locked)) if Instant::now() < until => {
                thread::sleep(Duration::from_millis(10));
            }
            result => {
                assert_eq!(result.unwrap(), Exit::Stopped);
                return;
            }
        }
    }
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        // A startup or shutdown assertion can leave a live child.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Database {
    server: Option<Server>,
    store: TempDir,
    run: TempDir,
    _slot: ServerSlot,
}

impl Database {
    pub fn start() -> Self {
        Self::start_with(Some("current"))
    }

    /// A store created under the first deployed schema.
    pub fn start_first() -> Self {
        Self::start_at(1)
    }

    /// A store created under the deployed schema of `version`.
    pub fn start_at(version: u64) -> Self {
        Self::start_with(Some(&version.to_string()))
    }

    fn start_with(create: Option<&str>) -> Self {
        let slot = ServerSlot::acquire();
        // On a memory filesystem: a loaded host's disk writeback can hold a
        // commit's sync past a transaction's five-second deadline, or the
        // store's creation past the 30 seconds `serve` waits for it.
        let store = TempDir::new_in(Path::new("/dev/shm"), "forge-db").unwrap();
        let run = TempDir::new_in(&sockets::short_root(), "forge").unwrap();
        Self {
            server: Some(Self::serve(&store, &run, create)),
            store,
            run,
            _slot: slot,
        }
    }

    /// Commit one call as a client of an older `schema`.
    pub fn call_as(&self, schema: &[u8], name: &str, args: &[td_db_types::Value<'_>]) -> Ready {
        let (ready, committed) = self.txn_as(schema, &[(name, args)]);
        assert!(committed, "{name}");
        ready
    }

    /// Run one transaction of `calls` as a client of `schema`, returning
    /// the store's identity and whether it committed.
    pub fn txn_as(
        &self,
        schema: &[u8],
        calls: &[(&str, &[td_db_types::Value<'_>])],
    ) -> (Ready, bool) {
        let (ready, reason) = self.abort_as(schema, calls);
        (ready, reason.is_none())
    }

    /// The same, returning why the transaction aborted if it did.
    pub fn abort_as(
        &self,
        schema: &[u8],
        calls: &[(&str, &[td_db_types::Value<'_>])],
    ) -> (Ready, Option<String>) {
        use td_db_client::wire::Arg;
        let args: Vec<(&str, Vec<Arg<'_>>)> = calls
            .iter()
            .map(|(name, args)| (*name, args.iter().copied().map(Arg::Value).collect()))
            .collect();
        let calls: Vec<_> = args.iter().map(|(name, a)| (*name, &a[..])).collect();
        self.abort_args(schema, &calls)
    }

    /// The same, of calls that take arrays too.
    pub fn abort_args(
        &self,
        schema: &[u8],
        calls: &[(&str, &[td_db_client::wire::Arg<'_>])],
    ) -> (Ready, Option<String>) {
        use td_db_client::client::{Client, Outcome, Transport, TransportError};
        use td_db_client::wire::{CallIn, TxnHead};
        struct Socket(UnixStream);
        impl Transport for Socket {
            fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
                std::io::Read::read_exact(&mut self.0, buf).map_err(|_| TransportError::Closed)
            }
            fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
                std::io::Write::write_all(&mut self.0, data).map_err(|_| TransportError::Closed)
            }
        }
        let budget = td_alloc::Budget::new(16 << 20).unwrap();
        let parsed = td_db_client::schema::Schema::parse(schema, &budget).unwrap();
        let stream = UnixStream::connect(self.run.join("forge/socket")).unwrap();
        let mut client = Client::new(Socket(stream), &parsed, &budget).unwrap();
        let digest = <td_primitives::sha::Sha256 as td_primitives::sha::Digest>::digest(schema);
        let ready = client.hello(&digest, "previous").unwrap();
        // One of its own, or a second transaction is taken for the first.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let op = u128::from(NEXT.fetch_add(1, Ordering::Relaxed));
        let head = TxnHead {
            op_id: op.to_le_bytes(),
            epoch: ready.store_epoch,
            expires_ms: client.now().unwrap() + 60000,
            deadline_ms: 5000,
        };
        let calls: Vec<CallIn<'_>> = calls
            .iter()
            .map(|(name, args)| CallIn {
                statement: client.statement(name).unwrap(),
                args,
            })
            .collect();
        let outcome = client.txn(&head, &calls);
        assert!(
            matches!(outcome, Outcome::Committed { .. } | Outcome::Aborted { .. }),
            "transaction not run: {outcome:?}"
        );
        let reason = match outcome {
            Outcome::Aborted { reason, .. } => Some(format!("{reason:?}")),
            _ => None,
        };
        (ready, reason)
    }

    fn serve(store: &Path, run: &Path, create: Option<&str>) -> Server {
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "support::database_server",
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .env("TD_FORGE_TEST_STORE", store.join("db"))
        .env("TD_FORGE_TEST_RUN", run)
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
        if let Some(version) = create {
            cmd.env("TD_FORGE_TEST_CREATE", version);
        }
        let mut server = Server(cmd.spawn().unwrap());
        let until = Instant::now() + HANG;
        while UnixStream::connect(run.join("admin/socket")).is_err() {
            assert!(
                server.0.try_wait().unwrap().is_none() && Instant::now() < until,
                "database unavailable"
            );
            thread::sleep(Duration::from_millis(10));
        }
        server
    }

    pub fn restart(&mut self) {
        self.stop();
        self.server = Some(Self::serve(&self.store, &self.run, None));
    }

    /// Serve a fresh store, with a new identity, at the same socket.
    pub fn replace(&mut self) {
        self.stop();
        fs::remove_file(self.store.join("db")).unwrap();
        self.server = Some(Self::serve(&self.store, &self.run, Some("current")));
    }
    // Rehearse a cold cutover in the disposable fixture. No cache files
    // or live database handles cross the restore.
    pub fn restore(&mut self, root: &Path) {
        use std::os::unix::fs::DirBuilderExt;
        use td_db_server::logical;
        self.stop();
        let in_harness = RESTORE.lock().unwrap_or_else(|e| e.into_inner());
        let backup = TempDir::new_in(self.store.path(), "backup").unwrap();
        let export = backup.join("metadata.export");
        let restored = self.store.join("db");
        logical::export_store(&restored, &export, &mut |_| true).unwrap();
        fs::rename(&restored, backup.join("original.db")).unwrap();
        let repo = root.join("repo");
        let prior = TempDir::new_in(root, "old").unwrap();
        let original = prior.join("original");
        let objects = super::repo_entry(root, "objects-");
        let name = objects.file_name().unwrap();
        fs::rename(&repo, &original).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&repo).unwrap();
        let copy = repo.join(name);
        let count =
            logical::objects(&export, &original.join(name), Some(&copy), &mut |_| true).unwrap();
        assert!(count > 0);
        assert_eq!(
            logical::objects(&export, &copy, None, &mut |_| true).unwrap(),
            count
        );
        let size = 64 << 20;
        logical::import(
            &logical::ImportOptions {
                input: &export,
                store: &restored,
                schema: None,
                schema_path: None,
                drop: "",
                size,
                log: file::default_log(size),
            },
            &mut |_| true,
        )
        .unwrap();
        drop(backup);
        drop(in_harness);
        self.server = Some(Self::serve(&self.store, &self.run, None));
        let denied = std::process::Command::new(super::SERVER)
            .env("TD_FORGE_RUN", self.run())
            .current_dir(root)
            .args(["show-ref", "repo"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&denied.stderr);
        assert!(
            !denied.status.success() && denied.stdout.is_empty() && err.contains("Barrier"),
            "{err}"
        );
        let mut buf = vec![0; BUF];
        assert!(matches!(
            self.admin_call(Admin::SetBarrier, &[&[0]], &mut buf, &mut |_| {}).unwrap().1,
            admin::Reply::Status(n) if admin::status(buf.get(..n).unwrap()).is_ok()
        ));
    }

    pub fn store(&self) -> &Path {
        self.store.path()
    }

    pub fn run(&self) -> &Path {
        self.run.path()
    }

    /// Bring the store to this build's schema as the forge-db readiness
    /// probe does: read `stats`, then prepare the next version's schema,
    /// begin when it has builds, and activate, one step per probe and one
    /// version at a time. At each version the server restarts after each
    /// step `interrupt` names, as after a reboot mid-migration. Returns
    /// the steps taken.
    pub fn migrate(&mut self, interrupt: &[&str]) -> Vec<String> {
        self.migrate_to(SCHEMA, interrupt)
    }

    /// `migrate`, sending `current` as this build's schema.
    #[allow(clippy::panic)]
    pub fn migrate_to(&mut self, current: &[u8], interrupt: &[&str]) -> Vec<String> {
        use migration::{migration, Step};
        let mut steps = Vec::new();
        let mut pending = Vec::new();
        let mut at = 0;
        let until = Instant::now() + HANG;
        while Instant::now() < until {
            let mut stats = Vec::new();
            let (reply, _) = self.admin(Admin::Stats, &[], &mut |b| stats.extend_from_slice(b));
            assert!(reply.is_ok());
            let verdict = migration(&String::from_utf8(stats).unwrap(), schema_version()).unwrap();
            if let Step::Next { version, .. } = verdict {
                if version != at {
                    at = version;
                    pending = interrupt.to_vec();
                }
            }
            let step = match verdict {
                Step::Current => return steps,
                Step::Next {
                    version,
                    begun: false,
                } => {
                    let schema = if version == schema_version() {
                        current
                    } else {
                        earlier(version)
                    };
                    let fields = match self.prepare(schema) {
                        Ok(fields) => fields,
                        // A restarted server reports no migration
                        // until it resumes the begun one; the probe
                        // fails and runs again.
                        Err(m) if m.contains("pending") => {
                            thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        Err(m) => panic!("{m}"),
                    };
                    // `td-db-server prepare` prints "to begin" for this.
                    if fields.first() == Some(&1) {
                        // A restart forgets what is prepared but not begun.
                        if self.maybe_restart(&mut steps, "prepare", &mut pending) {
                            continue;
                        }
                        steps.pop();
                        // Each migration of one store is its own admin operation.
                        let v = version as u8;
                        let op = [admin::BEGIN, v, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 1];
                        assert!(self.admin(Admin::Activate, &op, &mut |_| {}).0.is_ok());
                        "begin"
                    } else {
                        // Nothing to build: the probe activates at once.
                        if self.maybe_restart(&mut steps, "prepare", &mut pending) {
                            continue;
                        }
                        match self.activate(version) {
                            Some(step) => step,
                            None => continue,
                        }
                    }
                }
                Step::Next {
                    version,
                    begun: true,
                } => match self.activate(version) {
                    Some(step) => step,
                    None => continue,
                },
            };
            self.maybe_restart(&mut steps, step, &mut pending);
        }
        panic!("migration did not finish: {steps:?}");
    }

    // Activate the begun or prepared migration, or `None` while its
    // builds still run and the probe must come back.
    fn activate(&mut self, version: u64) -> Option<&'static str> {
        let v = version as u8;
        let op = [
            admin::ACTIVATE,
            v,
            7,
            7,
            7,
            7,
            7,
            7,
            7,
            7,
            7,
            7,
            7,
            7,
            7,
            7,
            2,
        ];
        match self.admin(Admin::Activate, &op, &mut |_| {}) {
            (Ok(()), _) => Some("activate"),
            (Err(()), message) => {
                assert!(message.contains("not done"), "{message}");
                thread::sleep(Duration::from_millis(20));
                None
            }
        }
    }

    // Record a step, then restart the server once if `pending` names it.
    fn maybe_restart(
        &mut self,
        steps: &mut Vec<String>,
        step: &str,
        pending: &mut Vec<&str>,
    ) -> bool {
        steps.push(step.to_owned());
        let Some(i) = pending.iter().position(|s| *s == step) else {
            return false;
        };
        pending.remove(i);
        self.restart();
        steps.push("restart".to_owned());
        true
    }

    // One admin request on a connection of its own, returned with its
    // answer. The admin role has two slots, and the server frees one
    // only once that connection's thread reads its close, which a
    // loaded host can delay well past the client's: the connections
    // just closed (the start's readiness connect, the requests before)
    // can still hold both, and the acceptor then answers
    // `Busy("connections")` before reading the request. That applied
    // nothing, so it is sent again on a new connection, as td-db's
    // clients retry a first send answered `Busy`, until the server
    // admits it or a deadline passes.
    fn admin_call(
        &self,
        kind: Admin,
        parts: &[&[u8]],
        buf: &mut [u8],
        out: &mut dyn FnMut(&[u8]),
    ) -> Result<(UnixStream, admin::Reply), String> {
        let until = Instant::now() + HANG;
        loop {
            let mut s = UnixStream::connect(self.run.join("admin/socket"))
                .map_err(|e| format!("the admin socket: {e}"))?;
            s.set_read_timeout(Some(HANG))
                .map_err(|e| format!("the admin socket: {e}"))?;
            match admin::call_parts(&mut s, kind, parts, buf, out).map_err(|e| e.to_string())? {
                admin::Reply::Other(Kind::Busy, n)
                    if buf.get(..n) == Some(&b"connections"[..]) && Instant::now() < until =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                reply => return Ok((s, reply)),
            }
        }
    }

    // Send `schema` as one `Prepare`, every frame on the connection the
    // first was admitted on: the server keeps the source per connection
    // and drops it when that closes. The last answer's fields, or the
    // refusal's message.
    #[allow(clippy::panic)]
    fn prepare(&self, schema: &[u8]) -> Result<Vec<u8>, String> {
        let mut buf = vec![0; BUF];
        let mut chunks = schema.chunks(admin::PREPARE_CHUNK).peekable();
        let mut conn = None;
        while let Some(chunk) = chunks.next() {
            let last = chunks.peek().is_none();
            let parts: &[&[u8]] = &[&[u8::from(last)], chunk];
            let reply = match conn.as_mut() {
                None => {
                    let (s, reply) = self
                        .admin_call(Admin::Prepare, parts, &mut buf, &mut |_| {})
                        .unwrap();
                    conn = Some(s);
                    reply
                }
                Some(s) => {
                    admin::call_parts(s, Admin::Prepare, parts, &mut buf, &mut |_| {}).unwrap()
                }
            };
            let admin::Reply::Status(n) = reply else {
                panic!("prepare refused: {}", refusal(reply, &buf));
            };
            let fields = admin::status(buf.get(..n).unwrap())?;
            if last {
                return Ok(fields.to_vec());
            }
        }
        Err("an empty schema".to_owned())
    }

    // One admin request: whether it succeeded, and any refusal text.
    #[allow(clippy::panic)]
    fn admin(
        &self,
        kind: Admin,
        payload: &[u8],
        out: &mut dyn FnMut(&[u8]),
    ) -> (Result<(), ()>, String) {
        let mut buf = vec![0; BUF];
        match self.admin_call(kind, &[payload], &mut buf, out).unwrap().1 {
            admin::Reply::Status(n) => match admin::status(buf.get(..n).unwrap()) {
                Ok(_) => (Ok(()), String::new()),
                Err(m) => (Err(()), m.to_string()),
            },
            other => panic!("{}", refusal(other, &buf)),
        }
    }

    fn stop(&mut self) {
        let mut buf = vec![0; BUF];
        let why = match self.admin_call(Admin::Checkpoint, &[&[admin::STOP]], &mut buf, &mut |_| {})
        {
            Ok((_conn, admin::Reply::Status(_))) => {
                let mut server = self.server.take().unwrap();
                // Child::wait closes stdin before waiting by default.
                let _keep_alive = server.0.stdin.take();
                let result = server.0.wait();
                if !thread::panicking() {
                    assert!(result.unwrap().success());
                }
                return;
            }
            Ok((_, reply)) => refusal(reply, &buf),
            Err(e) => e,
        };
        assert!(thread::panicking(), "could not stop database: {why}");
    }
}

// A reply other than `Status`, with the reason the server gave in `buf`.
fn refusal(reply: admin::Reply, buf: &[u8]) -> String {
    match reply {
        admin::Reply::Other(kind, n) => {
            let reason = String::from_utf8_lossy(buf.get(..n).unwrap_or_default());
            format!("{kind:?}: {reason}")
        }
        other => format!("{other:?}"),
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if self.server.is_some() {
            self.stop();
        }
    }
}

#[test]
#[ignore = "requires a trusted socket root"]
fn database_exits_when_its_parent_pipe_closes() {
    let mut db = Database::start();
    let mut server = db.server.take().unwrap();
    drop(server.0.stdin.take().unwrap());
    let until = Instant::now() + HANG;
    loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            assert_eq!(status.code(), Some(1));
            return;
        }
        assert!(Instant::now() < until, "orphaned database still running");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "requires a trusted socket root"]
fn a_schema_past_one_prepare_frame_migrates() {
    let mut db = Database::start_at(schema_version() - 1);
    let mut padded = SCHEMA.to_vec();
    while padded.len() <= admin::PREPARE_CHUNK {
        padded.extend_from_slice(b"-- Padding past one Prepare frame.\n");
    }
    let steps = db.migrate_to(&padded, &[]);
    assert_eq!(steps.last().map(String::as_str), Some("activate"));
}
