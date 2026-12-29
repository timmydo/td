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
/// Creating a store writes all of it, and it grows if a test needs more.
const SIZE: &str = "32M";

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
        Self::sized(schema, SIZE, "")
    }

    /// A store of `size` with these lines in its server's settings.
    pub fn sized(schema: &str, size: &str, settings: &str) -> Self {
        let memory = TempDir::new_in(Path::new("/dev/shm"), "mail-store");
        Self::within(memory.unwrap(), schema, size, settings)
    }

    /// A store that can be restored, on the disk: a restore runs its server
    /// beside the store, which needs a directory nobody else may write above.
    pub fn on_disk(schema: &str) -> Self {
        Self::within(TempDir::new("mail-store").unwrap(), schema, SIZE, "")
    }

    fn within(dir: TempDir, schema: &str, size: &str, settings: &str) -> Self {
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
            Role::Upkeep,
            Role::Owner,
            Role::Copy,
        ];
        let has = |role: &&Role| schema.contains(&format!("\nrole {};", role.name()));
        let roles: String = roles
            .iter()
            .filter(has)
            .map(|role| {
                format!(
                    "role {} group {group} idle-ms 300000 uploads 4\n",
                    role.name()
                )
            })
            .collect();
        fs::write(store.file("mail.conf"), settings.to_owned() + &roles).unwrap();
        let mut create = program();
        create.args(["create", "--size", size, "--store"]);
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

    /// An end without warning.
    pub fn kill(&mut self) {
        let mut server = self.server.take().unwrap();
        server.kill().unwrap();
        server.wait().unwrap();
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

    /// Run one of the program's commands, which has to succeed.
    pub fn command(&self, args: &[&std::ffi::OsStr]) {
        assert!(program().args(args).status().unwrap().success());
    }

    /// The server's process.
    pub fn process(&self) -> u32 {
        self.server.as_ref().unwrap().id()
    }

    /// One of its counts, by the start of its line.
    pub fn stat(&self, name: &str) -> u64 {
        let mut ask = program();
        ask.args(["stats", "--run"]).arg(self.run());
        let said = String::from_utf8(ask.output().unwrap().stdout).unwrap();
        let line = said.lines().find_map(|line| line.strip_prefix(name));
        line.unwrap().parse().unwrap()
    }

    /// How many rows all its tables hold.
    pub fn rows(&self) -> u64 {
        let out = self.file("export");
        let _ = fs::remove_file(&out);
        let mut export = program();
        export.args(["export", "--run"]).arg(self.run());
        assert!(export.arg("--out").arg(&out).status().unwrap().success());
        let mut count = program();
        count.args(["verify-export", "--in"]).arg(&out);
        let said = count.output().unwrap();
        assert!(said.status.success(), "{said:?}");
        let said = String::from_utf8([said.stdout, said.stderr].concat()).unwrap();
        let before = said.split(" rows,").next().unwrap();
        before.rsplit(' ').next().unwrap().parse().unwrap()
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
