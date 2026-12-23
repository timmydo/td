#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
//! The job flows of `services` over real files and a pretend td-svc.

use super::*;
use crate::temp_dir::TempDir;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn uid() -> u32 {
    fs::metadata("/proc/self").unwrap().uid()
}

/// A static PIE of one dynamic segment.
fn pie(marker: &str) -> Vec<u8> {
    let mut elf = vec![0u8; 64 + 56];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    elf[0x10] = 3;
    elf[0x12] = 62;
    elf[0x14] = 1;
    elf[0x20] = 64;
    elf[0x36] = 56;
    elf[0x38] = 1;
    elf[64] = 2;
    elf[64 + 8] = 120;
    elf[64 + 32] = 32;
    elf.extend_from_slice(&0x6fff_fffbu64.to_le_bytes());
    elf.extend_from_slice(&0x0800_0000u64.to_le_bytes());
    elf.extend_from_slice(&[0; 16]);
    elf.extend_from_slice(marker.as_bytes());
    elf
}

/// What a fixture bundle varies in.
#[derive(Clone, Copy)]
struct Fixture<'a> {
    /// Tells one version's program, and so its digest, from another's.
    marker: &'a str,
    state: u64,
    /// More `[service]` lines.
    extra: &'a str,
    /// The sections after the account's and the state directory's.
    rest: &'a str,
}

const UNITS: &str = "[unit demo-front]\ntype=daemon\naccount=demo\nexec=bin/demo front\n\
                     requires=demo-db\n\n\
                     [unit demo-db]\ntype=daemon\naccount=demo\nexec=bin/demo db\n";

const V1: Fixture<'static> = Fixture {
    marker: "one",
    state: 1,
    extra: "backup=bin/demo backup\nrestore=bin/demo restore\n",
    rest: UNITS,
};
const V2: Fixture<'static> = Fixture {
    marker: "two",
    ..V1
};
const V3: Fixture<'static> = Fixture {
    marker: "three",
    ..V1
};
const MIGRATED: Fixture<'static> = Fixture {
    marker: "migrated",
    state: 2,
    ..V1
};

/// What goes wrong at a call, counted from the job's first.
#[derive(Clone, Debug)]
enum Fault {
    /// It is refused.
    Refused(usize),
    /// It does its work and then reports a failure.
    Late(usize),
    /// It and every later one is refused.
    Dead(usize),
    /// What the job writes between it and the next call at this path, or
    /// whatever later one with `true`, fails.
    Blocked(usize, &'static str, bool),
}

/// What a job writes for the service, and what blocks each.
const WRITTEN: &[(&str, &str)] = &[
    ("opt/demo/selection", "opt/demo/.selection.next"),
    ("opt/demo/current", "opt/demo/current.new"),
    ("opt/demo/previous", "opt/demo/previous.new"),
    ("opt/demo/state", "opt/demo/state"),
    ("svc/bundles.conf", "svc/.bundles.conf.next"),
];

struct Machine {
    dir: TempDir,
    places: Places,
    /// td-svc's units, from the table it last read, and what each that is
    /// starting comes to. Time passes at a status and before a start.
    units: BTreeMap<String, String>,
    coming: BTreeMap<String, String>,
    /// The bundle whose runtime directories cannot be made.
    unprepared: Option<String>,
    calls: Vec<String>,
    notes: Vec<String>,
    clock: Duration,
    /// Bundles whose units fail when started.
    broken: Vec<String>,
    /// The bundles with accounts boot has yet to publish.
    pending: Vec<String>,
    /// The bundle whose accounts td-firstboot recorded last.
    rows: Option<String>,
    /// The bundle each unit last started from.
    served: BTreeMap<String, String>,
    /// The bundles whose units started in this job, and those a reload read.
    launched: Vec<String>,
    loaded: Vec<String>,
    /// The state version `state/` holds, and the bundle a
    /// restore put that back for until it runs.
    data: u64,
    restored: Option<String>,
    /// Every call in order, what `WRITTEN` was at each, and what is to go
    /// wrong at which.
    trace: Vec<String>,
    written: Vec<Vec<Option<(u64, i64, i64)>>>,
    fault: Option<Fault>,
    /// td-svc refuses the candidate table.
    refuses: bool,
    /// td-svc takes no config file for one it may trust.
    distrusts: bool,
    state_fails: bool,
    /// td-firstboot records no account.
    unrecorded: bool,
    /// The image has no `/bin/git`.
    bare: bool,
    /// A unit whose stop takes until it has been asked to start and two
    /// more polls have passed, and those left.
    stuck: Option<&'static str>,
    polls: Option<u32>,
    reboots: usize,
}

impl Machine {
    fn new() -> Self {
        let dir = TempDir::new("td-services").unwrap();
        let path = |name: &str| dir.path().join(name);
        let places = Places {
            services: path("opt"),
            table: path("svc/bundles.conf"),
            work: path("work"),
            passwd: path("passwd"),
            interface: path("interface"),
            logs: path("logs"),
            run: path("run"),
            owner: uid(),
        };
        fs::create_dir(&places.run).unwrap();
        fs::write(&places.interface, "1\n").unwrap();
        fs::write(
            &places.passwd,
            format!(
                "root:!:0:0:root:/root:/bin/sh\ndemo:!td-service:{0}:{0}:demo:/home/demo:/bin/false\n",
                uid()
            ),
        )
        .unwrap();
        Self {
            dir,
            places,
            units: BTreeMap::from([("services-prepare".to_owned(), "ready".to_owned())]),
            coming: BTreeMap::new(),
            unprepared: None,
            calls: Vec::new(),
            notes: Vec::new(),
            clock: Duration::ZERO,
            broken: Vec::new(),
            pending: Vec::new(),
            rows: None,
            served: BTreeMap::new(),
            launched: Vec::new(),
            loaded: Vec::new(),
            data: 0,
            restored: None,
            trace: Vec::new(),
            written: Vec::new(),
            fault: None,
            refuses: false,
            distrusts: false,
            state_fails: false,
            unrecorded: false,
            bare: false,
            stuck: None,
            polls: None,
            reboots: 0,
        }
    }

    /// The fixture's NAR and digest.
    fn nar(&self, fixture: Fixture<'_>) -> (String, PathBuf) {
        let tree = self.dir.path().join(format!("tree-{}", fixture.marker));
        let file = self.dir.path().join(format!("{}.nar", fixture.marker));
        if !tree.exists() {
            let write = |name: &str, bytes: &[u8], mode: u32| {
                let path = tree.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, bytes).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            };
            let manifest = format!(
                "[service]\nname=demo\ninterface=1\nstate-version={}\nconfig=keys\n\
                 install-timeout=5\n{}\n[account demo]\n\n[state data]\nowner=demo\nmode=0750\n\n\
                 {}",
                fixture.state, fixture.extra, fixture.rest
            );
            write("manifest", manifest.as_bytes(), 0o644);
            write(
                "provenance",
                format!(
                    "format=1\nservice=demo\nrecipe=demo-bundle\nversion=0.1\n\
                     output-nar-sha256={:064}\ncommit={COMMIT}\ntree=clean\n",
                    0
                )
                .as_bytes(),
                0o644,
            );
            write("bin/demo", &pie(fixture.marker), 0o755);
            write("lib/debug/bin/demo.debug", b"companion", 0o644);
            let mut nar = File::create(&file).unwrap();
            crate::nar::write_nar(&mut nar, &tree).unwrap();
        }
        (crate::sha256::sha256_file(&file).unwrap(), file)
    }

    fn digest(&self, fixture: Fixture<'_>) -> String {
        self.nar(fixture).0
    }

    fn job(&mut self, kind: Kind, input: Option<(String, PathBuf)>) -> Result<()> {
        self.calls.clear();
        self.notes.clear();
        self.trace.clear();
        self.written.clear();
        self.launched.clear();
        self.loaded.clear();
        let places = Places {
            services: self.places.services.clone(),
            table: self.places.table.clone(),
            work: self.places.work.clone(),
            passwd: self.places.passwd.clone(),
            interface: self.places.interface.clone(),
            logs: self.places.logs.clone(),
            run: self.places.run.clone(),
            owner: self.places.owner,
        };
        let result = Job {
            name: "demo".into(),
            input: input.map(|(digest, path)| (digest, File::open(path).unwrap())),
            kind,
        }
        .run(self, &places);
        // What the job left under way goes on without it.
        while self.turn() {}
        result
    }

