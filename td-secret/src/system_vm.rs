// Included only beneath the ignored root guest desktop tests.
use super::*;

const INPUT_READY: &str = "/run/td-secret-system-input-ready";
/// The image runs mail as its own account (recipes system-x86-64.rs,
/// `MAIL_UID`), whose delegated cgroup holds the jailed instance.
const MAIL_ACCOUNT: &str = "tda65537";
/// The image kernel's built-in arguments (recipes/src/shared.rs,
/// `efi_default_cmdline`, whose test pins this copy).
const BUILTIN_CMDLINE: &str =
    "initrd=/EFI/BOOT/INITRD console=tty0 console=ttyS0,115200 rdinit=/init panic=-1";
const VALUE: &[u8] = b"system fixture credential";
const REPLACEMENT: &[u8] = b"acknowledged replacement credential";
const CONFIG: &str = "/home/tester/.config/td-mail/config.toml";
/// The host's request and answer words on the console (recipes
/// fixtures/secret_vm.rs, SYSTEM_SCREEN and SYSTEM_SHOWN).
const SCREEN: &str = "TD-SECRET-SCREEN";
const SHOWN: &str = "TD-SECRET-SHOWN";
/// The kexec'd kernel's PCR 11 readback, on the console (recipes
/// fixtures/secret_vm.rs, SYSTEM_PCR_VERIFIED).
const PCR_VERIFIED: &str = "TD-SECRET-SYSTEM-PCR-VERIFIED";

/// The host, which checks the display when the guest asks: the
/// compositor scans out through KMS, which nothing in the guest can read.
struct Host {
    console: File,
    tty: File,
    /// Unfinished console input: the host's lines are short.
    pending: [u8; 512],
    len: usize,
}

impl Host {
    fn open() -> Self {
        // Not a controlling terminal, and never blocking past the deadline.
        Self {
            console: OpenOptions::new().write(true).open("/dev/console").unwrap(),
            tty: OpenOptions::new()
                .read(true)
                .custom_flags(0o400 | 0o4000)
                .open("/dev/ttyS0")
                .unwrap(),
            pending: [0; 512],
            len: 0,
        }
    }

    /// Asks the host to see screen `name` and waits for its answer.
    fn screen(&mut self, name: &str) {
        // A line of its own, in one write: the host reads finished lines.
        let request = format!("\n{SCREEN} {name}\n");
        self.console.write_all(request.as_bytes()).unwrap();
        self.console.flush().unwrap();
        let answer = format!("{SHOWN} {name}");
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            match self.tty.read(&mut self.pending[self.len..]) {
                Ok(count) => self.len += count,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("read ttyS0: {error}"),
            }
            while let Some(end) = self.pending[..self.len]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                let line = self.pending[..end].trim_ascii();
                if line == answer.as_bytes() {
                    self.pending.copy_within(end + 1..self.len, 0);
                    self.len -= end + 1;
                    eprintln!("system screen shown: {name}");
                    return;
                }
                assert!(
                    !line.starts_with(SHOWN.as_bytes()),
                    "{:?} answered {name:?}",
                    String::from_utf8_lossy(line)
                );
                self.pending.copy_within(end + 1..self.len, 0);
                self.len -= end + 1;
            }
            // A line longer than the buffer is no answer.
            if self.len == self.pending.len() {
                self.len = 0;
            }
            assert!(Instant::now() < deadline, "no answer to screen {name:?}");
        }
    }
}

/// The attention menu, then `key` on it.
fn select(keyboard: &mut Keyboard, host: &mut Host, key: u8) {
    assert!(
        fs::read_dir("/sys/class/input").unwrap().any(|entry| {
            let path = entry.unwrap().path();
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("event")
                && fs::read_to_string(path.join("device/name")).ok().as_deref()
                    == Some("td desktop keyboard\n")
        }),
        "fixture keyboard disappeared"
    );
    keyboard.key(0x39); // Fresh report drains the post-close quarantine.
    keyboard.report(5, 0);
    keyboard.report(5, 0x29);
    keyboard.report(0, 0);
    host.screen("menu");
    keyboard.key(key);
}

/// `key` on the credential store's screen, which `V` opens.
fn store(keyboard: &mut Keyboard, host: &mut Host, key: u8) {
    select(keyboard, host, 0x19); // V.
    host.screen("store");
    keyboard.key(key);
}

