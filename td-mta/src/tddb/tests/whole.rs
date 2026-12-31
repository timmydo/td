//! The whole mail server as its processes on one machine: a message comes
//! in, td-mail reads and answers it, and the smart host takes the answer.
//! What is outside of the machine stands in this process.
use super::{
    super::{Issuance, Owner},
    certificate::Authority,
    policies::publish,
    settings::{issued, soon, LINE},
    store_server::Store as Server,
    *,
};
use crate::{
    config::preimage,
    machine::{Listening, Machine},
    ports::{IoProgress, Transport},
    tls_io::{TlsIo, TLS_WIRE_BYTES},
    tls_policy::tests::smart_host::{converse, polite, send, Taken},
    transport::TcpTransport,
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::{UnixListener, UnixStream},
        },
    },
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
        Mutex, RwLock,
    },
    thread,
    time::SystemTime,
};
use td_crypto::{
    ClientConfig, ClockHandle, IdentitySelection, ServerConfig, ServerIdentity, TlsProtocol,
    TlsSession, TrustStore,
};
use td_fs::TempDir;
use td_mta_schema::snapshot;

const HOST: &str = "mx.example.test";
const SMART_HOST: &str = "smart-host.test";
const PATIENCE: Duration = Duration::from_secs(300);
const PROTOCOL: &str = "td-fetch 1";

pub(super) type Line = TlsIo<TcpTransport, Box<[u8; TLS_WIRE_BYTES]>>;

/// TLS over `socket`, if both sides agree.
pub(super) fn agree(socket: TcpStream, session: TlsSession) -> Option<Line> {
    let clock = Arc::new(RuntimeClock::new());
    let end = Deadline::after(clock.monotonic().unwrap(), 60_000).unwrap();
    let wire = || Box::new([0; TLS_WIRE_BYTES]);
    let socket = TcpTransport::from_stream(socket).unwrap();
    let line = TlsIo::new(socket, session, clock, end, end, wire(), wire());
    let mut line = line.ok().unwrap();
    while line.handshake().ok()?.is_none() {
        thread::sleep(Duration::from_millis(1));
    }
    Some(line)
}

pub(super) fn time() -> Arc<ClockHandle> {
    let clock = Arc::new(RuntimeClock::new());
    Arc::new(ClockHandle::new(crate::clock::TlsClockSource::new(clock)))
}

/// All that comes before the other side closes.
fn rest(line: &mut impl Transport) -> Vec<u8> {
    let (mut all, mut part) = (Vec::new(), [0; 4096]);
    loop {
        match line.read(&mut part) {
            Ok(IoProgress::Bytes(count)) => all.extend_from_slice(&part[..count]),
            Ok(IoProgress::Pending) => thread::sleep(Duration::from_millis(1)),
            _ => return all,
        }
    }
}

/// What base64 lines say.
fn decoded(lines: &str) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut bytes, mut bits, mut held) = (Vec::new(), 0u32, 0);
    for digit in lines.bytes() {
        let Some(value) = DIGITS.iter().position(|known| *known == digit) else {
            continue;
        };
        bits = bits << 6 | value as u32;
        held += 6;
        if held >= 8 {
            held -= 8;
            bytes.push((bits >> held) as u8);
            bits &= (1 << held) - 1;
        }
    }
    String::from_utf8(bytes).unwrap()
}

/// What is outside of the machine.
struct World {
    mail: TcpListener,
    names: UdpSocket,
    identity: Arc<ServerIdentity>,
    taken: Mutex<Vec<Taken>>,
    over: AtomicBool,
}

impl World {
    fn new(chain: &[u8], key: &[u8]) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let now = now.ok().map(|now| now.as_secs());
        let identity = ServerIdentity::from_pem(chain, key, &[SMART_HOST], now).unwrap();
        let names = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        names
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mail = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        mail.set_nonblocking(true).unwrap();
        Self {
            mail,
            names,
            identity: Arc::new(identity),
            taken: Mutex::default(),
            over: AtomicBool::new(false),
        }
    }

    /// DNS that knows the smart host, the server, and that the server takes
    /// the domain's mail.
    fn answer_names(&self) {
        const ANSWER: &[u8] = &[0xc0, 12, 0];
        while !self.over.load(Ordering::Acquire) {
            let mut packet = [0; 512];
            let Ok((count, peer)) = self.names.recv_from(&mut packet) else {
                continue;
            };
            let (_, length) = crate::dns_wire::Name::read(&packet[..count], 12).unwrap();
            let end = 12 + length + 4;
            let (name, kind) = (&packet[12..12 + length], packet[end - 3]);
            let mut answer = packet[..end].to_vec();
            answer[2] |= 0x80;
            let mut data: Vec<u8> = Vec::new();
            match (name, kind) {
                (b"\x0asmart-host\x04test\x00" | b"\x02mx\x07example\x04test\x00", 1) => {
                    data.extend_from_slice(&Ipv4Addr::LOCALHOST.octets());
                }
                (b"\x07mta-sts\x07example\x04test\x00", 1) => {
                    data.extend_from_slice(&Ipv4Addr::LOCALHOST.octets());
                }
                (b"\x08_mta-sts\x07example\x04test\x00", 16) => {
                    data.push(ANNOUNCED.len() as u8);
                    data.extend_from_slice(ANNOUNCED);
                }
                (b"\x07example\x04test\x00", 15) => {
                    data.extend_from_slice(b"\x00\x0a\x02mx\xc0\x0c");
                }
                _ => {}
            }
            if !data.is_empty() {
                answer[7] = 1;
                answer.extend_from_slice(ANSWER);
                answer.extend_from_slice(&[kind, 0, 1, 0, 0, 0, 60, 0, data.len() as u8]);
                answer.extend_from_slice(&data);
            }
            answer.extend_from_slice(&packet[end..count]);
            let _ = self.names.send_to(&answer, peer);
        }
    }

    /// A smart host that speaks TLS after STARTTLS and takes everything.
    fn take_mail(&self) {
        while !self.over.load(Ordering::Acquire) {
            let Ok((mut socket, _)) = self.mail.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            socket.set_nonblocking(false).unwrap();
            let mut heard = BufReader::new(socket.try_clone().unwrap());
            socket.write_all(b"220 ready\r\n").unwrap();
            let mut plain = |reply: &[u8]| {
                heard.read_line(&mut String::new()).unwrap();
                socket.write_all(reply).unwrap();
            };
            plain(b"250-host\r\n250 STARTTLS\r\n");
            plain(b"220 go on\r\n");
            let config = ServerConfig::new(
                std::slice::from_ref(&self.identity),
                TlsProtocol::Smtp,
                IdentitySelection::DefaultIdentity,
                None,
                time(),
            );
            let session = TlsSession::server(Arc::new(config.unwrap())).unwrap();
            // Its certificate may be refused.
            let Some(mut line) = agree(socket, session) else {
                continue;
            };
            let offer = "250-host\r\n250-8BITMIME\r\n250 AUTH PLAIN";
            converse(&mut line, offer, &polite, &self.taken);
        }
    }

    /// Wait until the smart host has this many messages.
    fn taken(&self, count: usize) -> Vec<Taken> {
        let until = Instant::now() + PATIENCE;
        loop {
            let taken = self.taken.lock().unwrap().clone();
            if taken.len() >= count {
                return taken;
            }
            assert!(Instant::now() < until, "the smart host has {taken:?}");
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Lets the threads of the world end, also when the test fails.
struct Over<'w>(&'w World);
impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.over.store(true, Ordering::Release);
    }
}