    fn install(&mut self, fixture: Fixture<'_>) -> Result<()> {
        let input = self.nar(fixture);
        self.job(Kind::Install { reboot: true }, Some(input))
    }

    fn update(&mut self, fixture: Fixture<'_>, forward_only: bool) -> Result<()> {
        let input = self.nar(fixture);
        self.job(
            Kind::Update {
                forward_only,
                reboot: true,
            },
            Some(input),
        )
    }

    fn rollback(&mut self, restore: bool) -> Result<()> {
        self.job(Kind::Rollback { restore }, None)
    }

    /// The bundles whose state is backed up.
    fn backups(&self) -> Vec<String> {
        fs::read_dir(self.service().join("backups"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn service(&self) -> PathBuf {
        self.places.services.join("demo")
    }

    /// `current` and `previous` as this machine has them, the trees they
    /// leave, and that the rendered table and the running units agree.
    fn holds(&self, current: Option<Fixture<'_>>, previous: Option<Fixture<'_>>) {
        let digest = |fixture: Option<Fixture<'_>>| fixture.map(|fixture| self.digest(fixture));
        let (current, previous) = (digest(current), digest(previous));
        assert_eq!(
            Pointers::read(&self.service()).unwrap(),
            Pointers {
                current: current.clone(),
                previous: previous.clone()
            }
        );
        let mut trees: Vec<String> = fs::read_dir(self.service().join("bundles"))
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        trees.sort();
        let mut expected: Vec<String> = [current.clone(), previous].into_iter().flatten().collect();
        expected.sort();
        assert_eq!(trees, expected);
        match current {
            Some(digest) => assert!(fs::read_to_string(&self.places.table)
                .unwrap()
                .contains(&format!("[bundle demo]\ninterface=1\ndigest={digest}\n"))),
            None => assert!(!self.places.table.exists()),
        }
    }

    /// The job only asked td-firstboot what is published.
    fn untouched(&self) {
        assert!(
            self.calls
                .iter()
                .all(|call| call.starts_with("record-service-accounts")),
            "{:?}",
            self.calls
        );
    }

    fn selection(&self) -> String {
        fs::read_to_string(self.service().join("selection")).unwrap()
    }

    /// Take up the fault for the next call: whether it is refused, and
    /// whether it fails once it is done.
    fn meet(&mut self, call: String) -> (bool, bool) {
        let at = self.trace.len();
        self.trace.push(call);
        self.written.push(self.marks());
        match self.fault {
            Some(Fault::Refused(fault)) => (at == fault, false),
            Some(Fault::Late(fault)) => (false, at == fault),
            Some(Fault::Dead(fault)) => (at >= fault, false),
            Some(Fault::Blocked(fault, path, stays)) => {
                if at == fault {
                    self.block(path, true);
                } else if at == fault + 1 && !stays {
                    self.block(path, false);
                }
                (false, false)
            }
            None => (false, false),
        }
    }

    /// What tells one writing of each of `WRITTEN` from the next.
    fn marks(&self) -> Vec<Option<(u64, i64, i64)>> {
        WRITTEN
            .iter()
            .map(|(path, _)| {
                let found = fs::symlink_metadata(self.dir.path().join(path)).ok()?;
                Some((found.ino(), found.ctime(), found.ctime_nsec()))
            })
            .collect()
    }

    /// Make what a job would write at `path` fail, or let it again.
    fn block(&self, path: &str, blocked: bool) {
        let path = self.dir.path().join(path);
        if path.ends_with("state") {
            let mode = if blocked { 0o775 } else { 0o755 };
            if path.exists() {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
        } else if blocked {
            fs::create_dir_all(path.join("x")).unwrap();
        } else {
            fs::remove_dir_all(path).unwrap();
        }
    }

    fn state_version(&self, digest: &str) -> u64 {
        let tree = self.service().join("bundles").join(digest);
        fs::read_to_string(tree.join("manifest"))
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("state-version="))
            .unwrap()
            .parse()
            .unwrap()
    }

    /// Start `unit`, which migrates the state to its bundle's version. No
    /// job may start a bundle on a state newer than its own, or any other
    /// than its own on a backup that was put back.
    fn launch(&mut self, unit: &TableUnit) -> String {
        let state = self.outcome(unit);
        if state != "skipped" && unit.name.starts_with("demo") {
            let version = self.state_version(&unit.digest);
            assert!(
                self.data <= version,
                "state {} read as {version}",
                self.data
            );
            if let Some(owner) = self.restored.take() {
                assert_eq!(owner, unit.digest, "another bundle met the backup's state");
            }
            self.data = version;
            self.launched.push(unit.digest.clone());
            self.served.insert(unit.name.clone(), unit.digest.clone());
        }
        state
    }

    fn outcome(&self, unit: &TableUnit) -> String {
        let skipped = unit.condition.as_ref().is_some_and(|path| {
            let path = path.strip_prefix("/var/opt/").unwrap();
            self.distrusts || !self.places.services.join(path).exists()
        });
        if skipped {
            "skipped".into()
        } else if self.broken.contains(&unit.digest) {
            "failed".into()
        } else {
            "ready".into()
        }
    }

    fn table(&self) -> Vec<TableUnit> {
        let text = fs::read_to_string(&self.places.table).unwrap_or_default();
        let mut digest = String::new();
        let mut units: Vec<TableUnit> = Vec::new();
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("digest=") {
                digest = value.into();
            } else if let Some(path) = line.strip_prefix("condition-path=") {
                units.last_mut().unwrap().condition = Some(path.into());
            } else if let Some(names) = line.strip_prefix("after=") {
                units.last_mut().unwrap().after = names.split(',').map(str::to_owned).collect();
            } else if let Some(names) = line.strip_prefix("requires=") {
                units.last_mut().unwrap().requires = names.split(',').map(str::to_owned).collect();
            } else if let Some(unit) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                if !unit.starts_with("bundle ") {
                    units.push(TableUnit {
                        name: unit.into(),
                        digest: digest.clone(),
                        condition: None,
                        after: Vec::new(),
                        requires: Vec::new(),
                    });
                }
            }
        }
        units
    }

    /// No unit of the service runs or is about to.
    fn idle(&self) -> bool {
        let runs = ["down", "starting", "ready", "stopping"];
        self.units
            .iter()
            .all(|(name, state)| name == "services-prepare" || !runs.contains(&state.as_str()))
    }

    fn all(&self, state: &str) -> bool {
        ["demo-db", "demo-front"]
            .iter()
            .all(|unit| self.units.get(*unit).is_some_and(|held| held == state))
    }
}

/// A unit as td-svc reads it from the table.
struct TableUnit {
    name: String,
    digest: String,
    condition: Option<String>,
    /// The units it is ordered after, and those it requires.
    after: Vec<String>,
    requires: Vec<String>,
}

impl Machine {
    /// One turn of td-svc: what is starting comes to its end, and what is
    /// down starts once all it waits for has settled, or fails if a unit it
    /// requires is not up. Whether anything moved.
    fn turn(&mut self) -> bool {
        let mut moved = !self.coming.is_empty();
        for (unit, state) in std::mem::take(&mut self.coming) {
            self.units.insert(unit, state);
        }
        for unit in self.table() {
            if self
                .units
                .get(&unit.name)
                .is_none_or(|state| state != "down")
            {
                continue;
            }
            let is = |name: &String, states: &[&str]| {
                self.units
                    .get(name)
                    .is_some_and(|state| states.contains(&state.as_str()))
            };
            let mut needs = unit.after.iter().chain(&unit.requires);
            if needs.any(|name| is(name, &["down", "starting"])) {
                continue;
            }
            moved = true;
            let down = ["failed", "held", "stopped", "stopping"];
            let state = if unit.requires.iter().any(|name| is(name, &down)) {
                "failed".to_owned()
            } else {
                match self.launch(&unit) {
                    skipped if skipped == "skipped" => skipped,
                    end => {
                        self.coming.insert(unit.name.clone(), end);
                        "starting".into()
                    }
                }
            };
            self.units.insert(unit.name, state);
        }
        moved
    }

    fn set(&mut self, unit: &str, state: &str) {
        self.coming.remove(unit);
        self.units.insert(unit.into(), state.into());
    }

