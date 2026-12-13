use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use td_db_client::wire::{Admin, BUF};
use td_db_server::config::Config;
use td_db_server::file::{self, NewStore};
use td_db_server::server::{self, admin, Exit, Options};
use td_fs::TempDir;

#[allow(clippy::panic)]
#[path = "../../../td-db-server/tests/support/mod.rs"]
mod sockets;

pub struct Database {
    _store: TempDir,
    run: TempDir,
    thread: Option<thread::JoinHandle<()>>,
}

impl Database {
    pub fn start() -> Self {
        Self::with_schema(include_bytes!("../../forge.tdb"))
    }

    fn with_schema(schema: &[u8]) -> Self {
        let store = TempDir::new("forge-db").unwrap();
        let run = TempDir::new_in(&sockets::short_root(), "forge").unwrap();
        let path = store.join("db");
        let size = 64 << 20;
        file::create(
            &path,
            &NewStore {
                size,
                log_bytes: file::default_log(size),
                schema: Some(schema),
            },
        )
        .unwrap();
        let group = fs::metadata("/proc/self").unwrap().gid();
        let config = Config::parse(&format!(
            "connections 8\ncache-frames 2048\nmax-size 128M\nrole forge group {group} quota 8\n"
        ))
        .unwrap();
        let root = run.path().to_owned();
        let until = Instant::now() + Duration::from_secs(30);
        let thread = thread::spawn(move || {
            let opts = Options {
                store: &path,
                run: &root,
                config,
            };
            // Another test can fork while create holds this store's lock.
            // Its child releases inherited descriptors at exec.
            loop {
                match server::serve(&opts) {
                    Err(server::Fail::File(file::FileError::Locked)) if Instant::now() < until => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    result => {
                        assert_eq!(result.unwrap(), Exit::Stopped);
                        break;
                    }
                }
            }
        });
        while UnixStream::connect(run.join("admin/socket")).is_err() {
            assert!(
                !thread.is_finished() && Instant::now() < until,
                "database unavailable"
            );
            thread::sleep(Duration::from_millis(10));
        }
        Self {
            _store: store,
            run,
            thread: Some(thread),
        }
    }
    pub fn run(&self) -> &Path {
        self.run.path()
    }

    pub fn upgrade_v1(root: &Path, topic: &str, id: &str, pack: &[u8]) -> Self {
        use std::io::{Read, Write};
        use td_db_client::client::{Client, Outcome, Transport, TransportError};
        use td_db_client::schema::Schema;
        use td_db_client::wire::{Arg::Value, CallIn, TxnHead};
        use td_db_types::Value::{Bytes, Text, Uint};
        use td_primitives::sha::{Digest, Sha256};

        struct Socket(UnixStream);
        impl Transport for Socket {
            fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
                self.0.read_exact(buf).map_err(|_| TransportError::Closed)
            }
            fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
                self.0.write_all(data).map_err(|_| TransportError::Closed)
            }
        }

        const OLD: &[u8] = include_bytes!("v1.tdb");
        let db = Self::with_schema(OLD);
        let budget = td_alloc::Budget::new(16 << 20).unwrap();
        let schema = Schema::parse(OLD, &budget).unwrap();
        let socket = UnixStream::connect(db.run.join("forge/socket")).unwrap();
        let mut client = Client::new(Socket(socket), &schema, &budget).unwrap();
        let ready = client.hello(&Sha256::digest(OLD), "test").unwrap();
        let digest = Sha256::digest(pack);
        let hex = |data: &[u8]| data.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let dir = root.join(format!("repo/objects-{}", hex(&ready.store_id)));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(hex(&digest)), pack).unwrap();
        let head = TxnHead {
            op_id: [1; 16],
            epoch: ready.store_epoch,
            expires_ms: client.now().unwrap() + 60000,
            deadline_ms: 5000,
        };
        let calls = [
            CallIn {
                statement: client.statement("initialize").unwrap(),
                args: &[Value(Text("sha1"))],
            },
            CallIn {
                statement: client.statement("advance").unwrap(),
                args: &[Value(Uint(0))],
            },
            CallIn {
                statement: client.statement("publish").unwrap(),
                args: &[
                    Value(Uint(1)),
                    Value(Uint(0)),
                    Value(Text(topic)),
                    Value(Text("-")),
                    Value(Text(id)),
                    Value(Bytes(&digest)),
                    Value(Uint(pack.len() as u64)),
                ],
            },
        ];
        assert!(matches!(
            client.txn(&head, &calls),
            Outcome::Committed { .. }
        ));
        drop(client);

        let mut s = UnixStream::connect(db.run.join("admin/socket")).unwrap();
        let mut buf = vec![0; BUF];
        let mut call = |op, parts: &[&[u8]]| {
            let reply = admin::call_parts(&mut s, op, parts, &mut buf, &mut |_| {}).unwrap();
            assert!(
                matches!(reply, admin::Reply::Status(n)
                if admin::status(buf.get(..n).unwrap()).is_ok()),
                "{reply:?}"
            );
        };
        for (version, schema) in [
            (2, include_bytes!("../../schema/v2.tdb").as_slice()),
            (3, include_bytes!("../../schema/v3.tdb").as_slice()),
            (4, include_bytes!("../../forge.tdb").as_slice()),
        ] {
            call(Admin::Prepare, &[&[1], schema]);
            call(Admin::Activate, &[&[admin::ACTIVATE], &[version; 16]]);
        }
        db
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let mut buf = vec![0; BUF];
        if let Ok(mut s) = UnixStream::connect(self.run.join("admin/socket")) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
            if matches!(
                admin::call(
                    &mut s,
                    Admin::Checkpoint,
                    &[admin::STOP],
                    &mut buf,
                    &mut |_| {}
                ),
                Ok(admin::Reply::Status(_))
            ) {
                let result = self.thread.take().unwrap().join();
                if !thread::panicking() {
                    result.unwrap();
                }
                return;
            }
        }
        assert!(thread::panicking(), "could not stop database");
    }
}