/// The program, which cargo built beside these tests. For the tests of the
/// library alone it builds none, and leaves an old one as it is.
pub(super) fn program() -> PathBuf {
    let help = "run all tests of td-mta once, which builds its program";
    let tests = std::env::current_exe().unwrap();
    let (profile, folders) = outputs(&tests);
    let program = profile.join("td-mta");
    let file = std::fs::metadata(&program).expect(help);
    let built = file.modified().unwrap();
    // Every crate of this repository that is in the program, by its folder.
    let mut crates = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR"))];
    let mut at = 0;
    while let Some(home) = crates.get(at).cloned() {
        let manifest = std::fs::read_to_string(home.join("Cargo.toml")).unwrap();
        let (_, uses) = manifest.split_once("[dependencies]").unwrap_or_default();
        let uses = uses.split("\n[").next().unwrap();
        for name in uses.split("path = \"../").skip(1) {
            let other = home.with_file_name(name.split_once('"').unwrap().0);
            if !crates.contains(&other) {
                crates.push(other);
            }
        }
        at += 1;
    }
    assert!(crates.len() > 20, "{crates:?}");
    // Cargo keeps a list of sources by the program's other name.
    let main = files(&folders).find_map(|path| {
        let same = std::fs::metadata(&path)
            .is_ok_and(|other| (other.dev(), other.ino()) == (file.dev(), file.ino()));
        same.then(|| std::fs::read_to_string(path.with_extension("d")).unwrap())
    });
    let mut lists = vec![(main.expect(help), &crates[0])];
    for (library, home) in libraries(&folders, &crates).into_iter().zip(&crates) {
        let (_, list) = library.unwrap_or_else(|| panic!("{home:?}: {help}"));
        lists.push((list, home));
    }
    for (list, home) in lists {
        for source in sources(&list) {
            let changed = std::fs::metadata(home.join(source)).and_then(|file| file.modified());
            assert!(
                changed.is_ok_and(|changed| changed <= built),
                "the program was built from another {source}: {help}"
            );
        }
    }
    program
}

/// Cargo's folder for all that it built with the program `tests`, and the
/// folders in it that programs and libraries come to: `deps` for all of them
/// before Cargo 1.101, since then `build/PACKAGE/HASH/out` for each. Where
/// both have built there are both.
fn outputs(tests: &Path) -> (PathBuf, Vec<PathBuf>) {
    let own = tests.parent().unwrap();
    let up = if own.ends_with("deps") { 1 } else { 4 };
    let profile = own.ancestors().nth(up).unwrap();
    let packages = files(&[profile.join("build")]);
    let units: Vec<_> = packages.flat_map(|package| files(&[package])).collect();
    let outs = units.into_iter().map(|unit| unit.join("out"));
    let folders = std::iter::once(profile.join("deps")).chain(outs);
    (
        profile.to_path_buf(),
        folders.filter(|dir| dir.is_dir()).collect(),
    )
}

/// What is in these folders. One that is none has nothing.
fn files(folders: &[PathBuf]) -> impl Iterator<Item = PathBuf> {
    let all: Vec<_> = folders
        .iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten())
        .map(|entry| entry.unwrap().path())
        .collect();
    all.into_iter()
}

/// The sources that a list of cargo's names.
fn sources(list: &str) -> impl Iterator<Item = &str> {
    let first = list.lines().next().and_then(|line| line.split_once(": "));
    first.map_or("", |(_, all)| all).split_ascii_whitespace()
}

/// For each of these crates, by its folder and this one first, when its
/// library in cargo's `folders` was last built and the list of its sources.
/// Other crates' tests share the folders and see the same crates in
/// folders of their own, whose libraries are not in this program.
fn libraries(folders: &[PathBuf], crates: &[PathBuf]) -> Vec<Option<(SystemTime, String)>> {
    let mut last = vec![None; crates.len()];
    for path in files(folders) {
        let name = path.file_name().unwrap().to_str().unwrap();
        let Some((library, _)) = name
            .strip_suffix(".rlib")
            .and_then(|name| name.strip_prefix("lib")?.rsplit_once('-'))
        else {
            continue;
        };
        let folder = library.replace('_', "-");
        let Some(at) = crates.iter().position(|home| home.ends_with(&folder)) else {
            continue;
        };
        let list = path.with_file_name(name.strip_prefix("lib").unwrap());
        let built = std::fs::metadata(&path).and_then(|file| file.modified());
        let (Ok(built), Ok(list)) = (built, std::fs::read_to_string(list.with_extension("d")))
        else {
            continue;
        };
        // Cargo shortens the paths of the crate it was run for. For any but
        // this one that was a run of its own, in whichever folder.
        let own = |source| match at {
            0 => crates[0].join(source).starts_with(&crates[0]),
            _ => Path::new(source).starts_with(&crates[at]),
        };
        if sources(&list).any(own) {
            last[at] = last[at].take().max(Some((built, list)));
        }
    }
    last
}

#[test]
fn a_library_that_another_crates_tests_built_is_not_the_programs() {
    let dir = TempDir::new("mail-libraries").unwrap();
    let ours = dir.path().join("ours/td-acme");
    let own = dir.path().join("ours/td-mta");
    let build = |folder: &str, name: &str, seconds, source: &Path| {
        let folder = dir.path().join("debug").join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        let file = std::fs::File::create(folder.join(format!("lib{name}.rlib"))).unwrap();
        let built = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        file.set_modified(built).unwrap();
        let list = format!("/deps/{name}.d: {}\n", source.display());
        std::fs::write(folder.join(format!("{name}.d")), &list).unwrap();
        Some((built, list))
    };
    // Built before Cargo 1.101 and since, in turns.
    build("deps", "td_acme-1", 10, &ours.join("src/old.rs"));
    let source = ours.join("src/lib.rs");
    let acme = build("build/td-acme/2/out", "td_acme-2", 20, &source);
    // Newer, and its folder is gone.
    let gone = dir.path().join("other/td-acme/src/lib.rs");
    build("build/td-acme/3/out", "td_acme-3", 30, &gone);
    // Cargo names the sources of the crate it runs for from its folder,
    // which is this one only for this crate.
    build("deps", "td_acme-4", 40, Path::new("src/lib.rs"));
    let mta = build("deps", "td_mta-1", 10, Path::new("src/lib.rs"));
    // A build script's output, as it was named before.
    std::fs::create_dir_all(dir.path().join("debug/build/td-mta-5/out")).unwrap();
    let crates = [own, ours, dir.path().join("ours/td-dns")];
    for tests in ["deps/td_mta-6", "build/td-mta/6/out/td_mta-6"] {
        let (profile, folders) = outputs(&dir.path().join("debug").join(tests));
        assert_eq!(profile, dir.path().join("debug"));
        assert_eq!(folders.len(), 3, "{folders:?}");
        assert_eq!(
            libraries(&folders, &crates),
            [mta.clone(), acme.clone(), None]
        );
    }
}

/// Write to `status` what the time service says when it heard that it is
/// `ahead` seconds before the machine's own time.
pub(super) fn hear(status: &Path, ahead: i64) {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let uptime = std::fs::read_to_string("/proc/uptime").unwrap();
    let (seconds, _) = uptime.split_once('.').unwrap();
    let at = crate::network_time::machine() / 1000 - ahead;
    let at = td_civil::format_rfc3339_utc(at);
    let line = format!("last-sync {at} {} {seconds}000\n", boot.trim_end());
    std::fs::write(status, line).unwrap();
}