    fn act(&mut self, argv: &[&str]) -> Result<String> {
        if argv == [SVC, "status"] {
            match (self.polls, self.stuck) {
                (Some(0), Some(unit)) => {
                    (self.polls, self.stuck) = (None, None);
                    self.set(unit, "down");
                }
                (Some(left), _) => self.polls = Some(left - 1),
                _ => {}
            }
        }
        if matches!(argv, [SVC, "status"] | [SVC, "start", _]) {
            self.turn();
        }
        if argv != [SVC, "status"] {
            self.calls.push(argv[1..].join(" "));
        }
        match argv {
            [SVC, "status"] => Ok(self
                .units
                .iter()
                .map(|(name, state)| format!("{name} {state} pid=1 failures=0\n"))
                .collect()),
            [SVC, "stop", unit] => {
                let stuck = self.stuck == Some(*unit);
                self.set(unit, if stuck { "stopping" } else { "stopped" });
                Ok(String::new())
            }
            [SVC, "start", unit] if self.stuck == Some(*unit) => {
                self.polls = Some(2);
                Ok(String::new())
            }
            [SVC, "start", unit] => {
                assert!(self.units.contains_key(*unit), "td-svc knows no {unit}");
                self.set(unit, "down");
                Ok(String::new())
            }
            [SVC, "restart", "services-prepare"] => {
                let table = self.table();
                let refused = |digest: &String| table.iter().any(|unit| unit.digest == *digest);
                let failed = self.unprepared.as_ref().is_some_and(refused);
                self.set("services-prepare", if failed { "failed" } else { "ready" });
                Ok(String::new())
            }
            [SVC, "reload"] => {
                let table = self.table();
                self.loaded
                    .extend(table.iter().map(|unit| unit.digest.clone()));
                let kept = |name: &String| {
                    name == "services-prepare" || table.iter().any(|unit| unit.name == *name)
                };
                self.units.retain(|name, _| kept(name));
                self.coming.retain(|name, _| kept(name));
                for unit in table {
                    self.units.entry(unit.name).or_insert("down".into());
                }
                Ok(String::new())
            }
            [SVC, "check", "-f", "/etc/td-svc.conf", "--bundles", table, "--passwd", passwd] => {
                assert!(fs::read_to_string(table)
                    .unwrap()
                    .starts_with("[bundle demo]\n"));
                let passwd = fs::read_to_string(passwd).unwrap();
                let rows: Vec<_> = passwd
                    .lines()
                    .filter(|line| line.starts_with("demo:"))
                    .collect();
                assert_eq!(
                    rows,
                    [format!(
                        "demo:!td-service:{0}:{0}:demo:/home/demo:/bin/false",
                        uid()
                    )]
                );
                if self.refuses {
                    return Err("port 443 is taken".into());
                }
                Ok(String::new())
            }
            [FIRSTBOOT, "record-service-accounts", _] if self.unrecorded => Err("no ledger".into()),
            [FIRSTBOOT, "record-service-accounts", manifest] => {
                let tree = Path::new(manifest).parent().unwrap();
                let digest = tree.file_name().unwrap().to_str().unwrap().to_owned();
                assert!(Path::new(manifest).is_file());
                let state = if self.pending.contains(&digest) {
                    "pending"
                } else {
                    "published"
                };
                if tree.starts_with(self.service()) {
                    self.rows = Some(digest);
                }
                Ok(format!("TD-SERVICE-ACCOUNT\tdemo\t{}\t{state}\n", uid()))
            }
            [FIRSTBOOT, "drop-service-accounts", "demo"] => {
                self.rows = None;
                Ok("TD-SERVICE-ACCOUNTS-DROPPED\t1\n".into())
            }
            _ => panic!("unexpected tool {argv:?}"),
        }
    }

    fn act_on_state(&mut self, argv: &[String], directory: &Path) -> Result<()> {
        assert!(self.idle(), "the state's users still run");
        assert!(directory.is_dir());
        assert_eq!(
            argv[..4],
            ["/bin/td-login", "exec-service-as", "demo", "--"]
        );
        self.calls
            .push(format!("{} {}", argv[5], directory.display()));
        if argv[5] == "restore" {
            let tree = Path::new(&argv[4]).ancestors().nth(2).unwrap();
            self.restored = Some(tree.file_name().unwrap().to_str().unwrap().into());
            let saved = fs::read_to_string(directory.join("saved")).unwrap();
            self.data = saved.parse().unwrap();
        }
        if self.state_fails {
            return Err("disk full".into());
        }
        if argv[5] == "backup" {
            fs::write(directory.join("saved"), self.data.to_string()).unwrap();
        }
        Ok(())
    }
}

/// `result` unless the call fails late.
fn told<T>(late: bool, call: &str, result: Result<T>) -> Result<T> {
    if late {
        return result.and(Err(format!("no answer to {call}")));
    }
    result
}

impl Host for Machine {
    fn tool(&mut self, argv: &[&str]) -> Result<String> {
        let call = match argv {
            [_, "record-service-accounts", _] => "record".to_owned(),
            [_, "check", ..] => "check".to_owned(),
            _ => argv[1..].join(" "),
        };
        let (refused, late) = self.meet(call.clone());
        if refused {
            return Err(format!("{call} refused"));
        }
        let result = self.act(argv);
        told(late, &call, result)
    }
    fn state_tool(&mut self, argv: &[String], directory: &Path, _: Duration) -> Result<()> {
        let call = argv[5].clone();
        let (refused, late) = self.meet(call.clone());
        if refused {
            return Err(format!("{call} refused"));
        }
        let result = self.act_on_state(argv, directory);
        told(late, &call, result)
    }
    fn note(&mut self, phase: &str, detail: &str) -> Result<()> {
        // service-status knows a running job by it.
        assert!(
            detail.lines().any(|line| line == "service demo"),
            "{phase}: {detail}"
        );
        let (refused, late) = self.meet(format!("note {phase}"));
        if refused {
            return Err(format!("note {phase} refused"));
        }
        self.notes.push(phase.into());
        told(late, phase, Ok(()))
    }
    fn checkpoint(&mut self) -> Result<()> {
        Ok(())
    }
    fn begin(&mut self) -> Result<()> {
        match self.meet("begin".into()) {
            (false, false) => Ok(()),
            _ => Err("cancelled".into()),
        }
    }
    fn reboot(&mut self) -> Result<()> {
        let (refused, late) = self.meet("reboot".into());
        if refused {
            return Err("reboot refused".into());
        }
        self.reboots += 1;
        told(late, "reboot", Ok(()))
    }
    fn image_tool(&self, path: &str) -> bool {
        path == "/bin/git" && !self.bare
    }
    fn pause(&mut self, time: Duration) {
        self.clock += time;
    }
    fn now(&self) -> Duration {
        self.clock
    }
}

#[test]
fn verbs_are_exact() {
    let digest = "a".repeat(64);
    let digest = digest.as_str();
    assert_eq!(
        verb(&["service-install", "forge", digest]),
        Some(Verb::Install {
            name: "forge",
            digest,
            reboot: true
        })
    );
    assert_eq!(
        verb(&[
            "service-update",
            "forge",
            digest,
            "--no-reboot",
            "--forward-only"
        ]),
        Some(Verb::Update {
            name: "forge",
            digest,
            forward_only: true,
            reboot: false
        })
    );
    assert_eq!(
        verb(&["service-rollback", "forge", "--restore"]),
        Some(Verb::Rollback {
            name: "forge",
            restore: true
        })
    );
    assert_eq!(verb(&["service-status"]), Some(Verb::Status { name: None }));
    assert_eq!(
        verb(&["service-config", "forge", "operator-keys"]),
        Some(Verb::Config {
            name: "forge",
            file: "operator-keys",
            digest: None
        })
    );
    let short = &digest[1..];
    for refused in [
        &["service-install", "forge"][..],
        &["service-install"],
        &["service-install", "forge", short],
        &["service-install", "../etc", digest],
        &["service-install", "forge", digest, "--forward-only"],
        &[
            "service-update",
            "forge",
            digest,
            "--no-reboot",
            "--no-reboot",
        ],
        &["service-rollback", "forge", digest],
        &["service-remove", "forge", "--purge"],
        &["service-config", "forge", "../keys"],
        &["service-config", "forge", "keys", "x"],
        &["service-logs", "forge"],
        &["service-shell", "forge"],
    ] {
        assert_eq!(verb(refused), None, "{refused:?}");
    }
}

#[test]
fn an_install_publishes_a_sealed_tree_and_starts_it() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.holds(Some(V1), None);
    assert!(machine.all("ready"));
    let digest = machine.digest(V1);
    assert_eq!(
        machine.selection(),
        format!("current {digest} previous none\n")
    );
    let record = fs::metadata(machine.service().join("selection")).unwrap();
    assert_eq!(record.mode() & 0o7777, 0o600);
    let tree = machine.service().join("bundles").join(&digest);
    for (name, mode) in [
        ("", 0o555),
        ("bin", 0o555),
        ("bin/demo", 0o555),
        ("manifest", 0o444),
    ] {
        let found = fs::metadata(tree.join(name)).unwrap().mode() & 0o7777;
        assert_eq!(found, mode, "{name}");
    }
    let state = fs::metadata(machine.service().join("state/data")).unwrap();
    assert_eq!((state.uid(), state.mode() & 0o7777), (uid(), 0o750));
    assert_eq!(machine.reboots, 0);
    assert!(!machine.places.work.join("input").exists());
    assert_eq!(
        machine.notes,
        ["verifying", "switching", "starting", "installed"]
    );
    let error = machine.install(V2).unwrap_err();
    assert!(error.contains("already installed"), "{error}");
}

