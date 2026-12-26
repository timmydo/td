//! A fresh mail store, served by the td-db-server the test wrapper built.
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, Instant},
};
use td_fs::TempDir;
use td_mta_schema::write::Role;

const PATIENCE: Duration = Duration::from_secs(300);

pub struct Store {
    /// In memory where it can be: TESTING.md, "Synced fixture state on a
    /// loaded host".
    dir: TempDir,
    /// The server takes none below a directory others may write to.
    run: TempDir,
    server: Option<Child>,
}

fn program() -> Command {
    Command::new(std::env::var_os("TD_MTA_TEST_DB_SERVER").expect("run through crypto-cargo test"))
}

impl Store {
    pub fn create(schema: &str) -> Self {
        let memory = TempDir::new_in(Path::new("/dev/shm"), "mail-store");
        Self::within(memory.unwrap(), schema)
    }

    /// A store that can be restored, on the disk: a restore runs its server
    /// beside the store, which needs a directory nobody else may write above.
    pub fn on_disk(schema: &str) -> Self {
        Self::within(TempDir::new("mail-store").unwrap(), schema)
    }

    fn within(dir: TempDir, schema: &str) -> Self {
        let store = Self {
            dir,
            run: TempDir::new("mail-store-run").unwrap(),
            server: None,
        };
        fs::write(store.file("mail.tdb"), schema).unwrap();
        let group = fs::metadata("/proc/self").unwrap().gid();
        let roles = [
            Role::Frontend,
            Role::Receive,
            Role::Relay,
            Role::Acme,
            Role::Owner,
        ];
        let config: String = roles
            .iter()
            .map(|role| {
                format!(
                    "role {} group {group} idle-ms 300000 uploads 4\n",
                    role.name()
                )
            })
            .collect();
        fs::write(store.file("mail.conf"), config).unwrap();
        let mut create = program();
        create.args(["create", "--size", "32M", "--store"]);
        create.arg(store.file("mail.store"));
        create.arg("--schema").arg(store.file("mail.tdb"));
        assert!(create.status().unwrap().success());
        store
    }

    /// Serve it with a line more in the server's configuration.
    pub fn set(&self, line: &str) {
        let config = fs::read_to_string(self.file("mail.conf")).unwrap();
        fs::write(self.file("mail.conf"), format!("{config}{line}\n")).unwrap();
    }

    pub fn start(&mut self) {
        let mut serve = program();
        serve.arg("serve").arg("--store");
        serve.arg(self.file("mail.store")).arg("--run");
        serve.arg(self.run()).arg("--config");
        serve.arg(self.file("mail.conf"));
        self.server = Some(serve.spawn().unwrap());
        let until = Instant::now() + PATIENCE;
        while !self.ask("stats") {
            let exit = self.server.as_mut().unwrap().try_wait().unwrap();
            assert_eq!(exit, None, "the store server ended at its start");
            assert!(Instant::now() < until, "the store server did not start");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// An orderly stop, after which [`Store::start`] serves it again.
    pub fn stop(&mut self) {
        assert!(self.ask("stop"));
        let mut server = self.server.take().unwrap();
        assert!(server.wait().unwrap().success());
    }

    /// Wait for the end that somebody else asked for.
    pub fn ended(&mut self) {
        let mut server = self.server.take().unwrap();
        assert!(server.wait().unwrap().success());
    }

    pub fn run(&self) -> PathBuf {
        self.run.path().to_path_buf()
    }

    pub fn file(&self, name: &str) -> PathBuf {
        Path::new(self.dir.path()).join(name)
    }

    fn ask(&self, what: &str) -> bool {
        let mut ask = program();
        ask.args([what, "--run"]).arg(self.run());
        ask.output().unwrap().status.success()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Some(mut server) = self.server.take() {
            let _ = server.kill();
            let _ = server.wait();
        }
    }
}