fn close(keyboard: &mut Keyboard, host: &mut Host) {
    keyboard.close();
    host.screen("closed");
}

fn system_wait(label: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(180);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "system fixture timed out: {label}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn service(args: &[&str]) -> String {
    let output = Command::new("/bin/td-svc").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "td-svc {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn ready(names: &[&str]) {
    system_wait("stock services ready", || {
        let status = service(&["status"]);
        names.iter().all(|name| {
            status
                .lines()
                .any(|line| line.starts_with(&format!("{name} ready ")))
        })
    });
}

fn receipt_count(locked: bool) -> usize {
    let marker = if locked {
        "TD-SECRET-LOCKED app=mail name=main"
    } else {
        "TD-SECRET-READY app=mail name=main"
    };
    fs::read_to_string("/run/td-portal.log")
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == marker)
        .count()
}

fn restart_mail(locked: bool) {
    let before = receipt_count(locked);
    service(&["restart", "mail"]);
    system_wait("fresh jailed mail credential response", || {
        receipt_count(locked) > before
    });
    ready(&["mail"]);
    let output = Command::new("/bin/td-login")
        .args([
            "exec-service-as",
            MAIL_ACCOUNT,
            "--",
            "/bin/td-jail",
            "--probe-process-token",
            "mail",
            "td-mail",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "jailed mail process: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn released(expected: &[u8]) {
    // Polling Store::open before publication can steal the worker's lock.
    wait("system key publication", || {
        Path::new("/run/td-secret/1000/key").exists()
    });
    wait("released store admission", || {
        let Ok(store) = crate::owned_store(1000) else {
            return false;
        };
        assert_eq!(
            store.application_secret("mail", "main").unwrap().unwrap(),
            expected
        );
        true
    });
}

fn queue_write(recovery: bool, value: &[u8]) -> Process {
    let mut command = Command::new("/bin/td-login");
    command.args(["exec-as", "tester", "--", "/bin/td-secret", "set"]);
    if recovery {
        command.arg("--recovery");
    }
    command.arg("mail/main").stdin(Stdio::piped());
    let mut client = Process::start(command, "/run/desktop-set.log");
    // The client prints attention instructions only after root admits the slot.
    client.0.stdin.take().unwrap().write_all(value).unwrap();
    wait("system write admitted", || {
        assert!(client.exited().is_none());
        fs::read_to_string("/run/desktop-set.log")
            .unwrap()
            .contains("then W")
    });
    client
}

fn finish_write(client: &mut Process, keyboard: &mut Keyboard, host: &mut Host) {
    select(keyboard, host, 0x1a); // W.
    let mut status = None;
    wait("system write finished", || {
        status = client.exited();
        status.is_some()
    });
    assert!(status.unwrap().success());
    host.screen("stored");
}

/// `parts` on the console in one write, so no other writer joins them.
fn console_line(parts: &[&str]) {
    let mut line = [0; 128];
    let mut len = 0;
    for part in parts {
        line[len..len + part.len()].copy_from_slice(part.as_bytes());
        len += part.len();
    }
    OpenOptions::new()
        .write(true)
        .open("/dev/console")
        .unwrap()
        .write_all(&line[..len])
        .unwrap();
}

fn cut(phase: &str) -> ! {
    // This exact boundary goes straight to the host; libtest must never finish.
    // No sync/unmount after the acknowledged store write can mask its durability.
    console_line(&["TD-SECRET-SYSTEM-CUT ", phase, "\n"]);
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn checked_token(
    token: &VirtualCredential,
    expected: &'static [u8],
    requests: Arc<AtomicUsize>,
    recovery: bool,
) -> Token {
    token.checked(move |request, index| {
        use crate::fido_cbor::{self, Value};
        eprintln!(
            "system CTAP recovery={recovery} index={index} command={}",
            request[0]
        );
        assert_eq!(request[0], expected[index]);
        if request[0] != 4 {
            let value = fido_cbor::decode(&request[1..]).unwrap();
            if request[0] == 1 {
                let user = value
                    .required(&Value::Unsigned(3))
                    .unwrap()
                    .required(&Value::Text("id"))
                    .unwrap()
                    .bytes()
                    .unwrap();
                let path = format!("{COLD_STATE}/user");
                if recovery {
                    assert_eq!(fs::read(path).unwrap(), user);
                    let Value::Array(excluded) = value.required(&Value::Unsigned(5)).unwrap()
                    else {
                        panic!("missing primary exclusion");
                    };
                    assert_eq!(excluded.len(), 1);
                    assert_eq!(
                        excluded[0]
                            .required(&Value::Text("id"))
                            .unwrap()
                            .bytes()
                            .unwrap(),
                        [44; 32]
                    );
                } else {
                    fs::write(path, user).unwrap();
                }
            }
            let field = if request[0] == 1 { 1 } else { 2 };
            let hash: [u8; 32] = value
                .required(&Value::Unsigned(field))
                .unwrap()
                .bytes()
                .unwrap()
                .try_into()
                .unwrap();
            assert_ne!(hash, [0; 32]);
            let path = format!("{COLD_STATE}/challenges");
            let prior = fs::read(&path).unwrap_or_default();
            assert!(prior.len().is_multiple_of(32));
            assert!(
                !prior.as_chunks::<32>().0.contains(&hash),
                "reused token challenge"
            );
            let mut ledger = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)
                .unwrap();
            ledger.write_all(&hash).unwrap();
            // Retain freshness evidence across cuts before the token response,
            // never by flushing unrelated persistent files after a store commit.
            ledger.sync_all().unwrap();
        }
        requests.store(index + 1, Ordering::SeqCst);
    })
}

struct SystemDiagnostics;
impl Drop for SystemDiagnostics {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        eprintln!("system status: {}", service(&["status"]));
        for path in [
            "/run/td-portal.log",
            "/run/desktop-set.log",
            "/var/log/svc/td-profiler.log",
            "/var/log/svc/td-svc.log",
        ] {
            if let Ok(file) = File::open(path) {
                let mut bytes = Vec::new();
                if file.take(65_536).read_to_end(&mut bytes).is_ok() {
                    eprintln!("{path}: {}", String::from_utf8_lossy(&bytes));
                }
            }
        }
    }
}

#[test]
#[ignore = "requires the test-only full system image and retained td-vmm TPM/disk"]
fn vm_installed_system_secret_lifecycle() {
    guard("fido-system");
    let _diagnostics = SystemDiagnostics;
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap();
    // Independently encode the selector event from the booted kernel's own
    // arguments. No fixture extends PCR 11 or imports the producer codec.
    // Linux prepends the image's built-in arguments at every entry, so this
    // kexec'd kernel's line is that prefix and then the line td-boot
    // measured and handed to kexec.
    let measured_cmdline = cmdline
        .strip_suffix('\n')
        .and_then(|line| line.strip_prefix(BUILTIN_CMDLINE))
        .and_then(|line| line.strip_prefix(' '))
        .unwrap_or_else(|| panic!("command line lacks the built-in arguments: {cmdline:?}"));
    let deployments: Vec<_> = measured_cmdline
        .split_ascii_whitespace()
        .filter_map(|token| token.strip_prefix("td.deployment="))
        .collect();
    assert_eq!(deployments.len(), 1);
    assert_eq!(deployments[0].len(), 64);
    let mut event = b"td/selector-deployment/v1\0".to_vec();
    event.extend_from_slice(deployments[0].as_bytes());
    event.extend_from_slice(&(measured_cmdline.len() as u32).to_be_bytes());
    event.extend_from_slice(measured_cmdline.as_bytes());
    let mut extension = vec![0; 32];
    extension.extend_from_slice(&crate::crypto::digest(&event));
    let expected_pcr = crate::crypto::digest(&extension);
    assert_eq!(
        crate::tpm::tests::vm_boot_pcr_digest(),
        crate::crypto::digest(&expected_pcr),
        "booted arguments/deployment do not match selector PCR 11"
    );
    // Straight to the host, as a cut boot never prints its test log.
    console_line(&["\n", PCR_VERIFIED, "\n"]);
    let phases: Vec<_> = cmdline
        .split_ascii_whitespace()
        .filter_map(|token| token.strip_prefix("td.secret-system="))
        .collect();
    assert_eq!(phases.len(), 1);
    let phase = phases[0];
    assert!([
        "create",
        "recover",
        "cut-queued",
        "cut-written",
        "recover-written"
    ]
    .contains(&phase));
    let recover = phase != "create";
    let written = phase == "recover-written";
    let mounts = fs::read_to_string("/proc/mounts").unwrap();
    for (mount, kind, flags) in [
        ("/", "erofs", &["ro"][..]),
        ("/var", "btrfs", &["rw", "nosuid", "nodev"][..]),
    ] {
        assert!(
            mounts.lines().any(|line| {
                let fields: Vec<_> = line.split_ascii_whitespace().collect();
                fields.get(1) == Some(&mount)
                    && fields.get(2) == Some(&kind)
                    && flags
                        .iter()
                        .all(|flag| fields[3].split(',').any(|part| part == *flag))
            }),
            "missing mounted {mount} {kind} {flags:?}"
        );
    }
    let initial = if recover {
        let bytes = sealed_bytes();
        let baseline = fs::read(format!("{COLD_STATE}/bundle-hash")).unwrap();
        if written {
            assert_ne!(crate::crypto::digest(&bytes).as_slice(), baseline);
        } else {
            assert_eq!(crate::crypto::digest(&bytes).as_slice(), baseline);
        }
        assert_ne!(
            fs::read("/proc/sys/kernel/random/boot_id").unwrap(),
            fs::read(format!("{COLD_STATE}/boot-id")).unwrap()
        );
        for (path, saved) in [
            (CONFIG, "config"),
            ("/var/lib/td/principals.tsv", "principals"),
            ("/var/lib/td/accounts.tsv", "accounts"),
            ("/var/lib/td/machine-id", "machine-id"),
        ] {
            assert_eq!(
                fs::read(path).unwrap(),
                fs::read(format!("{COLD_STATE}/{saved}")).unwrap(),
                "firstboot changed {path}"
            );
        }
        assert!(!store::user_path(1000).join("master").exists());
        assert!(!store::user_path(1000).join("mail.main").exists());
        bytes
    } else {
        assert!(!Path::new(COLD_STATE).exists());
        assert!(store::user_path(1000).join("master").exists());
        assert!(!store::user_path(1000).join("sealed").exists());
        let store = crate::owned_store(1000).unwrap();
        assert!(store.get("mail", "main").unwrap().is_none());
        // The legacy-store oracle owns its sample; firstboot provisions none.
        store.set("mail", "main", b"replace-me\n").unwrap();
        Vec::new()
    };
    if !recover {
        let config = fs::read_to_string(CONFIG).unwrap();
        assert!(config.contains("secret = \"td-pass\""));
        // This oracle exercises the legacy token store, not the notebook.
        fs::write(
            CONFIG,
            config.replace("secret = \"td-pass\"", "secret = \"portal\""),
        )
        .unwrap();
        service(&["restart", "mail"]);
    }
    assert!(fs::read_to_string(CONFIG)
        .unwrap()
        .contains("secret = \"portal\""));
    assert!(!Path::new(CONFIG).with_file_name("password").exists());
    no_release();
    assert!(Device::discover().unwrap().is_empty());
    let mut keyboard = Keyboard::new();
    fs::write(INPUT_READY, b"ready").unwrap();
    ready(&[
        "td-firstboot",
        "rootcheck",
        "seat",
        "busd",
        "portal",
        "wayland",
        "mail",
        "news",
    ]);
    // With no login key enrolled the serial greeter logs tester in on
    // ttyS0, and that shell would read the host's answers; this fixture
    // proves nothing about the console.
    service(&["stop", "greeter"]);
    system_wait("the serial greeter stopped", || {
        service(&["status"])
            .lines()
            .any(|line| line.starts_with("greeter stopped "))
    });
    // printk reaches ttyS0 beneath the tty layer and could land inside a
    // request line; only a panic's KERN_EMERG still does.
    fs::write("/proc/sys/kernel/printk", b"1\n").unwrap();
    let levels = fs::read_to_string("/proc/sys/kernel/printk").unwrap();
    assert_eq!(levels.split_whitespace().next(), Some("1"), "{levels}");
    let mut host = Host::open();
    system_wait("initial locked mail refusal", || receipt_count(true) > 0);
    assert_eq!(receipt_count(false), 0);
    no_release();
    // Synthetic PCR extension exists only in this explicit, non-shipping fixture.
    crate::tpm::tests::vm_extend(&[9; 32]);
    let token = persistent_token(!recover, recover);
    let requests = Arc::new(AtomicUsize::new(0));
    let expected: &[u8] = if phase == "cut-written" {
        &[4, 2, 4, 2]
    } else if recover {
        &[4, 2]
    } else {
        &[4, 1, 2, 4, 2, 4, 2]
    };
    let hid = checked_token(&token, expected, Arc::clone(&requests), false);
    discover_one();
    restart_mail(true);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    if !recover {
        store(&mut keyboard, &mut host, 0x08); // E.
        wait("primary proof request", || {
            requests.load(Ordering::SeqCst) == 3
        });
        let second = persistent_token(true, true);
        assert_ne!(
            token.signer.lock().unwrap().cose,
            second.signer.lock().unwrap().cose
        );
        let second_requests = Arc::new(AtomicUsize::new(0));
        let second_hid = checked_token(&second, &[4, 1, 2], Arc::clone(&second_requests), true);
        wait("system enrollment", || {
            store::user_path(1000).join("sealed").exists()
        });
        host.screen("enrolled");
        no_release();
        assert_eq!(second_hid.finish(), (3, 0));
        wait("second token removal", || {
            Device::discover().unwrap().len() == 1
        });
        close(&mut keyboard, &mut host);
    } else {
        let hashes = match phase {
            "cut-written" => 7,
            "recover-written" => 9,
            _ => 6,
        };
        assert_eq!(
            fs::read(format!("{COLD_STATE}/challenges")).unwrap().len(),
            hashes * 32
        );
        select(&mut keyboard, &mut host, 0x1a); // A previous boot's request cannot survive.
        host.screen("no-ready");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        no_release();
        close(&mut keyboard, &mut host);
    }
    store(&mut keyboard, &mut host, if recover { 0x17 } else { 0x18 }); // T or U.
    released(if written {
        REPLACEMENT
    } else if recover {
        VALUE
    } else {
        b"replace-me\n"
    });
    host.screen("unlocked");
    restart_mail(false);
    if !recover {
        close(&mut keyboard, &mut host);
        let before = sealed_bytes();
        let mut client = queue_write(false, VALUE);
        assert_eq!(sealed_bytes(), before);
        assert_eq!(requests.load(Ordering::SeqCst), 5);
        finish_write(&mut client, &mut keyboard, &mut host);
        released(VALUE);
        restart_mail(false);
    }
    if phase.starts_with("cut-") {
        assert_eq!(
            sealed_bytes(),
            initial,
            "recovery changed the persistent bundle"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        close(&mut keyboard, &mut host);
        let mut client = queue_write(true, REPLACEMENT);
        assert_eq!(sealed_bytes(), initial);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        if phase == "cut-written" {
            finish_write(&mut client, &mut keyboard, &mut host);
            released(REPLACEMENT);
            assert_ne!(sealed_bytes(), initial);
        } else {
            assert!(client.exited().is_none());
        }
        assert_eq!(hid.finish(), (expected.len(), 0));
        cut(phase);
    }
    let bundle = sealed_bytes();
    close(&mut keyboard, &mut host);
    service(&["restart", "wayland"]);
    ready(&["wayland"]);
    no_release();
    restart_mail(true);
    assert_eq!(sealed_bytes(), bundle);
    assert_eq!(hid.finish(), if recover { (2, 0) } else { (7, 0) });
    assert!(Device::discover().unwrap().is_empty());
    if recover {
        assert_eq!(bundle, initial, "recovery changed the persistent bundle");
    } else {
        fs::write(
            format!("{COLD_STATE}/bundle-hash"),
            crate::crypto::digest(&bundle),
        )
        .unwrap();
        for (path, saved) in [
            (CONFIG, "config"),
            ("/var/lib/td/principals.tsv", "principals"),
            ("/var/lib/td/accounts.tsv", "accounts"),
            ("/var/lib/td/machine-id", "machine-id"),
            ("/proc/sys/kernel/random/boot_id", "boot-id"),
        ] {
            fs::copy(path, format!("{COLD_STATE}/{saved}")).unwrap();
        }
    }
    // The wrapper validates libtest's final summary, then asks stock td-svc
    // to stop every service and run the unchanged persistent shutdown path.
}