#[test]
fn updates_keep_two_trees_and_rollback_swaps_them() {
    let mut machine = Machine::new();
    assert!(machine
        .update(V1, false)
        .unwrap_err()
        .contains("not installed"));
    machine.install(V1).unwrap();
    machine.update(V2, false).unwrap();
    machine.holds(Some(V2), Some(V1));
    machine.update(V3, false).unwrap();
    machine.holds(Some(V3), Some(V2));
    // The units kept their names, so each is stopped, then started by name
    // after the one it needs.
    let order: Vec<_> = machine
        .calls
        .iter()
        .filter(|call| call.starts_with("st"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        order,
        [
            "stop demo-front",
            "stop demo-db",
            "start demo-db",
            "start demo-front"
        ]
    );
    assert!(machine
        .update(V3, false)
        .unwrap_err()
        .contains("already runs"));
    for (current, previous) in [(V2, V3), (V3, V2)] {
        machine.rollback(false).unwrap();
        machine.holds(Some(current), Some(previous));
        assert!(machine.all("ready"));
    }
    // An update to the previous bundle finds its tree in place.
    machine.update(V2, false).unwrap();
    machine.holds(Some(V2), Some(V3));
}

#[test]
fn a_failed_start_rolls_itself_back() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.update(V2, false).unwrap();
    machine.broken = vec![machine.digest(V3)];
    let error = machine.update(V3, false).unwrap_err();
    assert!(error.contains("demo-db is failed"), "{error}");
    assert!(
        error.ends_with(&format!("restored {}", machine.digest(V2))),
        "{error}"
    );
    machine.holds(Some(V2), Some(V1));
    assert!(machine.all("ready"));
    assert_eq!(
        machine.selection(),
        format!(
            "current {} previous {}\n",
            machine.digest(V2),
            machine.digest(V1)
        )
    );
    // The old bundle does not come back either: the pointers still say what
    // is selected.
    machine.broken.push(machine.digest(V2));
    let error = machine.update(V3, false).unwrap_err();
    assert!(
        error.contains("restore failed: demo-db is failed"),
        "{error}"
    );
    machine.holds(Some(V2), Some(V1));
    // Nobody took it from there, and a restart must still say so.
    assert!(machine.selection().starts_with("pending "));
}

#[test]
fn a_failed_first_install_leaves_the_service_uninstalled() {
    let mut machine = Machine::new();
    machine.broken = vec![machine.digest(V1)];
    let error = machine.install(V1).unwrap_err();
    assert!(error.ends_with("restored none"), "{error}");
    machine.holds(None, None);
    assert_eq!(machine.units.len(), 1);
    assert!(!machine.service().join("selection").exists());
    machine.broken.clear();
    machine.install(V1).unwrap();
    machine.holds(Some(V1), None);
}

/// A first install that could not be taken back stays on record too.
#[test]
fn a_first_install_that_is_not_undone_is_not_forgotten() {
    let machine = || {
        let mut machine = Machine::new();
        machine.unprepared = Some(machine.digest(V1));
        machine
    };
    let mut plain = machine();
    plain.install(V1).unwrap_err();
    let mut machine = machine();
    let reload = plain.trace.iter().position(|call| call == "reload");
    machine.fault = Some(Fault::Refused(reload.unwrap()));
    let error = machine.install(V1).unwrap_err();
    assert!(error.contains("restore failed: reload refused"), "{error}");
    assert!(machine.selection().starts_with("pending "));
    (machine.fault, machine.unprepared) = (None, None);
    machine.install(V1).unwrap();
    machine.holds(Some(V1), None);
    assert!(machine.selection().starts_with("current "));
}

#[test]
fn refusals_before_the_switch_change_nothing_that_runs() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    let wrong = machine.digest(V1);
    let (_, file) = machine.nar(V2);
    let digest = format!("{:064}", 7);
    let error = machine
        .job(
            Kind::Update {
                forward_only: false,
                reboot: true,
            },
            Some((digest, file)),
        )
        .unwrap_err();
    assert!(error.contains("refused: the bytes received are"), "{error}");
    assert_ne!(wrong, machine.digest(V2));
    machine.untouched();

    machine.refuses = true;
    let state = machine.service().join("state/data");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let error = machine.update(V2, false).unwrap_err();
    assert!(error.contains("port 443 is taken"), "{error}");
    // Nor did it give the state directory its own mode.
    assert_eq!(fs::metadata(&state).unwrap().mode() & 0o777, 0o700);
    assert!(!machine.calls.iter().any(|call| call.starts_with("stop")));
    // The old bundle's account rows are put back.
    assert!(machine
        .calls
        .last()
        .unwrap()
        .starts_with("record-service-accounts"));
    machine.holds(Some(V1), None);

    machine.refuses = false;
    for (extra, needle) in [
        (
            "image-tools=/bin/git /bin/ssh\n",
            "this image has no /bin/ssh",
        ),
        ("[account", "manifest"),
    ] {
        let error = machine
            .update(
                Fixture {
                    marker: &extra[1..8],
                    state: 1,
                    extra,
                    rest: UNITS,
                },
                false,
            )
            .unwrap_err();
        assert!(error.contains(needle), "{error}");
        machine.holds(Some(V1), None);
    }
    fs::write(&machine.places.interface, "0\n").unwrap();
    assert!(machine.update(V2, false).unwrap_err().contains("interface"));
    machine.holds(Some(V1), None);
    assert!(machine.all("ready"));
}

#[test]
fn a_state_change_needs_a_backup_or_consent() {
    let mut machine = Machine::new();
    machine
        .install(Fixture {
            marker: "bare",
            state: 1,
            extra: "",
            rest: UNITS,
        })
        .unwrap();
    let error = machine.update(MIGRATED, false).unwrap_err();
    assert!(error.contains("--forward-only"), "{error}");
    machine.update(MIGRATED, true).unwrap();
    assert!(!machine.service().join("backups").exists());
    let error = machine.rollback(false).unwrap_err();
    assert!(error.contains("--restore"), "{error}");
    let error = machine.rollback(true).unwrap_err();
    assert!(error.contains("no backup"), "{error}");
    let error = machine.update(V1, true).unwrap_err();
    assert!(error.contains("forward only"), "{error}");
    machine.holds(
        Some(MIGRATED),
        Some(Fixture {
            marker: "bare",
            state: 1,
            extra: "",
            rest: UNITS,
        }),
    );
}

#[test]
fn a_backup_brings_the_state_back() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.state_fails = true;
    let error = machine.update(MIGRATED, false).unwrap_err();
    assert!(
        error.contains("backup: disk full\nnothing changed"),
        "{error}"
    );
    machine.holds(Some(V1), None);
    assert!(machine.all("ready"));

    machine.state_fails = false;
    machine.update(MIGRATED, false).unwrap();
    machine.holds(Some(MIGRATED), Some(V1));
    let backup = machine.service().join("backups").join(machine.digest(V1));
    assert!(backup.join("saved").is_file());
    assert_eq!(fs::metadata(&backup).unwrap().mode() & 0o7777, 0o700);

    // A restore that fails leaves the units stopped and can be tried again.
    machine.state_fails = true;
    let error = machine.rollback(true).unwrap_err();
    assert!(error.contains("restore failed"), "{error}");
    machine.holds(Some(MIGRATED), Some(V1));
    assert!(machine.all("stopped"));
    let pending = format!(
        "pending {} after {}\n",
        machine.digest(V1),
        machine.digest(MIGRATED)
    );
    assert_eq!(machine.selection(), pending);
    machine.state_fails = false;
    machine.rollback(true).unwrap();
    machine.holds(Some(V1), Some(MIGRATED));
    assert!(machine.all("ready"));
}

