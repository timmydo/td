//! `td-mux open` as td-ssh's `RemoteCommand` with `Reconnect yes`, over a line that
//! goes dead without an error: a relay between them that stops passing bytes on.
use super::*;
use std::{
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
        Arc,
    },
};

pub(super) fn programs() -> PathBuf {
    PathBuf::from(std::env::var_os("TD_MUX_SSH_BIN").unwrap())
}

/// td-sshd for one key, which it shares with every other one here.
pub(super) struct Daemon {
    child: Child,
    pub(super) port: u16,
    host_key: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    pub(super) fn start(home: &Home, name: &str) -> Self {
        Self::with_shell(home, name, Path::new("/bin/sh"))
    }

    pub(super) fn with_shell(home: &Home, name: &str, shell: &Path) -> Self {
        let bin = programs();
        let dir = home.0.path();
        for key in ["client", name] {
            if dir.join(key).exists() {
                continue;
            }
            assert!(Command::new(bin.join("td-ssh-keygen"))
                .args(["-q", "-t", "ed25519", "-N", "", "-f", key])
                .env_clear()
                .env("HOME", dir)
                .current_dir(dir)
                .status()
                .unwrap()
                .success());
        }
        let ssh = dir.join(".ssh");
        if !ssh.exists() {
            fs::create_dir(&ssh).unwrap();
            fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let authorized = ssh.join("authorized_keys");
        fs::copy(dir.join("client.pub"), &authorized).unwrap();
        fs::set_permissions(authorized, fs::Permissions::from_mode(0o600)).unwrap();
        let config = dir.join(format!("{name}_config"));
        fs::write(&config, format!("Port 0\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile .ssh/authorized_keys\nPermitRootLogin no\n", dir.join(name).display())).unwrap();
        let log = dir.join(format!("{name}.log"));
        let mut daemon = Self {
            child: Command::new(bin.join("td-sshd"))
                .arg("-f")
                .arg(config)
                .args(["--single-user", "tester"])
                .env_clear()
                .env("HOME", dir)
                .env("SHELL", shell)
                .current_dir(dir)
                .stderr(fs::File::create(&log).unwrap())
                .spawn()
                .unwrap(),
            port: 0,
            host_key: fs::read_to_string(dir.join(format!("{name}.pub"))).unwrap(),
        };
        let until = Instant::now() + WAIT;
        loop {
            let text = fs::read_to_string(&log).unwrap();
            if let Some(port) = text
                .split("listening on port ")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse().ok())
            {
                daemon.port = port;
                return daemon;
            }
            assert!(
                Instant::now() < until && daemon.child.try_wait().unwrap().is_none(),
                "{text}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub(super) fn known_as(&self, port: u16) -> String {
        format!("[127.0.0.1]:{port} {}", self.host_key)
    }
}

/// The network: `cut` leaves every connection there is open and dead, and new ones
/// with them until `mend`, which brings none of the old ones back.
struct Relay {
    port: u16,
    to: Arc<AtomicU16>,
    down: Arc<AtomicBool>,
    dead_below: Arc<AtomicUsize>,
    made: Arc<AtomicUsize>,
}

impl Relay {
    fn to(port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = Self {
            port: listener.local_addr().unwrap().port(),
            to: Arc::new(AtomicU16::new(port)),
            down: Arc::default(),
            dead_below: Arc::default(),
            made: Arc::default(),
        };
        let (to, down) = (relay.to.clone(), relay.down.clone());
        let (dead_below, made) = (relay.dead_below.clone(), relay.made.clone());
        thread::spawn(move || {
            let mut held = Vec::new();
            for near in listener.incoming() {
                let near = near.unwrap();
                if down.load(Ordering::SeqCst) {
                    held.push(near);
                    continue;
                }
                let id = made.fetch_add(1, Ordering::SeqCst);
                let far = TcpStream::connect(("127.0.0.1", to.load(Ordering::SeqCst))).unwrap();
                for (mut from, mut into) in [
                    (near.try_clone().unwrap(), far.try_clone().unwrap()),
                    (far, near),
                ] {
                    let dead_below = dead_below.clone();
                    thread::spawn(move || {
                        let mut bytes = [0; 4096];
                        loop {
                            let got = from.read(&mut bytes).unwrap_or(0);
                            // Neither the bytes nor the end of a dead line arrive.
                            while id < dead_below.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(20));
                            }
                            if got == 0 || into.write_all(&bytes[..got]).is_err() {
                                let _ = into.shutdown(Shutdown::Both);
                                return;
                            }
                        }
                    });
                }
            }
        });
        relay
    }