/// The machine the server runs on: its store, its files and its listeners.
pub(super) struct Place {
    pub program: PathBuf,
    dir: TempDir,
    /// Where the operator's commands find the store.
    run: PathBuf,
    pub server: Server,
    listeners: [(&'static str, TcpListener); 3],
}

impl Place {
    fn new(names: SocketAddr) -> Self {
        Self::with(td_mta_schema::SCHEMA, names)
    }

    pub fn with(schema: &str, names: SocketAddr) -> Self {
        let dir = TempDir::new("mail-machine").unwrap();
        for name in ["scratch", "home"] {
            let mut private = std::fs::DirBuilder::new();
            private.mode(0o700).create(dir.path().join(name)).unwrap();
        }
        let write = |name: &str, text: String| {
            std::fs::write(dir.path().join(name), text).unwrap();
        };
        write("mail", format!("{HOST} {LINE}\n"));
        write("resolv.conf", format!("nameserver {names}\n"));
        let bound = |role| {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            (role, listener)
        };
        let mut server = Server::on_disk(schema);
        server.start();
        Self {
            program: program(),
            dir,
            run: server.run(),
            server,
            listeners: ["receive", "web", "acme"].map(bound),
        }
    }

    /// Let the time service hear that it is `ahead` seconds before the
    /// machine's own time.
    pub fn hear(&self, ahead: i64) {
        hear(&self.file("time"), ahead);
    }

    /// Begin an operator command.
    fn begin(&self, command: &str) -> Child {
        let mut operator = Command::new(&self.program);
        operator.arg("operator").arg("--run").arg(&self.run);
        operator.arg("--mail").arg(self.file("mail"));
        operator.arg("--resolvers").arg(self.file("resolv.conf"));
        operator.arg("--time").arg(self.file("time"));
        operator.arg("--health").arg(self.file("health"));
        operator.arg("--desk").arg(self.file("desk"));
        for (flag, role) in [("--smtp", "receive"), ("--https", "web")] {
            operator.arg(flag).arg(self.address(role).to_string());
        }
        operator
            .arg("--store")
            .arg(self.server.file("mail.store"))
            .arg("--database-config")
            .arg(self.server.file("mail.conf"))
            .arg("--database")
            .arg(std::env::var_os("TD_MTA_TEST_DB_SERVER").unwrap());
        operator.args(command.split(' '));
        operator.stdin(Stdio::piped()).stdout(Stdio::piped());
        if gives_text(command) {
            operator.stderr(Stdio::piped());
        }
        operator.spawn().unwrap()
    }

    /// What an operator command says, and whether all was well. A refused
    /// backup or report says it on standard error.
    pub fn operator(&self, command: &str, input: &[u8]) -> (bool, Vec<u8>) {
        let mut child = self.begin(command);
        let mut stdin = child.stdin.take().unwrap();
        // A command that is refused reads nothing.
        let _ = stdin.write_all(input);
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        let well = output.status.success();
        let said = if gives_text(command) && !well {
            output.stderr
        } else {
            output.stdout
        };
        (well, said)
    }

    /// The line of a command, and whether all was well.
    pub fn told(&self, command: &str, input: &[u8]) -> (bool, Json) {
        let (well, line) = self.operator(command, input);
        let line = std::str::from_utf8(&line).unwrap();
        (well, td_json::parse(line.trim()).expect(line))
    }

    pub fn done(&self, command: &str, input: &[u8]) -> Json {
        let (well, line) = self.told(command, input);
        assert!(well, "{command}: {line}");
        line
    }

    /// td-fetchd for the people who use this server.
    fn fetch(&self, trust: &[u8]) -> (UnixListener, Fetch) {
        let socket = self.file("home").join("td-fetch");
        std::fs::create_dir(&socket).unwrap();
        let socket = UnixListener::bind(socket.join("socket")).unwrap();
        socket.set_nonblocking(true).unwrap();
        let at = self.address("web");
        let fetch = Fetch(vec![(HOST.into(), at, trust.to_vec())]);
        (socket, fetch)
    }

    /// The same for one who has mail at another server too.
    pub fn fetch_both(&self, trust: &[u8], other: At) -> (UnixListener, Fetch) {
        let (socket, mut fetch) = self.fetch(trust);
        fetch.0.push(other);
        (socket, fetch)
    }

    /// What `td-mail --compare` says of two accounts, each a session, a user
    /// and a password, and its status.
    pub fn compare(&self, accounts: [[&str; 3]; 2], words: &[&str]) -> (Option<i32>, String) {
        let home = self.file("home");
        let config = home.join("both.toml");
        let account = |(name, [session, user, password]): (&str, [&str; 3])| {
            format!(
                "[account.{name}]\nwell_known_url = \"{session}\"\nusername = \"{user}\"\n\
                 password_command = \"echo '{password}'\"\n"
            )
        };
        let text = ["old", "new"].into_iter().zip(accounts).map(account);
        std::fs::write(&config, text.collect::<String>()).unwrap();
        let program = std::env::var_os("TD_MTA_TEST_MAIL_CLIENT");
        let done = Command::new(program.expect("run through crypto-cargo test"))
            .args(["--compare", "old", "new"])
            .arg(format!("--config={}", config.display()))
            .args(words)
            .env("XDG_RUNTIME_DIR", &home)
            .env("XDG_STATE_HOME", home.join("state"))
            .output()
            .unwrap();
        let said = [done.stderr, done.stdout].concat();
        (done.status.code(), String::from_utf8(said).unwrap())
    }

    /// Get the certificate as the ACME service does, and who vouches for it.
    pub fn certified(&self, store: Store<'_>, machine: &Machine) -> Vec<u8> {
        self.done("accept-terms", b"");
        let challenge = RwLock::new(Vec::new());
        let time = self.file("time");
        let issuance = Issuance {
            store,
            certificate: &machine.certificate,
            acme: &machine.acme,
            time: &time,
            challenge: &challenge,
            boot: crate::ids::BootId::from_bytes([7; 16]),
        };
        let mut authority = Authority::new(&issuance);
        authority.certify(&issuance);
        authority.root
    }

    /// The session of an account here.
    pub fn session(&self) -> String {
        let port = self.address("web").port();
        format!("https://{HOST}:{port}/.well-known/jmap")
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn listener(&self, role: &str) -> Option<&TcpListener> {
        let mut known = self.listeners.iter();
        known.find(|(name, _)| *name == role).map(|(_, own)| own)
    }

    /// The service that copies accounts, with a desk of its own, as the
    /// launcher makes one each time.
    pub fn copies(&self) -> Service {
        let service = self.copies_at_once();
        service.says("ready");
        service
    }

    fn copies_at_once(&self) -> Service {
        let path = self.file("desk");
        let _ = std::fs::remove_file(&path);
        let desk = UnixListener::bind(path).unwrap();
        self.serve_at("copy", Some(desk.into()))
    }

    fn address(&self, role: &str) -> SocketAddr {
        self.listener(role).unwrap().local_addr().unwrap()
    }

    pub fn machine(&self, budget: &Budget) -> Machine {
        let text = |name| std::fs::read_to_string(self.file(name)).unwrap();
        let listening = Listening {
            smtp: self.address("receive"),
            https: self.address("web"),
        };
        Machine::new(budget, &text("mail"), &text("resolv.conf"), listening).unwrap()
    }

    /// Start one process the way its unit does.
    pub fn serve(&self, role: &'static str) -> Service {
        self.serve_at(
            role,
            self.listener(role)
                .map(|own| own.try_clone().unwrap().into()),
        )
    }

    pub fn serve_at(&self, role: &'static str, listener: Option<OwnedFd>) -> Service {
        let mut command = Command::new(&self.program);
        command
            .args(["serve", role, "--run"])
            .arg(self.server.run());
        command.arg("--mail").arg(self.file("mail"));
        command.arg("--resolvers").arg(self.file("resolv.conf"));
        command.arg("--time").arg(self.file("time"));
        if role == "web" {
            command.arg("--scratch").arg(self.file("scratch"));
        }
        command.stdin(listener.map_or_else(Stdio::null, Stdio::from));
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tell, said) = mpsc::channel();
        thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = tell.send(line);
            }
        });
        Service { role, child, said }
    }
}

/// Whether the output of an operator command is no line of JSON.
fn gives_text(command: &str) -> bool {
    command == "backup" || command.starts_with("account-copy-report")
}

/// One process of the server.
pub(super) struct Service {
    role: &'static str,
    child: Child,
    said: Receiver<String>,
}

impl Service {
    /// Wait until it says that its state is this.
    pub fn says(&self, state: &str) {
        let expected = format!("\"state\":\"{state}\"");
        let (until, mut before) = (Instant::now() + PATIENCE, Vec::new());
        while let Ok(line) = self
            .said
            .recv_timeout(until.saturating_duration_since(Instant::now()))
        {
            if line.contains(&expected) {
                return;
            }
            before.push(line);
        }
        panic!("{} is not {state} but {before:?}", self.role);
    }