/// `--restore` puts back what the replaced bundle left, never something
/// from before it last ran, and an update that fails costs no backup.
#[test]
fn only_the_backup_of_the_last_stop_is_restored() {
    const NEXT: Fixture<'static> = Fixture {
        marker: "next",
        state: 3,
        ..V1
    };
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.update(MIGRATED, false).unwrap();
    assert_eq!(machine.backups(), [machine.digest(V1)]);

    // NEXT backs up and then cannot load: V1's stays the one to restore.
    let reload = machine.trace.iter().position(|call| call == "reload");
    machine.fault = Some(Fault::Refused(reload.unwrap()));
    let error = machine.update(NEXT, false).unwrap_err();
    assert!(error.contains("restored "), "{error}");
    machine.fault = None;
    machine.holds(Some(MIGRATED), Some(V1));
    assert_eq!(machine.backups(), [machine.digest(V1)]);
    machine.rollback(true).unwrap();
    machine.holds(Some(V1), Some(MIGRATED));

    // V1 has run since that backup, so it must not come back.
    machine.update(MIGRATED, true).unwrap();
    assert!(machine.backups().is_empty());
    let error = machine.rollback(true).unwrap_err();
    assert!(error.contains("no backup"), "{error}");

    // Each migration that is backed up keeps the last backup alone.
    machine.update(NEXT, false).unwrap();
    assert_eq!(machine.backups(), [machine.digest(MIGRATED)]);
}

#[test]
fn a_restore_whose_units_do_not_stop_changes_nothing() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.update(MIGRATED, false).unwrap();
    machine.stuck = Some("demo-db");
    let error = machine.rollback(true).unwrap_err();
    assert!(error.contains("demo-db is still stopping"), "{error}");
    assert!(error.contains("nothing changed"), "{error}");
    assert!(!machine.calls.iter().any(|call| call.contains("restore ")));
    machine.holds(Some(MIGRATED), Some(V1));
    assert!(machine.all("ready"));
    assert!(machine.selection().starts_with("current "));
}

#[test]
fn a_switch_that_fails_after_a_restore_starts_nothing() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.update(MIGRATED, false).unwrap();
    // Nothing can be renamed over it.
    let block = machine.service().join("current.new");
    fs::create_dir_all(block.join("x")).unwrap();
    let error = machine.rollback(true).unwrap_err();
    assert!(error.contains("units are stopped"), "{error}");
    assert!(error.contains("--restore tries again"), "{error}");
    // The migrated bundle must not meet the state from before it.
    assert!(machine.all("stopped"));
    assert!(!machine.calls.iter().any(|call| call.starts_with("start")));
    assert!(machine.selection().starts_with("pending "));
    machine.holds(Some(MIGRATED), Some(V1));
    fs::remove_dir_all(&block).unwrap();
    machine.rollback(true).unwrap();
    machine.holds(Some(V1), Some(MIGRATED));
    assert!(machine.all("ready"));
    assert!(machine.selection().starts_with("current "));
}

/// Only `current` and the table decide what runs.
#[test]
fn a_blocked_previous_does_not_keep_the_old_bundle_down() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.update(V2, false).unwrap();
    let block = machine.service().join("previous.new");
    fs::create_dir_all(block.join("x")).unwrap();
    let error = machine.update(V3, false).unwrap_err();
    assert!(error.contains("restore failed"), "{error}");
    fs::remove_dir_all(&block).unwrap();
    assert!(machine.all("ready"));
    assert!(machine.selection().starts_with("current "));
    machine.holds(Some(V2), Some(V1));
}

/// While the kept units are asked to start, td-svc already runs the new
/// ones, and fails one that needs a kept unit still stopped.
#[test]
fn a_unit_that_fails_before_what_it_needs_is_started_is_asked_again() {
    const GROWN: Fixture<'static> = Fixture {
        marker: "grown",
        rest: "[unit demo-front]\ntype=daemon\naccount=demo\nexec=bin/demo front\n\
               requires=demo-db\n\n\
               [unit demo-db]\ntype=daemon\naccount=demo\nexec=bin/demo db\n\n\
               [unit demo-new]\ntype=daemon\naccount=demo\nexec=bin/demo new\n\n\
               [unit demo-last]\ntype=daemon\naccount=demo\nexec=bin/demo last\n\
               requires=demo-db,demo-new\n",
        ..V1
    };
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.update(GROWN, false).unwrap();
    machine.holds(Some(GROWN), Some(V1));
    assert!(machine.units.values().all(|state| state == "ready"));
}

/// Every service's units require services-prepare, so a job that made it
/// fail and went back must not leave it so.
#[test]
fn going_back_leaves_services_prepare_ready() {
    let mut machine = Machine::new();
    machine.unprepared = Some(machine.digest(V1));
    let error = machine.install(V1).unwrap_err();
    assert!(error.contains("services-prepare is failed"), "{error}");
    assert!(error.ends_with("restored none"), "{error}");
    assert_eq!(machine.units["services-prepare"], "ready");
    machine.holds(None, None);

    machine.unprepared = None;
    machine.install(V1).unwrap();
    machine.update(MIGRATED, false).unwrap();
    machine.unprepared = Some(machine.digest(V1));
    let error = machine.rollback(true).unwrap_err();
    assert!(error.contains("--restore tries again"), "{error}");
    assert_eq!(machine.units["services-prepare"], "ready");
    assert!(machine.all("stopped"));
    machine.holds(Some(MIGRATED), Some(V1));
}

/// Until the old units run again a restart must find the job unfinished.
#[test]
fn going_back_is_recorded_once_the_old_units_run() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.broken = vec![machine.digest(V2)];
    machine.update(V2, false).unwrap_err();
    let from = |call: &String| call == "note restoring";
    let at = machine.trace.iter().position(from).unwrap();
    let selection = |marks: &Vec<Option<(u64, i64, i64)>>| marks[0];
    let pending = selection(&machine.written[at]);
    assert!(machine.written[at..]
        .iter()
        .all(|marks| selection(marks) == pending));
    assert_ne!(selection(&machine.marks()), pending);
    assert!(machine.selection().starts_with("current "));
}

/// What a failed preparation leaves is its tree, whatever else failed.
#[test]
fn a_failed_preparation_removes_the_tree_even_without_td_firstboot() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.unrecorded = true;
    let error = machine.update(V2, false).unwrap_err();
    assert!(error.contains("no ledger"), "{error}");
    machine.holds(Some(V1), None);
}

#[test]
fn a_state_command_is_td_logins_only() {
    let login = |verb| [bundle::LOGIN, verb, "demo", "--", "/bin/demo", "backup"];
    for verb in [bundle::EXEC_AS, bundle::EXEC_SERVICE_AS] {
        let argv = login(verb);
        assert_eq!(state_command(&argv).unwrap(), &argv[1..]);
    }
    state_command(&login("login")).unwrap_err();
    state_command(&["/bin/td-sh", bundle::EXEC_AS, "demo"]).unwrap_err();
    state_command(&[bundle::LOGIN]).unwrap_err();
    state_command(&[]).unwrap_err();
}

#[test]
fn a_failure_after_a_state_change_is_not_undone() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.broken = vec![machine.digest(MIGRATED)];
    let error = machine.update(MIGRATED, false).unwrap_err();
    assert!(error.starts_with("failed after state change"), "{error}");
    machine.holds(Some(MIGRATED), Some(V1));
    assert!(machine.all("failed"));
    machine.rollback(true).unwrap();
    machine.holds(Some(V1), Some(MIGRATED));
}