    fn cut(&self) {
        self.down.store(true, Ordering::SeqCst);
        self.dead_below
            .store(self.made.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    fn mend(&self) {
        self.down.store(false, Ordering::SeqCst);
    }
}

/// A laptop's `Host box`, with a line of its own, and what its terminal showed.
struct Laptop {
    client: Client,
    relay: Relay,
    shown: std::cell::RefCell<Vec<u8>>,
}

const LOST: &str = "Connection to box lost, reconnecting. Ctrl-C ends.";

impl Laptop {
    fn open(home: &Home, daemon: &Daemon, name: &str, known: &[&Daemon]) -> Self {
        let relay = Relay::to(daemon.port);
        let dir = home.0.path();
        let known: String = known.iter().map(|d| d.known_as(relay.port)).collect();
        fs::write(dir.join(format!("{name}_known")), known).unwrap();
        fs::write(
            dir.join(name),
            format!(
                "Host box\n HostName 127.0.0.1\n Port {}\n User tester\n IdentityFile {}/client\n UserKnownHostsFile {}/{name}_known\n StrictHostKeyChecking yes\n RequestTTY yes\n RemoteCommand exec ./mux open demo --here\n IgnoreUnknown Reconnect\n Reconnect yes\n ServerAliveInterval 1\n ServerAliveCountMax 2\n ConnectTimeout 2\n",
                relay.port,
                dir.display(),
                dir.display(),
            ),
        )
        .unwrap();
        let client = home.launch(&programs().join("td-ssh"), &["-F", name, "box"]);
        Self {
            client,
            relay,
            shown: Default::default(),
        }
    }

    /// Waits for `what` past everything waited for before, for as long as said.
    fn shows_within(&self, what: &str, limit: Duration) {
        let until = Instant::now() + limit;
        let mut shown = self.shown.borrow_mut();
        loop {
            if let Some(at) = shown.windows(what.len()).position(|s| s == what.as_bytes()) {
                shown.drain(..at + what.len());
                return;
            }
            match self
                .client
                .rx
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(Output::Bytes(data)) => shown.extend_from_slice(&data),
                ending => panic!(
                    "waiting for {what:?}, got {ending:?} after {:?}",
                    String::from_utf8_lossy(&shown)
                ),
            }
        }
    }

    fn shows(&self, what: &str) {
        self.shows_within(what, WAIT * 2);
    }

    fn type_and_see(&self, word: &str) {
        self.client.send(format!("echo {word}-$value\r").as_bytes());
        self.shows(&format!("{word}-kept"));
    }
}

fn place() -> Home {
    let home = Home::new();
    symlink(EXE, home.0.join("mux")).unwrap();
    home
}

fn begun(home: &Home, daemon: &Daemon) -> Laptop {
    let laptop = Laptop::open(home, daemon, "laptop", &[daemon]);
    laptop.shows(td_mux_core::ENTER);
    laptop.client.send(b"value=kept\r");
    laptop.type_and_see("begun");
    laptop
}

/// td-sshd processes of live and dead logins, and the memory they hold alone.
fn logins(daemon: &Daemon) -> (usize, u64) {
    let field = |pid: &str, file: &str, name: &str| -> u64 {
        fs::read_to_string(Path::new("/proc").join(pid).join(file))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix(name))
            .filter_map(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .sum()
    };
    let pids: Vec<String> = fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    let mut family = vec![u64::from(daemon.child.id())];
    let mut at = 0;
    while at < family.len() {
        let parent = family[at];
        for pid in &pids {
            if field(pid, "status", "PPid:") == parent {
                family.push(pid.parse().unwrap());
            }
        }
        at += 1;
    }
    let held = family[1..]
        .iter()
        .map(|pid| field(&pid.to_string(), "smaps_rollup", "Private_Dirty:"))
        .sum();
    (family.len() - 1, held)
}

#[test]
#[ignore = "set TD_MUX_SSH_BIN to a directory with td-sshd, td-ssh and td-ssh-keygen"]
fn a_session_goes_on_over_a_line_that_goes_dead_twice() {
    let home = place();
    let daemon = Daemon::start(&home, "host");
    let mut laptop = begun(&home, &daemon);
    for (word, rows) in [("once", 30), ("again", 28)] {
        laptop.relay.cut();
        // Into the dead line, and then to nobody.
        laptop.client.send(b"echo dead-$value\r");
        laptop.shows(td_mux_core::LEAVE.rsplit("\x1b[").next().unwrap());
        laptop.shows(LOST);
        laptop.client.send(b"echo away-$value\r");
        laptop.client.pty.resize(rows, 100).unwrap();
        thread::sleep(Duration::from_secs(3));
        laptop.relay.mend();
        laptop.shows("Connected to box again.");
        laptop.shows(td_mux_core::ENTER);
        laptop.type_and_see(word);
        // As far down as the session's terminal goes.
        laptop.client.send(b"printf '\\033[99;1Hbottom'\r");
        laptop.shows(&format!("\x1b[{rows};"));
    }
    laptop.client.send(b"exit 0\r");
    assert!(laptop.client.wait().success());
    let mut rest = laptop.shown.borrow().clone();
    while let Ok(Output::Bytes(data)) = laptop.client.rx.try_recv() {
        rest.extend_from_slice(&data);
    }
    for lost in ["dead-kept", "away-kept"] {
        assert!(!String::from_utf8_lossy(&rest).contains(lost), "{lost}");
    }
    home.wait_for("");
}

#[test]
#[ignore = "set TD_MUX_SSH_BIN to a directory with td-sshd, td-ssh and td-ssh-keygen"]
fn two_terminals_do_not_take_a_session_from_each_other_for_ever() {
    let home = place();
    let daemon = Daemon::start(&home, "host");
    let laptop = begun(&home, &daemon);
    laptop.relay.cut();
    laptop.shows(LOST);
    // The desk takes it over from the dead line, and the laptop, whose line comes
    // back, once from the desk.
    let mut desk = Laptop::open(&home, &daemon, "desk", &[&daemon]);
    desk.shows(td_mux_core::ENTER);
    desk.type_and_see("desk");
    laptop.relay.mend();
    laptop.shows(td_mux_core::ENTER);
    desk.shows("td-mux: demo was opened on another terminal, so this one has left it.");
    // Not 255, which its td-ssh, or a loop around it, would connect again on.
    assert_eq!(desk.client.wait().code(), Some(0));
    laptop.type_and_see("laptop");
    home.wait_for("demo\tattached\n");
    // By hand it is taken again, and the laptop's live line ends for good too.
    let mut desk = Laptop::open(&home, &daemon, "desk", &[&daemon]);
    desk.shows(td_mux_core::ENTER);
    let mut laptop = laptop;
    laptop.shows("so this one has left it.");
    assert_eq!(laptop.client.wait().code(), Some(0));
    desk.type_and_see("desk");
    desk.client.send(b"exit 0\r");
    assert!(desk.client.wait().success());
}

#[test]
#[ignore = "set TD_MUX_SSH_BIN to a directory with td-sshd, td-ssh and td-ssh-keygen"]
fn another_machine_at_the_address_ends_the_reconnection() {
    let home = place();
    let daemon = Daemon::start(&home, "host");
    let other = Daemon::start(&home, "other");
    for (known, sentence) in [
        (vec![&daemon], "REMOTE HOST IDENTIFICATION HAS CHANGED"),
        (vec![&daemon, &other], "known_hosts holds both keys"),
    ] {
        let mut laptop = Laptop::open(&home, &daemon, "laptop", &known);
        laptop.shows(td_mux_core::ENTER);
        laptop.relay.cut();
        laptop.shows(LOST);
        laptop.relay.to.store(other.port, Ordering::SeqCst);
        laptop.relay.mend();
        laptop.shows(sentence);
        assert_eq!(laptop.client.wait().code(), Some(255));
    }
}

/// Minutes long: run by name.
#[test]
#[ignore = "takes a minute; set TD_MUX_SSH_BIN as above"]
fn twenty_lost_lines_leave_nothing_that_counts() {
    let home = place();
    let daemon = Daemon::start(&home, "host");
    let laptop = begun(&home, &daemon);
    let (one, before) = logins(&daemon);
    for turn in 0..20 {
        laptop.relay.cut();
        laptop.shows(LOST);
        laptop.relay.mend();
        laptop.shows(td_mux_core::ENTER);
        laptop.type_and_see(&format!("turn{turn}"));
    }
    home.wait_for("demo\tattached\n");
    let (all, after) = logins(&daemon);
    eprintln!("processes {one} -> {all}, private memory {before} -> {after} KiB");
    // Two for each dead login, with no shell, terminal or td-mux behind it.
    assert!(all <= one + 20 * 2, "{one} -> {all}");
    laptop.client.send(b"exit 0\r");
}

/// More than five minutes long: run by name.
#[test]
#[ignore = "takes six minutes; set TD_MUX_SSH_BIN as above"]
fn after_five_minutes_only_a_key_takes_the_session_back() {
    let home = place();
    let daemon = Daemon::start(&home, "host");
    let laptop = begun(&home, &daemon);
    laptop.relay.cut();
    laptop.shows(LOST);
    laptop.shows_within(
        "Connection to box lost. Press a key to reconnect, Ctrl-C ends.",
        Duration::from_secs(330),
    );
    laptop.relay.mend();
    let mut desk = Laptop::open(&home, &daemon, "desk", &[&daemon]);
    desk.shows(td_mux_core::ENTER);
    desk.type_and_see("desk");
    thread::sleep(Duration::from_secs(12));
    assert!(desk.client.child.try_wait().unwrap().is_none());
    desk.type_and_see("still");
    // It may be the first of `~.`, which ends this without a word to the desk.
    laptop.client.send(b"~");
    thread::sleep(Duration::from_secs(2));
    desk.type_and_see("yet");
    laptop.client.send(b"x");
    laptop.shows(td_mux_core::ENTER);
    laptop.type_and_see("back");
    assert_eq!(desk.client.wait().code(), Some(0));
    laptop.client.send(b"exit 0\r");
}