    /// End it as the supervisor does.
    pub fn end(self) {
        let mut stop = Command::new("kill");
        stop.arg("-TERM").arg(self.child.id().to_string());
        assert!(stop.status().unwrap().success());
        self.ends();
    }

    /// Wait until it has ended in order.
    fn ends(mut self) {
        let until = Instant::now() + PATIENCE;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < until, "{} does not end", self.role);
            thread::sleep(Duration::from_millis(20));
        };
        let last: Vec<_> = self.said.iter().collect();
        assert!(status.success(), "{}: {last:?}", self.role);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server's name, where it is, and who vouches for it.
pub(super) type At = (String, SocketAddr, Vec<u8>);

/// What td-fetchd does for td-mail: requests from a socket, over TLS.
pub(super) struct Fetch(Vec<At>);

impl Fetch {
    pub fn serve(&self, listener: &UnixListener, over: &AtomicBool) {
        thread::scope(|scope| {
            while !over.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => drop(scope.spawn(|| self.one(stream))),
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
    }

    fn one(&self, stream: UnixStream) {
        stream.set_nonblocking(false).unwrap();
        let mut input = BufReader::new(stream.try_clone().unwrap());
        let mut next = || {
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            line.trim_end_matches('\n').to_owned()
        };
        assert_eq!(next(), PROTOCOL);
        let (mut method, mut url, mut headers) = (String::new(), String::new(), String::new());
        let mut length = 0;
        loop {
            let line = next();
            match line.split_once(' ') {
                None => break,
                Some(("method", value)) => method = value.to_owned(),
                Some(("url", value)) => url = value.to_owned(),
                Some(("header", value)) => headers.push_str(&format!("{value}\r\n")),
                Some(("body", value)) => length = value.parse().unwrap(),
                Some(_) => {}
            }
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body).unwrap();
        let mut known = self.0.iter();
        let found = known.find_map(|(host, at, trust)| {
            let path = url.strip_prefix(&format!("https://{host}:{}", at.port()))?;
            Some((host, at, trust, path))
        });
        let (host, at, trust, path) = found.unwrap();
        let config = ClientConfig::new(
            &TrustStore::from_pem(trust).unwrap(),
            time(),
            TlsProtocol::Http1,
        );
        let session = TlsSession::client(Arc::new(config.unwrap()), host).unwrap();
        let mut line = agree(TcpStream::connect(at).unwrap(), session).unwrap();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}:{}\r\nConnection: close\r\n\
             Content-Length: {length}\r\n{headers}\r\n",
            at.port()
        );
        send(&mut line, head.as_bytes());
        send(&mut line, &body);
        let all = rest(&mut line);
        let split = all.windows(4).position(|four| four == b"\r\n\r\n").unwrap();
        let (head, body) = (
            std::str::from_utf8(&all[..split]).unwrap(),
            &all[split + 4..],
        );
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap();
        let mut reply = format!("{PROTOCOL}\nstatus {status}\n");
        for header in lines {
            let (name, value) = header.split_once(':').unwrap();
            let name = name.to_ascii_lowercase();
            reply.push_str(&format!("header {name}: {}\n", value.trim()));
        }
        reply.push_str(&format!("body {}\n\n", body.len()));
        let mut stream = stream;
        // The client may have given up.
        let _ = stream.write_all(&[reply.as_bytes(), body].concat());
    }
}

/// td-mail as one person uses it, by its commands instead of its window.
struct Reader {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    home: PathBuf,
}