#[test]
fn new_accounts_wait_for_a_reboot() {
    let mut machine = Machine::new();
    machine.pending = vec![machine.digest(V1), machine.digest(V2)];
    machine.install(V1).unwrap();
    machine.holds(Some(V1), None);
    assert_eq!(machine.reboots, 1);
    // Nothing could start yet, so td-svc was only asked about the table.
    assert!(machine.calls.iter().all(|call| !call.contains("reload")));
    assert_eq!(machine.notes.last().unwrap(), "reboot requested");

    // After the boot; then an update adds an account and does not reboot:
    // the old units serve until one happens.
    machine.pending.remove(0);
    machine.tool(&[SVC, "reload"]).unwrap();
    let input = machine.nar(V2);
    machine
        .job(
            Kind::Update {
                forward_only: false,
                reboot: false,
            },
            Some(input),
        )
        .unwrap();
    machine.holds(Some(V2), Some(V1));
    assert_eq!(machine.reboots, 1);
    assert!(machine.all("ready"));
    assert!(!machine.calls.iter().any(|call| call.starts_with("stop")));

    // The service itself waits now: V1 runs while `current` says V2.
    // td-firstboot alone says so, for passwd may hold the account already.
    for error in [
        machine.update(V3, false).unwrap_err(),
        machine.rollback(false).unwrap_err(),
    ] {
        assert!(
            error.contains("service demo waits for the next boot"),
            "{error}"
        );
        machine.untouched();
    }
    machine.holds(Some(V2), Some(V1));
    machine.job(Kind::Remove, None).unwrap();
}

#[test]
fn removal_keeps_what_the_operator_and_service_wrote() {
    let mut machine = Machine::new();
    store::configure(&machine.places, "demo", "keys", b"before\n").unwrap();
    machine.install(V1).unwrap();
    machine.update(V2, false).unwrap();
    let error = store::configure(&machine.places, "demo", "other", b"").unwrap_err();
    assert!(error.contains("declares no config file other"), "{error}");
    store::configure(&machine.places, "demo", "keys", b"after\n").unwrap();
    fs::write(machine.service().join("state/data/file"), "kept").unwrap();
    machine.job(Kind::Remove, None).unwrap();
    machine.holds(None, None);
    assert_eq!(machine.units.len(), 1);
    assert_eq!(
        fs::read_to_string(machine.service().join("config/keys")).unwrap(),
        "after\n"
    );
    assert!(machine.service().join("state/data/file").is_file());
    assert_eq!(machine.calls.last().unwrap(), "drop-service-accounts demo");
    assert!(machine
        .job(Kind::Remove, None)
        .unwrap_err()
        .contains("not installed"));
    machine.install(V1).unwrap();
}

#[test]
fn status_names_bundles_units_and_an_interrupted_job() {
    let mut machine = Machine::new();
    assert_eq!(
        report(&machine.places, None, "", &|_| false).unwrap(),
        "No service is installed.\n"
    );
    machine.install(V1).unwrap();
    machine.update(V2, false).unwrap();
    let (one, two) = (machine.digest(V1), machine.digest(V2));
    let units = "demo-db ready pid=3 failures=0\ndemo-front held pid=- failures=9\n";
    assert_eq!(
        report(&machine.places, Some("demo"), units, &|_| false).unwrap(),
        format!(
            "demo\n  current {} commit {COMMIT} state-version 1\n  unit demo-db ready\n  \
             unit demo-front held\n  previous {} commit {COMMIT} state-version 1\n",
            &two[..12],
            &one[..12]
        )
    );
    assert!(report(&machine.places, Some("other"), units, &|_| false).is_err());
    assert_eq!(interrupted(&machine.places).unwrap(), "");
    store::select(&machine.service(), true, &one, Some(&two)).unwrap();
    assert_eq!(
        interrupted(&machine.places).unwrap(),
        format!(
            "service demo interrupted: pending {one} after {two}; its pointers are as the job \
             left them\n"
        )
    );
    for (runs, how) in [(false, "interrupted"), (true, "in progress")] {
        let text = report(&machine.places, None, units, &|name| runs && name == "demo").unwrap();
        let line = format!("demo\n  {how}: pending {one} after {two}\n");
        assert!(text.starts_with(&line), "{text}");
    }
    assert_eq!(
        log_path(&machine.places, "demo", "demo-db").unwrap(),
        machine.places.logs.join("demo-db.log")
    );
    assert!(log_path(&machine.places, "demo", "sshd").is_err());
}

#[test]
fn staging_is_bounded_digest_checked_and_one_at_a_time() {
    // Root's lock file would shut the account that owns the directory out.
    // A test sandbox may show root as another UID.
    let owner = fs::metadata("/").unwrap().uid();
    if uid() != owner {
        let error = stage(Path::new("/"), &mut &b""[..], None, 6).unwrap_err();
        assert!(
            error.contains(&format!("belongs to UID {owner}")),
            "{error}"
        );
    }
    let dir = TempDir::new("td-service-stage").unwrap();
    let digest = crate::sha256::hex_digest(b"bundle");
    fs::write(dir.path().join("input"), "interrupted").unwrap();
    let (lock, found) = stage(dir.path(), &mut &b"bundle"[..], Some(&digest), 6).unwrap();
    assert_eq!(found, digest);
    let error = stage(dir.path(), &mut &b"other"[..], None, 64).unwrap_err();
    assert!(error.contains("another transfer"), "{error}");
    let mut text = String::new();
    take_staged(dir.path(), 6)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "bundle");
    assert!(!dir.path().join("input").exists());
    drop(lock);
    for (bytes, expected, needle) in [
        (&b"bundles"[..], None, "exceeds 6 bytes"),
        (b"bundlf", Some(digest.as_str()), "refused"),
    ] {
        let error = stage(dir.path(), &mut &bytes[..], expected, 6).unwrap_err();
        assert!(error.contains(needle), "{error}");
        assert!(!dir.path().join("input").exists());
    }
    std::os::unix::fs::symlink("/etc/passwd", dir.path().join("input")).unwrap();
    assert!(take_staged(dir.path(), 1 << 20).is_err());
    // Nor is a link to a file its account could not read taken for its own.
    fs::remove_file(dir.path().join("input")).unwrap();
    fs::write(dir.path().join("secret"), "s").unwrap();
    fs::hard_link(dir.path().join("secret"), dir.path().join("input")).unwrap();
    let error = take_staged(dir.path(), 6).unwrap_err();
    assert!(error.contains("own file"), "{error}");
}

/// V1 with demo-front waiting for the config file `keys`.
const WAITING: Fixture<'static> = Fixture {
    marker: "waiting",
    rest: "[unit demo-front]\ntype=daemon\naccount=demo\nexec=bin/demo front\n\
           condition=config/keys\nrequires=demo-db\n\n\
           [unit demo-db]\ntype=daemon\naccount=demo\nexec=bin/demo db\n",
    ..V1
};

#[test]
fn a_unit_may_wait_only_for_its_absent_config_file() {
    let mut machine = Machine::new();
    machine.install(WAITING).unwrap();
    machine.holds(Some(WAITING), None);
    assert_eq!(machine.units["demo-front"], "skipped");
    machine.update(V2, false).unwrap();
    machine.rollback(false).unwrap();
    machine.holds(Some(WAITING), Some(V2));

    // The file is there and td-svc will not take it.
    store::configure(&machine.places, "demo", "keys", b"key\n").unwrap();
    machine.update(V2, false).unwrap();
    machine.distrusts = true;
    let error = machine.rollback(false).unwrap_err();
    assert!(error.contains("demo-front is skipped"), "{error}");
    machine.holds(Some(V2), Some(WAITING));
    machine.distrusts = false;
    machine.rollback(false).unwrap();
    assert!(machine.all("ready"));

    // A unit that waits for nothing has no reason to be skipped.
    let bundle = store::load(&machine.places, "demo", &machine.digest(V2)).unwrap();
    machine.update(V2, false).unwrap();
    machine
        .units
        .insert("services-prepare".into(), "ready".into());
    let table = fs::read_to_string(&machine.places.table).unwrap();
    fs::write(
        &machine.places.table,
        table.replace(
            "[demo-front]\n",
            "[demo-front]\ncondition-path=/var/opt/demo/config/none\n",
        ),
    )
    .unwrap();
    machine.units.insert("demo-front".into(), "stopped".into());
    let error = start(&mut machine, &bundle).unwrap_err();
    assert!(error.contains("demo-front is skipped"), "{error}");
}

#[test]
fn a_runtime_directory_is_the_services_own_or_absent() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    let with = |marker, rest| Fixture { marker, rest, ..V1 };
    let error = machine
        .update(
            with(
                "image",
                "[runtime-dir td-update]\nowner=demo\nmode=0700\n\n\
                 [unit demo-db]\ntype=daemon\naccount=demo\nexec=bin/demo db\n",
            ),
            false,
        )
        .unwrap_err();
    assert!(
        error.contains("runtime directory 'td-update' is the image's"),
        "{error}"
    );
    machine.untouched();

    let own = with(
        "own",
        "[runtime-dir demo-run]\nowner=demo\nmode=0750\n\n\
         [unit demo-front]\ntype=daemon\naccount=demo\nexec=bin/demo front\n\n\
         [unit demo-db]\ntype=daemon\naccount=demo\nexec=bin/demo db\n",
    );
    let held = machine.places.run.join("demo-run");
    fs::create_dir(&held).unwrap();
    std::os::unix::fs::chown(&held, None, Some(uid())).unwrap_or_default();
    fs::set_permissions(&held, fs::Permissions::from_mode(0o700)).unwrap();
    let error = machine.update(own, false).unwrap_err();
    assert!(error.contains("demo-run"), "{error}");
    assert!(!machine.calls.iter().any(|call| call.starts_with("stop")));
    machine.holds(Some(V1), None);

    // What services-prepare made for an earlier bundle of the service.
    let group = fs::metadata(&held).unwrap().gid();
    fs::set_permissions(&held, fs::Permissions::from_mode(0o750)).unwrap();
    if group == uid() {
        machine.update(own, false).unwrap();
        machine.holds(Some(own), Some(V1));
    }
}

/// Another service, installed with `--no-reboot`: its table section is
/// published and its account is not.
fn other_service(machine: &Machine) {
    let digest = "c".repeat(64);
    let service = machine.places.services.join("other");
    let tree = service.join("bundles").join(&digest);
    fs::create_dir_all(&tree).unwrap();
    fs::write(
        tree.join("manifest"),
        "[service]\nname=other\ninterface=1\nstate-version=1\n\n[account other]\n\n\
         [unit other-serve]\ntype=daemon\naccount=other\nexec=bin/other\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(format!("bundles/{digest}"), service.join("current")).unwrap();
}

#[test]
fn a_service_waiting_for_a_boot_is_named_before_anything_changes() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.update(V2, false).unwrap();
    other_service(&machine);
    machine.pending = vec!["c".repeat(64)];
    for error in [
        machine.update(V3, false).unwrap_err(),
        machine.rollback(false).unwrap_err(),
    ] {
        assert!(
            error.contains("service other waits for the next boot"),
            "{error}"
        );
        machine.untouched();
    }
    machine.holds(Some(V2), Some(V1));
    machine.pending.clear();
    machine.update(V3, false).unwrap();
    machine.holds(Some(V3), Some(V2));
}

#[test]
fn a_switch_that_fails_goes_back_whatever_the_state_versions() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    // Nothing can be renamed over it.
    fs::create_dir_all(machine.service().join("previous.new/x")).unwrap();
    let error = machine.update(MIGRATED, false).unwrap_err();
    let one = machine.digest(V1);
    assert!(error.ends_with(&format!("restored {one}")), "{error}");
    assert!(!error.contains("after state change"), "{error}");
    machine.holds(Some(V1), None);
    assert_eq!(
        machine.selection(),
        format!("current {one} previous none\n")
    );
    assert!(machine.all("ready"));
}

#[test]
fn staged_input_never_outlives_its_job() {
    let mut machine = Machine::new();
    let input = machine.places.work.join("input");
    let mut unsupported = V1;
    unsupported.marker = "tools";
    unsupported.extra = "image-tools=/bin/ssh\n";
    machine.install(unsupported).unwrap_err();
    assert!(!input.exists());
    let (digest, file) = machine.nar(V1);
    machine
        .job(
            Kind::Config {
                file: "keys".into(),
            },
            Some((digest.clone(), file.clone())),
        )
        .unwrap();
    assert!(!input.exists());
    assert_eq!(
        fs::read(machine.service().join("config/keys")).unwrap(),
        fs::read(&file).unwrap()
    );

    // An image without bundles refuses before it makes anything.
    let mut machine = Machine::new();
    fs::remove_file(&machine.places.interface).unwrap();
    let error = machine.install(V1).unwrap_err();
    assert!(error.contains("this image runs no service"), "{error}");
    let config = Kind::Config {
        file: "keys".into(),
    };
    let error = machine.job(config, Some((digest, file))).unwrap_err();
    assert!(error.contains("this image runs no service"), "{error}");
    assert!(!machine.places.services.exists() && !machine.places.work.exists());
}

/// The bundle to go back to was admitted by an image that may be gone.
#[test]
fn a_rollback_needs_what_the_image_then_had() {
    let mut machine = Machine::new();
    let tools = Fixture {
        extra: "image-tools=/bin/git\n",
        ..V1
    };
    machine.install(tools).unwrap();
    machine.update(V2, false).unwrap();
    machine.bare = true;
    let error = machine.rollback(false).unwrap_err();
    assert!(error.contains("this image has no /bin/git"), "{error}");
    machine.untouched();
    machine.bare = false;
    fs::remove_file(&machine.places.interface).unwrap();
    let error = machine.rollback(false).unwrap_err();
    assert!(error.contains("this image runs no service"), "{error}");
    assert!(machine.calls.is_empty());
    machine.holds(Some(V2), Some(tools));
    machine.job(Kind::Remove, None).unwrap();
}

#[test]
fn a_restore_needs_the_account_it_runs_as() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    machine.update(MIGRATED, false).unwrap();
    machine.pending = vec![machine.digest(V1)];
    let error = machine.rollback(true).unwrap_err();
    assert!(error.contains("the restore runs as demo"), "{error}");
    assert!(!machine.calls.iter().any(|call| call.starts_with("stop")));
    assert!(machine.all("ready"));
    machine.holds(Some(MIGRATED), Some(V1));
    machine.pending.clear();
    machine.rollback(true).unwrap();
}

#[test]
fn units_stop_before_what_they_need_when_an_update_drops_them() {
    let mut machine = Machine::new();
    machine.install(V1).unwrap();
    let database = Fixture {
        marker: "database",
        rest: "[unit demo-db]\ntype=daemon\naccount=demo\nexec=bin/demo db\n",
        ..V1
    };
    machine.update(database, false).unwrap();
    let stops: Vec<_> = machine
        .calls
        .iter()
        .filter(|call| call.starts_with("stop"))
        .collect();
    assert_eq!(stops, ["stop demo-front", "stop demo-db"]);
}

#[test]
fn status_names_only_what_is_installed_and_says_when_td_svc_fails() {
    let mut machine = Machine::new();
    store::configure(&machine.places, "demo", "keys", b"key\n").unwrap();
    fs::write(machine.places.services.join("stray"), "").unwrap();
    let none = "No service is installed.\n";
    assert_eq!(report(&machine.places, None, "", &|_| false).unwrap(), none);
    let error = report(&machine.places, Some("demo"), "", &|_| false).unwrap_err();
    assert_eq!(error, "demo is not installed");
    machine.install(V1).unwrap();
    let text = described(
        &machine.places,
        None,
        (false, "no control socket\n".into()),
        &|_| false,
    )
    .unwrap();
    assert!(text.contains("unit demo-db unknown"), "{text}");
    assert!(
        text.ends_with("td-svc status failed: no control socket\n"),
        "{text}"
    );
    machine.job(Kind::Remove, None).unwrap();
    assert_eq!(report(&machine.places, None, "", &|_| false).unwrap(), none);
}

#[test]
fn a_hostile_tree_is_removed_by_descriptor_and_within_a_bound() {
    let dir = TempDir::new("td-service-remove").unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "kept").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
    let tree = dir.path().join("tree");
    let sealed = tree.join("a/b");
    fs::create_dir_all(&sealed).unwrap();
    fs::write(sealed.join("file"), "").unwrap();
    std::os::unix::fs::symlink(&outside, tree.join("a/link")).unwrap();
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o555)).unwrap();
    store::remove_tree(&tree).unwrap();
    assert!(!tree.exists());
    store::remove_tree(&tree).unwrap();
    std::os::unix::fs::symlink(&outside, &tree).unwrap();
    store::remove_tree(&tree).unwrap();
    assert!(fs::symlink_metadata(&tree).is_err());
    assert_eq!(
        fs::metadata(&outside).unwrap().mode() & 0o7777,
        0o755,
        "a link in the tree was followed"
    );
    assert!(outside.join("file").exists());

    let deep = |levels: usize| {
        let mut path = tree.clone();
        fs::create_dir(&path).unwrap();
        for _ in 1..levels {
            path.push("d");
            fs::create_dir(&path).unwrap();
        }
    };
    deep(600);
    store::remove_tree(&tree).unwrap();
    assert!(!tree.exists());
    deep(601);
    let error = store::remove_tree(&tree).unwrap_err();
    assert!(error.contains("deeper than 600 directories"), "{error}");
}