impl Reader {
    fn start(place: &Place, address: &str, password: &str) -> Self {
        let home = place.file("home").join(address);
        std::fs::create_dir(&home).unwrap();
        let config = home.join("config.toml");
        let port = place.address("web").port();
        let text = format!(
            "[account.test]\nwell_known_url = \"https://{HOST}:{port}/.well-known/jmap\"\n\
             username = \"{address}\"\npassword_command = \"echo {password}\"\n\
             [mail]\nreply_from = \"{address}\"\n"
        );
        std::fs::write(&config, text).unwrap();
        let program = std::env::var_os("TD_MTA_TEST_MAIL_CLIENT");
        let mut child = Command::new(program.expect("run through crypto-cargo test"))
            .arg("--cli")
            .arg(format!("--config={}", config.display()))
            .env("XDG_RUNTIME_DIR", place.file("home"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            home,
        };
        reader.ask(json!({"command": "connect", "account": "test"}));
        reader
    }

    fn ask(&mut self, command: Json) -> Json {
        let answer = self.tell(&command);
        assert_eq!(answer["ok"], json!(true), "{command}: {answer}");
        answer
    }

    fn tell(&mut self, command: &Json) -> Json {
        writeln!(self.input, "{command}").unwrap();
        let mut answer = String::new();
        self.output.read_line(&mut answer).unwrap();
        td_json::parse(answer.trim()).unwrap()
    }

    /// How many seconds td-mail waits before it takes a send whose answer was
    /// lost just now, and of which the server knows nothing, for not made.
    fn patience(&mut self) -> u64 {
        let folders = self.ask(json!({"command": "list_mailboxes"}));
        let folders = folders["mailboxes"].as_array().unwrap();
        let folder = folders[0]["id"].as_str().unwrap();
        let drafts = self.home.join("state/td-mail/drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        let path = drafts.join("td-mail-draft-1-3.eml");
        let from = self.home.file_name().unwrap().to_str().unwrap();
        let draft = format!(
            "From: {from}\nTo: carol@elsewhere.test\nSubject: Lost\n\
             --text follows this line--\nHello.\n"
        );
        std::fs::write(&path, draft).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let now = now.unwrap().as_secs();
        let lost = format!(
            "message-id <lost@example.test>\nsince {now}\nidentity {folder}\ncreate-in {folder}\n"
        );
        std::fs::write(drafts.join("td-mail-draft-1-3.eml.lost"), lost).unwrap();
        let send = json!({"command": "send_draft", "path": path.to_str().unwrap()});
        let answer = self.tell(&send);
        let error = answer["error"].as_str().unwrap();
        let left = error.strip_suffix(" seconds").unwrap_or_default();
        let left = left.rsplit(' ').next().unwrap_or_default();
        left.parse().unwrap_or_else(|_| panic!("{answer}"))
    }

    /// The messages in the folder with this name, newest first.
    fn folder(&mut self, name: &str) -> Vec<Json> {
        let folders = self.ask(json!({"command": "list_mailboxes"}));
        let folders = folders["mailboxes"].as_array().unwrap().to_vec();
        let own = folders.iter().find(|folder| folder["name"] == json!(name));
        let id = own.unwrap()["id"].clone();
        let page = json!({"command": "query_emails", "mailbox_id": id, "limit": 50});
        self.ask(page)["emails"].as_array().unwrap().to_vec()
    }

    /// The folder with this name.
    fn named(&mut self, name: &str) -> Json {
        let folders = self.ask(json!({"command": "list_mailboxes"}));
        let mut folders = folders["mailboxes"].as_array().unwrap().iter();
        let own = folders.find(|folder| folder["name"] == json!(name));
        own.unwrap().clone()
    }

    /// Each folder's name and role, by name.
    fn roles(&mut self) -> Vec<(String, Option<String>)> {
        let folders = self.ask(json!({"command": "list_mailboxes"}));
        let own = |folder: &Json, name: &str| folder[name].as_str().map(str::to_owned);
        let folders = folders["mailboxes"].as_array().unwrap();
        let folders = folders.iter();
        let mut roles: Vec<_> = folders
            .map(|folder| (own(folder, "name").unwrap(), own(folder, "role")))
            .collect();
        roles.sort();
        roles
    }

    /// Answer a message with one line.
    fn answer(&mut self, message: &Json, line: &str) {
        let id = message["id"].clone();
        let reply = self.ask(json!({"command": "reply_draft", "id": id}));
        let drafts = self.home.join("state/td-mail/drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        let path = drafts.join("td-mail-draft-1-2.eml");
        let draft = format!("{}\n{line}\n", reply["draft"].as_str().unwrap());
        std::fs::write(&path, draft).unwrap();
        self.ask(json!({"command": "send_draft", "path": path.to_str().unwrap()}));
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Give `at` a message as another server does.
pub(super) fn hand_in(at: SocketAddr, to: &str, subject: &str) {
    let socket = TcpStream::connect(at).unwrap();
    socket.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut replies = BufReader::new(socket.try_clone().unwrap());
    let mut expect = |code: &str| loop {
        let mut line = String::new();
        replies.read_line(&mut line).unwrap();
        assert!(line.starts_with(code), "{line}");
        if line.as_bytes().get(3) == Some(&b' ') {
            break;
        }
    };
    let say = |text: String| (&socket).write_all(text.as_bytes()).unwrap();
    expect("220");
    say("EHLO elsewhere.test\r\n".into());
    expect("250");
    say("MAIL FROM:<carol@elsewhere.test>\r\n".into());
    expect("250");
    say(format!("RCPT TO:<{to}>\r\n"));
    expect("250");
    say("DATA\r\n".into());
    expect("354");
    say(format!(
        "From: carol@elsewhere.test\r\nTo: {to}\r\nSubject: {subject}\r\n\
         Message-ID: <{}@elsewhere.test>\r\n\r\nHello.\r\n.\r\n",
        subject.replace(' ', "-")
    ));
    expect("250");
    say("QUIT\r\n".into());
    expect("221");
}

/// What `at` says to another server that has mail for `to`.
fn asked(at: SocketAddr, to: &str) -> String {
    let socket = TcpStream::connect(at).unwrap();
    socket.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut replies = BufReader::new(socket.try_clone().unwrap()).lines();
    let mut answer = || loop {
        let line = replies.next().unwrap().unwrap();
        if line.as_bytes().get(3) == Some(&b' ') {
            return line;
        }
    };
    answer();
    for asks in ["EHLO elsewhere.test", "MAIL FROM:<carol@elsewhere.test>"] {
        write!(&socket, "{asks}\r\n").unwrap();
        answer();
    }
    write!(&socket, "RCPT TO:<{to}>\r\n").unwrap();
    answer()
}

/// The folders of a new account, and one that its owner made.
const FOLDERS: [(&str, Option<&str>); 6] = [
    ("Archive", Some("archive")),
    ("Drafts", Some("drafts")),
    ("Inbox", Some("inbox")),
    ("Sent", Some("sent")),
    ("Trash", Some("trash")),
    ("trash", None),
];

/// When anything was last put into Drafts or taken from there, as the number
/// of the account's change.
fn drafts_changed(store: Store<'_>, account: AccountId) -> u64 {
    let mut db = connect(store.schema, store.run, Role::Owner, store.budget);
    let epoch = super::super::service::epoch(&mut db).unwrap().unwrap();
    let args = [account.as_bytes(), &[0; 16]].map(|id| Arg::Value(Value::Bytes(id)));
    let mut changed = 0;
    let read = snapshot::service(&mut db, 5000, epoch.as_bytes(), |db| {
        snapshot::rows(db, "mailbox_list", &args, |row| {
            if let (Some(Value::Text("Drafts")), Some(Value::Uint(at))) = (row.get(1), row.get(6)) {
                changed = at;
            }
            Ok(())
        })
    });
    read.unwrap();
    changed
}

/// What `status` finds wrong.
fn attention(place: &Place, acme: Option<Store<'_>>) -> Vec<String> {
    // The authority of this test is no service, so its sign is given here.
    if let Some(store) = acme {
        let end = Instant::now() + Duration::from_secs(10);
        store.sign(Role::Acme, "ready", false, end).unwrap();
    }
    let (well, line) = place.told("status", b"");
    let found = line["attention"].as_array().unwrap();
    assert_eq!(well, found.is_empty(), "{line}");
    let names = found.iter().map(|name| name.as_str().unwrap().to_owned());
    names.collect()
}

/// What the first policy of `example.test` has as its record.
const ANNOUNCED: &[u8] = b"v=STSv1; id=6119af465d45f083c78a1115cd0f3a13;";
const SERVICES: [&str; 4] = ["receive", "web", "relay", "upkeep"];
const PEOPLE: [&str; 2] = ["alice@example.test", "bob@example.test"];
/// Another one of the first of them, in a domain of its own.
const FURTHER: &str = "info@more.test";

#[test]
fn a_message_comes_in_and_its_answer_goes_out() {
    let _configuration = preimage::tests::lock();
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    let [authority, chain, key] = issued(SMART_HOST);
    let world = World::new(&chain, &key);
    let names = world.names.local_addr().unwrap();
    let mut place = Place::new(names);
    let run = place.server.run();
    let machine = place.machine(&budget);
    let store = Store {
        schema: &mail,
        run: &run,
        budget: &budget,
    };
    thread::scope(|scope| {
        let _over = Over(&world);
        scope.spawn(|| world.answer_names());
        scope.spawn(|| world.take_mail());

        // Nothing is written into the store by a clock that is wrong.
        place.hear(3600);
        // An empty store: everything waits.
        let services = SERVICES.map(|role| place.serve(role));
        let copies = place.copies_at_once();
        for service in services.iter().chain([&copies]) {
            service.says("waiting-for-time");
        }
        assert_eq!(attention(&place, None), ["machine-clock"]);
        let (well, line) = place.told("accept-terms", b"");
        assert_eq!((well, &line["error"]), (false, &json!("clock")));
        place.hear(0);
        for service in &services {
            service.says("waiting-for-setup");
        }
        copies.says("ready");
        let acme = place.serve("acme");
        acme.says("waiting-for-terms");
        let mut challenge = TcpStream::connect(place.address("acme")).unwrap();
        write!(
            challenge,
            "GET /.well-known/acme-challenge/none HTTP/1.1\r\nHost: {HOST}\r\n\r\n"
        )
        .unwrap();
        let mut refused = String::new();
        challenge.read_to_string(&mut refused).unwrap();
        assert!(refused.starts_with("HTTP/1.1 404 "), "{refused}");
        // The authority in this process takes its place.
        acme.end();
        // Who comes meanwhile is sent away at once.
        for (role, answer) in [("receive", "421 "), ("web", "")] {
            let mut heard = String::new();
            let mut socket = TcpStream::connect(place.address(role)).unwrap();
            socket.read_to_string(&mut heard).unwrap();
            assert_eq!(heard.is_empty(), answer.is_empty(), "{heard}");
            assert!(heard.starts_with(answer), "{heard}");
        }
        let missing = ["no-smart-host", "no-account", "terms-not-accepted"];
        assert_eq!(attention(&place, Some(store))[..3], missing);

        // The operator sets the server up. A smart host whose certificate
        // nobody vouches for is not taken.
        let port = world.mail.local_addr().unwrap().port();
        let set = format!("smart-host-set {SMART_HOST} {port} example");
        let (well, line) = place.told(&set, b"secret\n");
        assert_eq!((well, &line["error"]), (false, &json!("certificate")));
        assert_eq!(attention(&place, Some(store))[0], missing[0]);
        let secrets = [b"secret\n", &authority[..]].concat();
        place.done(&set, &secrets);
        let made = PEOPLE.map(|address| {
            let made = place.done(&format!("account-create {address} Ann O'Neil"), b"");
            made["password"].as_str().unwrap().to_owned()
        });
        let again = format!("account-create {}", PEOPLE[0]);
        assert_eq!(place.told(&again, b"").1["error"], json!("exists"));
        let known = place.done("account-list", b"");
        let known = known["accounts"].as_array().unwrap();
        let named = known.iter().map(|one| one["address"].as_str().unwrap());
        assert!(named.eq(PEOPLE), "{known:?}");
        place.done("dns", b"");
        // Mail for Alice comes to an address that she got later.
        place.done(&format!("address-add {} {FURTHER}", PEOPLE[0]), b"");
        let asks = |name| place.told("dns", b"").1.to_string().contains(name);
        assert!(asks("more.test"));
        let [receive, web, relay, upkeep] = services;
        relay.says("ready");
        upkeep.says("ready");
        for service in [&receive, &web] {
            service.says("waiting-for-certificate");
        }
        let root = place.certified(store, &machine);
        receive.says("ready");
        web.says("ready");
        // A policy whose host has no certificate yet disturbs neither.
        place.done("mta-sts-set example.test testing", b"");
        let shown = place.told("dns", b"").1["records"].to_string();
        let announced = std::str::from_utf8(ANNOUNCED).unwrap();
        let record = format!("\"value\":\"{announced}\",\"found\":true");
        assert!(shown.contains(&record), "{shown}");
        place.done("mta-sts-set example.test testing 60", b"");
        let line = place.told("dns", b"").1.to_string();
        assert!(line.contains("\"found\":\"another policy\""), "{line}");
        let named = attention(&place, Some(store));
        assert!(named.iter().any(|name| name == "mta-sts"), "{named:?}");
        place.done("mta-sts-set example.test off", b"");
        let well = |name: &str| {
            let line = place.told("status", b"").1;
            line["services"][name] == json!("ready")
        };
        // Each writes its state soon after it has said it.
        let until = Instant::now() + PATIENCE;
        while !SERVICES.iter().all(|name| well(name)) {
            assert!(Instant::now() < until, "{:?}", place.told("status", b""));
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(attention(&place, Some(store)), ["backup"]);
        // A clock that goes wrong while they work sends them back to wait,
        // and who comes then is asked to come again.
        place.hear(3600);
        for service in [&receive, &web, &relay, &upkeep, &copies] {
            service.says("waiting-for-time");
        }
        let mut heard = String::new();
        let mut socket = TcpStream::connect(place.address("receive")).unwrap();
        socket.read_to_string(&mut heard).unwrap();
        assert!(heard.starts_with("421 "), "{heard}");
        place.hear(0);
        for service in [&receive, &web, &relay, &upkeep, &copies] {
            service.says("ready");
        }

        let over = &world.over;
        let (socket, fetch) = place.fetch(&root);
        scope.spawn(move || fetch.serve(&socket, over));
        let mut readers: Vec<_> = PEOPLE
            .iter()
            .zip(&made)
            .map(|(address, password)| Reader::start(&place, address, password))
            .collect();
        for (address, to) in PEOPLE.into_iter().zip([FURTHER, PEOPLE[1]]) {
            hand_in(place.address("receive"), to, &format!("For {address}"));
        }
        // The answers wait while the relay is away, and survive that
        // everything ends.
        relay.end();
        let begun = Instant::now();
        for (reader, address) in readers.iter_mut().zip(PEOPLE) {
            let inbox = reader.folder("Inbox");
            assert_eq!(inbox.len(), 1, "{inbox:?}");
            assert_eq!(inbox[0]["subject"], json!(format!("For {address}")));
            reader.answer(&inbox[0], &format!("Grüße von {address}."));
        }
        // With no folder in its settings td-mail finds all it needs in an
        // account that nobody has touched.
        for ((reader, address), known) in readers.iter_mut().zip(PEOPLE).zip(known) {
            let account = AccountId::parse(known["account"].as_str().unwrap()).unwrap();
            assert!(drafts_changed(store, account) > 1, "never a draft");
            assert_eq!(reader.folder("Drafts").len(), 0);
            assert_eq!(reader.folder("Sent").len(), 1);
            for (command, folder) in [("archive", "Archive"), ("delete_email", "Trash")] {
                hand_in(place.address("receive"), address, command);
                let inbox = reader.folder("Inbox");
                let new = inbox.iter().find(|one| one["subject"] == json!(command));
                let id = new.unwrap()["id"].clone();
                reader.ask(json!({"command": command, "id": id}));
                let filed = reader.folder(folder);
                assert_eq!((filed.len(), &filed[0]["id"]), (1, &id));
            }
            assert_eq!(reader.folder("Inbox").len(), 1);
            // A folder has no role for its name.
            reader.ask(json!({"command": "create_mailbox", "name": "trash"}));
            let own = FOLDERS.map(|(name, role)| (name.into(), role.map(str::to_owned)));
            assert_eq!(reader.roles(), own);
            // It gets another name and another place, and both back.
            let id = reader.named("trash")["id"].clone();
            let into = reader.named("Archive")["id"].clone();
            let rename =
                |name| json!({"command": "rename_mailbox", "mailbox_id": id, "name": name});
            let put =
                |into| json!({"command": "move_mailbox", "mailbox_id": id, "parent_id": into});
            reader.ask(rename("Kept"));
            reader.ask(put(&into));
            assert_eq!(reader.named("Kept")["parent_id"], into);
            let refused = reader.tell(&json!({
                "command": "move_mailbox", "mailbox_id": into, "parent_id": id
            }));
            let why = refused["error"].as_str().unwrap();
            assert!(why.contains("cannot go into itself"), "{refused}");
            reader.ask(put(&Json::Null));
            reader.ask(rename("trash"));
            assert_eq!(reader.roles(), own);
        }
        let waiting = place.told("status", b"").1;
        let oldest = waiting["oldest_unsent_minutes"].as_u64().unwrap();
        assert!(oldest <= begun.elapsed().as_secs() / 60, "{waiting}");
        assert!(waiting.get("network_time_last_heard").is_none());
        assert_eq!(waiting["fullest_account_percent"], json!(0), "{waiting}");
        let fullest = waiting["fullest_account"].as_str().unwrap();
        assert!(PEOPLE.contains(&fullest), "{waiting}");
        // They go to whichever smart host is set when they are sent.
        place.done(&format!("{set}-two"), &secrets);
        let (well, backup) = place.operator("backup", b"");
        assert!(well);
        for service in [receive, web, upkeep, copies] {
            service.end();
        }
        // The ports are still bound, but nobody answers there.
        assert_eq!(attention(&place, Some(store)), ["services"]);
        let line = place.told("status", b"").1;
        for name in ["receive", "web", "copy"] {
            assert_eq!(line["services"][name], json!("unreachable"));
        }
        let _copies = place.copies();
        assert!(world.taken(0).is_empty());
        place.done(&format!("address-remove {FURTHER}"), b"");
        assert!(!asks("more.test"));
        place.server.stop();
        let services = ["receive", "web", "relay", "upkeep"].map(|role| place.serve(role));
        let acme = place.serve("acme");
        for service in services.iter().chain([&acme]) {
            service.says("waiting-for-store");
        }
        place.server.start();
        for service in &services {
            service.says("ready");
        }
        acme.says("ready");
        acme.end();
        let refused = asked(place.address("receive"), FURTHER);
        assert!(refused.starts_with("550 "), "{refused}");

        let mut taken = world.taken(2);
        taken.sort_by(|a, b| a.from.cmp(&b.from));
        for (taken, address) in taken.iter().zip(PEOPLE) {
            assert_eq!(taken.from, address);
            assert_eq!(taken.to, ["carol@elsewhere.test"]);
            // Any smart host takes it, whatever language it is in.
            assert!(taken.body.is_ascii(), "{}", taken.body);
            let (head, body) = taken.body.split_once("\r\n\r\n").unwrap();
            let subject = base64(format!("Re: For {address}").as_bytes());
            assert!(head.contains(&subject), "{head}");
            let body = decoded(body);
            let line = format!("Grüße von {address}.");
            assert!(body.contains(&line), "{body}");
        }
        for reader in &mut readers {
            assert_eq!(reader.folder("Sent").len(), 1);
            // Longer than the server works on a request, with half a minute
            // for the request to arrive.
            let working = Duration::from_millis(super::super::api::EXECUTION_MS).as_secs();
            assert!(reader.patience() > working + 30);
        }
        assert_eq!(attention(&place, Some(store)), [""; 0]);
        let sent = place.told("status", b"").1;
        assert!(sent.get("oldest_unsent_minutes").is_none(), "{sent}");
        let events = place.done("logs 5", b"");
        let events = events["events"].as_array().unwrap();
        assert_eq!(events.len(), 5);
        assert!(events.iter().all(|own| own["event"].as_object().is_some()));
        // A server in use is never replaced by a backup.
        let (well, line) = place.told("restore", &backup);
        assert_eq!((well, &line["error"]), (false, &json!("in-use")));
        // With other DNS servers each has to begin anew.
        let resolvers = place.file("resolv.conf");
        let mut other = std::fs::read_to_string(&resolvers).unwrap();
        other.push_str("nameserver 127.0.0.2\n");
        std::fs::write(&resolvers, other).unwrap();
        for service in services {
            service.ends();
        }
        place.server.stop();

        // The machine is lost. The backup is from before the answers were
        // sent, so in it they still wait.
        let mut place = Place::new(names);
        place.hear(0);
        let services = SERVICES.map(|role| place.serve(role));
        for service in &services {
            service.says("waiting-for-setup");
        }
        let acme = place.serve("acme");
        acme.says("waiting-for-terms");
        let line = place.done("restore", &backup);
        assert_eq!(line["devices_revoked"], json!(2));
        assert_eq!(line["undecided_recipients"], json!(2));
        place.server.ended();
        place.server.start();
        for service in &services {
            service.says("ready");
        }
        let (socket, fetch) = place.fetch(&root);
        scope.spawn(move || fetch.serve(&socket, over));
        for address in PEOPLE {
            let made = place.done(&format!("device-create {address} new laptop"), b"");
            let mut reader = Reader::start(&place, address, made["password"].as_str().unwrap());
            // The relay reports that it does not know what became of the
            // answer, instead of sending it a second time.
            let until = Instant::now() + PATIENCE;
            while reader.folder("Inbox").len() < 2 {
                assert!(Instant::now() < until, "no report for {address}");
                thread::sleep(Duration::from_millis(200));
            }
            let own = FOLDERS.map(|(name, role)| (name.into(), role.map(str::to_owned)));
            assert_eq!(reader.roles(), own);
            let devices = place.done(&format!("device-list {address}"), b"");
            let devices = devices["devices"].as_array().unwrap();
            let revoked = devices.iter().filter(|one| one.get("revoked").is_some());
            assert_eq!((devices.len(), revoked.count()), (2, 1));
        }
        assert_eq!(world.taken(0).len(), 2);
        acme.end();
        for service in services {
            service.end();
        }
    });
}

#[test]
fn an_account_that_got_no_password_is_told_of() {
    let mut place = Place::new((Ipv4Addr::LOCALHOST, 53).into());
    place.hear(0);
    place.done("account-list", b"");
    let run = place.server.run();
    // The store takes ever more changes before it takes no other one.
    for changes in 0..9 {
        let relay = Relay::later(&run, Role::Owner, Cut::Before, changes, usize::MAX);
        place.run = relay.run();
        let address = format!("a{changes}@example.test");
        let (well, line) = place.told(&format!("account-create {address}"), b"");
        assert!(!well, "{line}");
        place.run.clone_from(&run);
        let known = place.done("account-list", b"").to_string();
        let help = line["help"].as_str().unwrap();
        assert_eq!(known.contains(&address), help.contains("device-create"));
        if known.contains(&address) {
            place.done(&format!("device-create {address} laptop"), b"");
            return;
        }
    }
    panic!("no account");
}

/// None of these is a fault, and each has a way on.
#[test]
fn a_refused_command_says_what_to_do() {
    let place = Place::new((Ipv4Addr::LOCALHOST, 53).into());
    place.hear(0);
    let refused = |command: &str, error: &str, way: &str| {
        let (well, line) = place.told(command, b"");
        assert_eq!((well, &line["error"]), (false, &json!(error)), "{line}");
        assert!(line["help"].as_str().unwrap().contains(way), "{line}");
    };
    place.done("account-create a@example.test", b"");
    // It has an address already, also in another domain.
    for address in [
        "postmaster@example.test",
        "Postmaster@other.test",
        "\"post\\master\"@example.test",
    ] {
        let create = format!("account-create {address}");
        refused(&create, "postmaster", "goes to a@example.test, the account");
    }
    refused("account-create a..b@example.test", "invalid", "NAME@DOMAIN");
    refused("device-list nobody", "invalid", "NAME@DOMAIN");
    let long = format!("device-create a@example.test {}", "x".repeat(129));
    refused(&long, "label", "128 bytes");

    let budget = budget();
    let schema = MailSchema::load(&budget).unwrap();
    let store = Store {
        schema: &schema,
        run: &place.server.run(),
        budget: &budget,
    };
    let known = place.done("account-list", b"");
    let account = known["accounts"][0]["account"].as_str().unwrap();
    let account = AccountId::parse(account).unwrap();
    let mut owner = Owner::open(store, soon(), true).unwrap();
    for _ in 1..256 {
        owner.create_device(account, "laptop").unwrap();
    }
    drop(owner);
    let more = "device-create a@example.test more";
    refused(more, "devices", "device-revoke");

    for other in 1..16 {
        place.done(&format!("account-create a{other}@example.test"), b"");
    }
    refused("account-create b@example.test", "accounts", "address-add");
}

/// A further address receives, and going back takes no mail away.
#[test]
fn an_address_is_given_to_one_account_and_taken_away() {
    let place = Place::new((Ipv4Addr::LOCALHOST, 53).into());
    place.hear(0);
    let refused = |command: &str, error: &str, way: &str| {
        let (well, line) = place.told(command, b"");
        assert_eq!((well, &line["error"]), (false, &json!(error)), "{line}");
        assert!(line["help"].as_str().unwrap().contains(way), "{line}");
    };
    let shown = || {
        let known = place.done("account-list", b"");
        let known = known["accounts"].as_array().unwrap().iter();
        let owned = |one: &Json, name: &str| one[name].as_str().unwrap().to_owned();
        let known = known.map(|one| (owned(one, "address"), owned(one, "account")));
        known.collect::<Vec<_>>()
    };
    for address in PEOPLE {
        place.done(&format!("account-create {address}"), b"");
    }
    let [alice, bob] = PEOPLE;
    place.done(&format!("address-add {alice} Info@more.test"), b"");
    let known = shown();
    assert_eq!(known.len(), 3);
    assert_eq!(known[2], ("Info@more.test".into(), known[0].1.clone()));

    // Each address is one account's, and says whose.
    for command in [
        format!("address-add {bob} info@more.test"),
        format!("address-add {alice} info@more.test"),
        "account-create info@more.test".into(),
    ] {
        refused(&command, "exists", alice);
    }
    refused(&format!("address-add {alice} {bob}"), "exists", bob);
    for (account, name) in [(bob, "postmaster"), (alice, "\"Post\\master\"")] {
        let add = format!("address-add {account} {name}@more.test");
        refused(&add, "postmaster", alice);
    }
    refused(
        "address-add who@example.test x@more.test",
        "missing",
        "list",
    );
    refused(&format!("address-add {alice} nobody"), "address", "@");
    refused("address-remove who@example.test", "missing", "account-list");
    refused(&format!("address-remove {alice}"), "first", "sends with");
    assert_eq!(shown(), known);

    // Any of its addresses names the account.
    let made = place.done("device-create info@more.test phone", b"");
    assert_eq!(made["username"], json!(alice));
    refused("address-remove alice@EXAMPLE.test", "first", "sends with");
    let line = place.done("address-remove info@MORE.test", b"");
    assert_eq!(line["mail_here"], json!("stays"));
    assert_eq!(shown(), known[..2]);
    place.done(&format!("address-add {bob} info@more.test"), b"");
    assert_eq!(shown()[2].1, known[1].1);
}

/// The store's server waits for the clock too, so `status` has to say why
/// without it.
#[test]
fn status_tells_of_a_wrong_clock_while_there_is_no_store() {
    let mut place = Place::new((Ipv4Addr::LOCALHOST, 53).into());
    place.run = place.file("nothing");
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let refused = format!("last-sync never\nlast-result offline\nrefused {boot}");
    std::fs::write(place.file("time"), refused).unwrap();
    let why = ["no-network-time", "machine-clock"];
    assert_eq!(attention(&place, None), why);
    for command in ["account-list", "account-create a@example.test", "backup"] {
        assert_eq!(place.told(command, b"").1["error"], json!("clock"));
    }
    // With the right clock it is the store that is missing.
    place.hear(0);
    for command in ["account-list", "backup", "status"] {
        let (well, line) = place.told(command, b"");
        assert_eq!((well, &line["stage"]), (false, &json!("store")), "{line}");
    }
}

#[test]
fn a_policy_is_set_only_where_it_can_be_served() {
    let place = Place::new((Ipv4Addr::LOCALHOST, 53).into());
    place.hear(0);
    place.done("account-create a@example.test", b"");
    let refused = |command: &str| {
        let (well, line) = place.told(command, b"");
        assert!(!well, "{command}: {line}");
        let word = |name: &str| line[name].as_str().unwrap_or_default().to_owned();
        (word("error"), word("help"))
    };
    let set = |rest: &str| format!("mta-sts-set {rest}");
    let status = || {
        let line = place.told("status", b"").1;
        let all = line["attention"].as_array().unwrap();
        let named = all.iter().any(|one| *one == json!("mta-sts"));
        (line.get("mta_sts").cloned(), named)
    };
    let (error, help) = refused(&set("example.test testing"));
    assert_eq!(error, "terms");
    assert!(help.contains("accept-terms"), "{help}");
    place.done("accept-terms", b"");
    for (rest, error) in [
        ("other.test testing", "missing"),
        ("example.test on", "mode"),
        ("example.test testing 31557601", "age"),
        ("example.test testing soon", "age"),
        // Nobody could read it.
        ("example.test enforce", "not-served"),
    ] {
        assert_eq!(refused(&set(rest)).0, error, "{rest}");
    }
    assert_eq!(status(), (None, false));
    let id = |rest: &str| {
        let line = place.done(&set(rest), b"");
        line["id"].as_str().map(str::to_owned)
    };
    let first = id("example.test testing").unwrap();
    assert!(ANNOUNCED.ends_with(format!("id={first};").as_bytes()));
    assert_eq!(id("example.test testing").unwrap(), first);
    let longer = id("example.test testing 172800").unwrap();
    assert_ne!(longer, first);
    let line = place.done(&set("EXAMPLE.test none"), b"");
    let policy = "https://mta-sts.example.test/.well-known/mta-sts.txt";
    assert_eq!(line["policy"], json!(policy));
    let expected = json!([
        {"domain": "example.test", "mode": "none", "certificate_failures": 0}
    ]);
    assert_eq!(status(), (Some(expected), true));
    assert_eq!(id("example.test off"), None);
    assert_eq!(status(), (None, false));
}

#[test]
fn a_policy_with_a_certificate_is_enforced_and_fifteen_domains_have_one() {
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    let place = Place::new((Ipv4Addr::LOCALHOST, 53).into());
    place.hear(0);
    let run = place.server.run();
    let store = Store {
        schema: &mail,
        run: &run,
        budget: &budget,
    };
    place.done("account-create a@example.test", b"");
    place.done("accept-terms", b"");
    place.done("mta-sts-set example.test testing", b"");
    let asked = place.machine(&budget).policy(&budget, "example.test");
    publish(store, &asked.unwrap().certificate, "mta-sts.example.test");
    place.done("mta-sts-set example.test enforce", b"");
    let line = place.told("status", b"").1;
    let policy = &line["mta_sts"][0];
    assert_eq!(policy["mode"], json!("enforce"), "{line}");
    let days = policy["certificate_days"].as_i64().unwrap();
    assert!((58..=60).contains(&days), "{line}");
    let named = line["attention"].as_array().unwrap();
    assert!(!named.contains(&json!("mta-sts")), "{line}");

    // A domain that could have no page gets no policy.
    let add = |domain: &str| {
        let command = format!("address-add a@example.test a@{domain}");
        place.done(&command, b"");
        place.told(&format!("mta-sts-set {domain} testing"), b"")
    };
    let (well, line) = add("example.0x1f");
    assert_eq!((well, &line["error"]), (false, &json!("domain")), "{line}");
    for number in 2..=15 {
        let (well, line) = add(&format!("d{number}.test"));
        assert!(well, "{line}");
    }
    let (well, line) = add("d16.test");
    assert_eq!((well, &line["error"]), (false, &json!("policies")));
    let help = line["help"].as_str().unwrap();
    assert!(help.starts_with("15 domains have a policy"), "{help}");
    // One that has a policy can still change it, and off makes room.
    place.done("mta-sts-set d15.test testing 60", b"");
    place.done("mta-sts-set d15.test off", b"");
    place.done("mta-sts-set d16.test testing", b"");
}

#[test]
fn a_restore_leaves_a_server_alone_that_got_an_account_meanwhile() {
    let place = Place::new((Ipv4Addr::LOCALHOST, 53).into());
    place.hear(0);
    let (well, backup) = {
        place.done("accept-terms", b"");
        place.operator("backup", b"")
    };
    assert!(well);
    // No service ever gave a sign.
    let found = |name: &str| attention(&place, None).iter().any(|own| own == name);
    assert!(found("services") && !found("backup"));
    let line = place.told("status", b"").1;
    assert_eq!(line["services"]["relay"], json!("silent"));
    // One that ends again and again is not well, whatever it says.
    for start in 1..=5 {
        let relay = place.serve("relay");
        relay.says("waiting-for-setup");
        relay.end();
        let line = place.told("status", b"").1;
        let restarts = line["services"]["relay"] == json!("restarting");
        assert_eq!(restarts, start == 5, "{line}");
    }
    // A backup from tomorrow is none.
    // It needs no DNS, which a network that is down does not name.
    std::fs::remove_file(place.file("resolv.conf")).unwrap();
    assert!(!found("backup"));
    assert_eq!(place.told("dns", b"").1["stage"], json!("resolvers"));
    let mark = std::fs::File::open(place.server.file("mail.backed-up")).unwrap();
    let day = Duration::from_secs(24 * 60 * 60);
    mark.set_modified(std::time::SystemTime::now() + day)
        .unwrap();
    assert!(found("backup"));

    // Each command answers one line.
    let (_, logs) = place.operator("logs", b"");
    assert_eq!(logs.iter().filter(|byte| **byte == b'\n').count(), 1);

    let restore = |meanwhile: &dyn Fn(), error: &str| {
        let mut restore = place.begin("restore");
        let mut input = restore.stdin.take().unwrap();
        let (first, second) = backup.split_at(backup.len() / 2);
        input.write_all(first).unwrap();
        // It has looked at the clock and at the accounts once it reads.
        let stage = place.server.file("mail.stage").join("backup");
        let until = Instant::now() + PATIENCE;
        while !stage.exists() {
            assert!(Instant::now() < until, "it does not begin");
            thread::sleep(Duration::from_millis(10));
        }
        meanwhile();
        input.write_all(second).unwrap();
        drop(input);
        let output = restore.wait_with_output().unwrap();
        let line = String::from_utf8(output.stdout).unwrap();
        assert!(line.contains(&format!("\"error\":\"{error}\"")), "{line}");
    };
    restore(&|| place.hear(3600), "clock");
    place.hear(0);
    let made = || {
        place.done(&format!("account-create {}", PEOPLE[0]), b"");
    };
    restore(&made, "in-use");

    // The time service has heard nothing since the machine started.
    let old = "last-sync 2026-01-01T00:00:00Z 0f7b1a52-0000-4000-8000-000000000002 5\n";
    for (told, last) in [
        (old, "2026-01-01T00:00:00Z"),
        ("last-sync never\n", "never"),
    ] {
        std::fs::write(place.file("time"), told).unwrap();
        assert!(found("no-network-time"));
        let line = place.told("status", b"").1;
        assert_eq!(line["network_time_last_heard"], json!(last));
    }
    place.hear(0);

    let known = place.done("account-list", b"");
    assert_eq!(known["accounts"].as_array().unwrap().len(), 1);
    // Whoever signs in has to write the name as it was made.
    let other = place.done("device-create alice@EXAMPLE.test other", b"");
    assert_eq!(other["username"], json!(PEOPLE[0]));
}