/// Two bundles whose state versions differ, each with a unit the other
/// lacks: a reload starts such a unit by itself.
const BEFORE: Fixture<'static> = Fixture {
    marker: "before",
    rest: "[unit demo-front]\ntype=daemon\naccount=demo\nexec=bin/demo front\n\
           requires=demo-db\n\n\
           [unit demo-db]\ntype=daemon\naccount=demo\nexec=bin/demo db\n\n\
           [unit demo-first]\ntype=daemon\naccount=demo\nexec=bin/demo first\n",
    ..V1
};
const AFTER: Fixture<'static> = Fixture {
    marker: "after",
    state: 2,
    rest: "[unit demo-front]\ntype=daemon\naccount=demo\nexec=bin/demo front\n\
           requires=demo-db\n\n\
           [unit demo-db]\ntype=daemon\naccount=demo\nexec=bin/demo db\n\n\
           [unit demo-second]\ntype=daemon\naccount=demo\nexec=bin/demo second\n",
    ..V1
};

/// One change, from a machine that runs `old` after `previous`.
struct Trial {
    before: fn(&mut Machine),
    change: fn(&mut Machine) -> Result<()>,
    old: Option<Fixture<'static>>,
    previous: Option<Fixture<'static>>,
    new: Fixture<'static>,
    /// Whether the new bundle's units change the state for the old one.
    moves: bool,
    /// Whether the new bundle's accounts wait for a boot.
    pending: bool,
}

impl Trial {
    fn machine(&self) -> Machine {
        let mut machine = Machine::new();
        (self.before)(&mut machine);
        if self.pending {
            machine.pending = vec![machine.digest(self.new)];
        }
        machine
    }

    /// Run the change with `fault` and hold what is left to SERVICES.md,
    /// "Failure handling".
    fn fails(&self, fault: Fault) {
        let mut machine = self.machine();
        machine.fault = Some(fault.clone());
        let result = (self.change)(&mut machine);
        let calls = machine.trace.len();
        // A block nothing cleared, or one that still stands.
        if let Some(Fault::Blocked(at, path, stays)) = machine.fault.take() {
            if at < calls && (stays || at + 1 == calls) {
                machine.block(path, false);
            }
        }
        let error = match result {
            // Only what is no step of the change may go wrong unnoticed.
            Ok(()) => {
                println!("{fault:?} of {:?}", machine.trace);
                assert!(matches!(fault, Fault::Blocked(..)), "{fault:?} is lost");
                self.changed(&machine, false);
                return;
            }
            Err(error) => error,
        };
        let seen = format!("{fault:?} of {:?}: {error}", machine.trace);
        // Shown only when an assertion below fails.
        println!("{seen}");
        let new = machine.digest(self.new);
        let current = Pointers::read(&machine.service()).unwrap().current;
        // What stays broken keeps the job from putting things back; only
        // the next try can then be held to anything.
        if !matches!(fault, Fault::Dead(_) | Fault::Blocked(_, _, true)) {
            if current.as_deref() == Some(&new) {
                // Its units run or wait for a boot, or have changed the state.
                let finishing = error.contains("only finishing the job failed");
                let ran = machine.loaded.contains(&new) || self.pending;
                assert!(finishing || self.moves, "{seen}");
                assert!(ran, "{seen}");
                assert_eq!(finishing, !error.contains("after state change"), "{seen}");
                self.changed(&machine, !finishing);
                return;
            }
            assert!(
                !self.moves || !machine.launched.contains(&new),
                "the state moved: {seen}"
            );
            let restoring = machine.trace.iter().any(|call| call == "restore");
            self.unchanged(&machine, restoring, &seen);
        }
        // Whatever failed, the operator's next try is the same command.
        if current.as_deref() != Some(&new) {
            (self.change)(&mut machine).unwrap_or_else(|again| panic!("{seen}\nthen {again}"));
            self.changed(&machine, false);
        }
    }

    fn changed(&self, machine: &Machine, failed: bool) {
        machine.holds(Some(self.new), self.old);
        assert_eq!(machine.rows, Some(machine.digest(self.new)));
        if !self.pending && !failed {
            self.serves(machine, self.new);
        }
    }

    fn serves(&self, machine: &Machine, bundle: Fixture<'_>) {
        let digest = machine.digest(bundle);
        let bundle = store::load(&machine.places, "demo", &digest).unwrap();
        for unit in &bundle.units {
            assert_eq!(machine.units[unit], "ready", "{unit}");
            assert_eq!(machine.served[unit], digest, "{unit}");
        }
    }

    fn unchanged(&self, machine: &Machine, restoring: bool, seen: &str) {
        machine.holds(self.old, self.previous);
        let digest = self.old.map(|old| machine.digest(old));
        assert_eq!(machine.rows, digest, "{seen}");
        let Some(old) = self.old else {
            assert!(!machine.service().join("selection").exists(), "{seen}");
            assert_eq!(machine.units.len(), 1, "{seen}");
            return;
        };
        if restoring {
            assert!(machine.selection().starts_with("pending "), "{seen}");
            assert!(seen.contains("--restore tries again"), "{seen}");
            for (unit, state) in &machine.units {
                assert!(unit == "services-prepare" || state == "stopped", "{seen}");
            }
        } else {
            assert!(machine.selection().starts_with("current "), "{seen}");
            self.serves(machine, old);
        }
    }

    /// Fail every call of the change in turn, and every file it writes
    /// between any two. Of one wait, only the first and last look count.
    fn every_step_fails(&self) {
        let mut machine = self.machine();
        (self.change)(&mut machine).unwrap();
        self.changed(&machine, false);
        let trace = std::mem::take(&mut machine.trace);
        let mut written = std::mem::take(&mut machine.written);
        written.push(machine.marks());
        let looks = |at: usize| trace.get(at).is_some_and(|call| call == "status");
        println!("{trace:?}");
        for at in 0..trace.len() {
            if at > 0 && looks(at - 1) && looks(at) && looks(at + 1) {
                continue;
            }
            self.fails(Fault::Refused(at));
            // A status that is refused and one that is lost are the same.
            if !looks(at) {
                self.fails(Fault::Late(at));
            }
            self.fails(Fault::Dead(at));
            for (index, (_, block)) in WRITTEN.iter().enumerate() {
                if written[at][index] != written[at + 1][index] {
                    self.fails(Fault::Blocked(at, block, false));
                    self.fails(Fault::Blocked(at, block, true));
                }
            }
        }
    }
}

#[test]
fn an_install_may_fail_at_any_step() {
    Trial {
        before: |_| (),
        change: |machine| machine.install(V1),
        old: None,
        previous: None,
        new: V1,
        moves: false,
        pending: false,
    }
    .every_step_fails();
}

#[test]
fn an_update_may_fail_at_any_step() {
    let trial = Trial {
        before: |machine| {
            machine.install(V1).unwrap();
            machine.update(V2, false).unwrap();
        },
        change: |machine| machine.update(V3, false),
        old: Some(V2),
        previous: Some(V1),
        new: V3,
        moves: false,
        pending: false,
    };
    trial.every_step_fails();
    Trial {
        pending: true,
        ..trial
    }
    .every_step_fails();
}

#[test]
fn an_update_that_moves_the_state_may_fail_at_any_step() {
    let trial = Trial {
        before: |machine| machine.install(BEFORE).unwrap(),
        change: |machine| machine.update(AFTER, false),
        old: Some(BEFORE),
        previous: None,
        new: AFTER,
        moves: true,
        pending: false,
    };
    trial.every_step_fails();
    Trial {
        pending: true,
        ..trial
    }
    .every_step_fails();
}

#[test]
fn a_rollback_may_fail_at_any_step() {
    Trial {
        before: |machine| {
            machine.install(V1).unwrap();
            machine.update(V2, false).unwrap();
        },
        change: |machine| machine.rollback(false),
        old: Some(V2),
        previous: Some(V1),
        new: V1,
        moves: false,
        pending: false,
    }
    .every_step_fails();
}

#[test]
fn a_restore_may_fail_at_any_step() {
    Trial {
        before: |machine| {
            machine.install(BEFORE).unwrap();
            machine.update(AFTER, false).unwrap();
        },
        change: |machine| machine.rollback(true),
        old: Some(AFTER),
        previous: Some(BEFORE),
        new: BEFORE,
        moves: true,
        pending: false,
    }
    .every_step_fails();
}
