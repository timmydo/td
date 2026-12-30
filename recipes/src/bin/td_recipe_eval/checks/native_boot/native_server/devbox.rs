//! `native-boot-devbox`: the server image on a volume marked a devbox's
//! (td-forge/DEVBOXES.md, "Provisioning") boots directly with `--acpi` on
//! td-vmm's public network. Its first boot takes a NoCloud seed's key, keeps
//! it, reports the host and push keys and admits the seed key over SSH
//! through the inbound forward. A second session installs a foreign-shaped
//! glibc probe in the account's `~/.local/bin` and proves the runtime the
//! coding agents' CLIs need (td-forge/DEVBOXES.md, "Coding agent CLIs");
//! td-vmm's power button then powers it off in order. A second boot
//! without the seed reports the same keys, still admits the kept key and
//! runs the probe again through that boot's glibc link.
use super::{
    super::native_console::{Endpoints, FD_PATH_BYTES},
    child, create_persistent_volume_layout, error, keypair, line, message, output,
    provision_selector, root_owned_identity, Guest, ImageInputs, Machine, RecipeCheckRunner,
    Source, TempDir, TestProbes, VolumeLayout, VolumePurpose, KEXEC, SERVER_HEALTH_STEADY_MARKER,
    SYSTEM_BOOT_SUCCESS_MARKER, TD_FIRSTBOOT_NEW_MARKER, TD_FIRSTBOOT_STABLE_MARKER,
};
use std::cell::Cell;
use std::io::{self, Read};
use std::net::{Ipv4Addr, Shutdown, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_engine::allocation::Alloc;
use td_recipe::shared::{
    TD_DEVBOX_HOST_KEY_PREFIX, TD_DEVBOX_KEPT_MARKER, TD_DEVBOX_PUSH_KEY_PREFIX,
};
use td_recipe::td_boot_protocol as protocol;

const ACCOUNT: &str = "ada";
const HOSTNAME: &str = "td-devbox";
/// The name the client's pinned `known_hosts` gives the host key.
const HOST_ALIAS: &str = "td-devbox";
/// An Ed25519 public key blob: 51 bytes, 68 base64 characters.
const BLOB_LEN: usize = 68;
/// The blob's encoded type header and the first bits of the key length.
const BLOB_PREFIX: &[u8] = b"AAAAC3NzaC1lZDI1NTE5AAAAI";
/// How long sshd has to answer after the keys are reported.
const LOGIN_DEADLINE: Duration = Duration::from_secs(180);
/// One login's bound, past td-ssh's own connect timeout.
const ATTEMPT_DEADLINE: Duration = Duration::from_secs(60);
/// A press to the machine's end: every service stopped, then power off.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(180);
/// A foreign glibc program's interpreter, where glibc distributions put it.
const FOREIGN_INTERP: &str = "/lib64/ld-linux-x86-64.so.2";
/// A run path no directory answers, in place of td-link's, so the probe
/// finds its libraries by the loader's default search, as a foreign
/// program does.
const FOREIGN_RUNPATH: &str = "/nonexistent";
/// A copy of ripgrep under a name found only in ~/.local/bin.
const PROBE: &str = "td-glibc-probe";
/// The upload's shell: the probe arrives on standard input.
const INSTALL: &str = "set -e; bin=\"$HOME/.local/bin\"; mkdir -p \"$bin\"; \
     cat > \"$bin/td-glibc-probe.part\"; chmod 0755 \"$bin/td-glibc-probe.part\"; \
     mv \"$bin/td-glibc-probe.part\" \"$bin/td-glibc-probe\"; ";
/// What the CLIs' installers and the CLIs themselves need of the account's
/// environment: the probe runs by its own path and by name from a login
/// shell's `PATH`, `bash` names td-sh with its `BASH_REMATCH`, the tools the
/// installers call are on `PATH`, the trust store is there and `/tmp` takes
/// a file. Each step prints its line or ends the session.
const RUNTIME: &str = "set -e; \
     if [ -e /bin/td-glibc-probe ]; then echo TD-DEVBOX-PROBE-SHADOWED; exit 1; fi; \
     echo TD-DEVBOX-GLIBC-DIRECT | \"$HOME/.local/bin/td-glibc-probe\" --color never -Fx TD-DEVBOX-GLIBC-DIRECT -; \
     sh -l -c 'echo TD-DEVBOX-GLIBC-LOGIN | td-glibc-probe --color never -Fx TD-DEVBOX-GLIBC-LOGIN -'; \
     bash -c '[[ devbox =~ ^dev(box)$ ]] && echo TD-DEVBOX-BASH-${BASH_REMATCH[1]}'; \
     for tool in bash sh curl tar mktemp uname sha256sum sha512sum grep sed awk cut tr \
     head chmod mkdir mv cp rm ln readlink id; do \
     command -v \"$tool\" >/dev/null || { echo \"TD-DEVBOX-MISSING $tool\"; exit 1; }; done; \
     [ -s /etc/ssl/certs/ca-certificates.crt ]; \
     scratch=$(mktemp); rm \"$scratch\"; echo TD-DEVBOX-RUNTIME-OK; \
     if [ -e /dev/kvm ]; then \
     stat -c 'TD-DEVBOX-KVM %F %t:%T %u:%g %a' /dev/kvm; \
     (: <> /dev/kvm) && echo TD-DEVBOX-KVM-OPENED; \
     elif grep -Eq '^flags.* (vmx|svm)( |$)' /proc/cpuinfo; then echo TD-DEVBOX-KVM-MISSING; \
     else echo TD-DEVBOX-KVM-ABSENT; fi";
/// The lines [`RUNTIME`] prints, in order.
const RUNTIME_LINES: &[&str] = &[
    "TD-DEVBOX-GLIBC-DIRECT",
    "TD-DEVBOX-GLIBC-LOGIN",
    "TD-DEVBOX-BASH-box",
    "TD-DEVBOX-RUNTIME-OK",
];
/// What [`RUNTIME`] prints of a KVM node the primary account was granted:
/// character device 10:232 in hexadecimal, root's and the account's group's,
/// mode 0660, and that the account opened it for reading and writing.
const KVM_GRANTED: &[&str] = &[
    "TD-DEVBOX-KVM character special file a:e8 0:1000 660",
    "TD-DEVBOX-KVM-OPENED",
];
/// What it prints instead where the host gives its guests no virtualization
/// extension, and so the guest's kernel makes no node.
const KVM_ABSENT: &str = "TD-DEVBOX-KVM-ABSENT";
/// What the sessions about the check worker and the reviewer
/// (td-forge/DEVBOXES.md, "Check worker and reviewer") share: a bounded wait
/// for a command to succeed, and what td-svc says of one of the two units.
const WORKERS: &str = "set -e; d=\"$HOME/worker\"; \
     await() { n=0; until \"$@\"; do n=$((n+1)); if [ $n -ge 40 ]; then \
     td-svc status; tail -n 4 /var/log/svc/forge-*.log; exit 1; fi; sleep 1; done; }; \
     is() { td-svc status forge-$1 | grep -q \"^forge-$1 $2 failures=0\\$\"; }; ";
/// Neither is set up: both units end without a process or a failure.
const IDLE: &str = "await is worker 'skipped pid=-'; await is reviewer 'skipped pid=-'; \
     echo TD-DEVBOX-WORKERS-IDLE; ";
/// Sets both up as an operator does later. The worker's transport is a
/// script that says what a child of the unit has and offers no job; the
/// reviewer's forge is the guest's own sshd, which refuses it, and its CLI
/// is the probe, which only `~/.local/bin` holds.
const SET_UP: &str = "mkdir -p \"$d/tools/bin\" \"$d/sources\"; \
     mkdir -m 700 \"$d/scratch\" \"$d/reports\"; \
     ln -s /bin/sh \"$d/tools/bin/cargo\"; ln -s /bin/sh \"$d/tools/bin/rustc\"; \
     git init -q --bare \"$d/main.git\"; git -C \"$d/main.git\" remote add origin /none; \
     printf '%s\\n' 'PATH=/bin; cd \"${0%/*}\"' \
     '{ id; umask; cat /proc/self/limits; if [ -e /dev/kvm ]; then : <> /dev/kvm; echo kvm; fi; } \
     > \"$1.part\"; mv \"$1.part\" \"$1.has\"' \
     'cat /proc/self/cgroup /proc/sys/kernel/random/boot_id > \"$1.at\"' \
     > \"$d/connect\"; \
     td-forge worker enable 1 $(printf '%064d' 1) /bin/sh \"$d/main.git/objects\" \"$d/sources\" \
     \"$d/tools\" \"$d/scratch\" \"$d/reports\" --connect /bin/sh \"$d/connect\" unit; \
     mkdir -p \"$HOME/.config\"; mkdir -m 700 \"$HOME/.config/td-reviewer\"; \
     printf '%s\\n' 'forge none@127.0.0.1' 'project td.git' \"key $HOME/.ssh/id_ed25519\" \
     'builder /bin/sh' 'command td-glibc-probe {prompt}' 'model none' 'effort high' \
     > \"$HOME/.config/td-reviewer/reviewer.conf\"; td-svc activate forge-reviewer; ";
/// Both serve in this boot, and what the unit's child has is what a login
/// has: identity, groups, umask, limits and `/dev/kvm`. The log outlives a
/// reboot, so the reviewer must have added its line since the last session.
const SERVED: &str = "at() { [ \"$(cat \"$d/unit.at\")\" = \
     \"0::/td-user-1000/session\n$(cat /proc/sys/kernel/random/boot_id)\" ]; }; \
     await at; sh \"$d/connect\" login; \
     if [ \"$(cat \"$d/unit.has\")\" != \"$(cat \"$d/login.has\")\" ]; then \
     cat \"$d/unit.has\" \"$d/login.has\"; exit 1; fi; \
     await is worker 'ready pid=[0-9]*'; await is reviewer 'ready pid=[0-9]*'; \
     asked() { [ $(grep -c 'the forge did not answer' /var/log/svc/forge-reviewer.log) \
     -gt $(cat \"$d/asked\") ]; }; \
     [ -e \"$d/asked\" ] || echo 0 > \"$d/asked\"; await asked; \
     grep -c 'the forge did not answer' /var/log/svc/forge-reviewer.log > \"$d/asked\"; \
     is reviewer 'ready pid=[0-9]*'; echo TD-DEVBOX-WORKERS-SERVE; ";
/// The operator's two ways to stop them end both units cleanly.
const STOPPED: &str = "td-forge worker disable; cd \"$HOME/.config/td-reviewer\"; \
     mv reviewer.conf reviewer.off; \
     await is worker 'skipped pid=-'; await is reviewer 'skipped pid=-'; \
     echo TD-DEVBOX-WORKERS-STOPPED";
/// What a runtime session may print: a login shell's greeting and the lines.
const RUNTIME_OUTPUT: usize = 8192;
/// What the guest prints once the button is pressed, in order of need.
const PRESSED: &[&str] = &[
    "td-svc power-button: pressed; requesting poweroff",
    "poweroff: stopping every service",
];

/// Whether a runtime session's output shows the KVM node granted, or a guest
/// that can have none; nothing when it shows neither.
fn kvm_granted(said: &[u8]) -> Option<bool> {
    let printed = |wanted: &str| said.split(|b| *b == b'\n').any(|l| l == wanted.as_bytes());
    if KVM_GRANTED.iter().all(|line| printed(line)) {
        Some(true)
    } else {
        printed(KVM_ABSENT).then_some(false)
    }
}

/// The two keys a devbox reports, each the blob of an `ssh-ed25519` key.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Keys {
    host: Option<[u8; BLOB_LEN]>,
    push: Option<[u8; BLOB_LEN]>,
}

impl Keys {
    /// Records `record` when it reports a devbox key, and says whether it did.
    pub(super) fn accept(&mut self, admission: &Alloc, record: &[u8]) -> Result<bool, String> {
        let (prefix, slot) = if record.starts_with(TD_DEVBOX_HOST_KEY_PREFIX.as_bytes()) {
            (TD_DEVBOX_HOST_KEY_PREFIX, &mut self.host)
        } else if record.starts_with(TD_DEVBOX_PUSH_KEY_PREFIX.as_bytes()) {
            (TD_DEVBOX_PUSH_KEY_PREFIX, &mut self.push)
        } else {
            return Ok(false);
        };
        let blob = record
            .get(prefix.len()..)
            .and_then(|rest| rest.strip_prefix(b"ssh-ed25519 "))
            .and_then(|rest| {
                let (blob, tail) = rest.split_at_checked(BLOB_LEN)?;
                (blob.starts_with(BLOB_PREFIX)
                    && blob
                        .iter()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
                    && (tail.is_empty() || super::super::is_kernel_record(tail)))
                .then_some(blob)
            })
            .and_then(|blob| <[u8; BLOB_LEN]>::try_from(blob).ok())
            .ok_or_else(|| error(admission, "invalid devbox key record", prefix.trim_end()))?;
        if slot.is_some() {
            return Err(error(
                admission,
                "duplicate devbox key record",
                prefix.trim_end(),
            ));
        }
        *slot = Some(blob);
        Ok(true)
    }

    pub(super) fn complete(&self) -> bool {
        self.both().is_some()
    }

    fn both(&self) -> Option<([u8; BLOB_LEN], [u8; BLOB_LEN])> {
        self.host.zip(self.push)
    }
}

/// A devbox boot's network and controls: td-vmm's forward and control
/// sockets, the login to make through the forward, and whether the boot
/// ends with the power button rather than a power cut.
pub(super) struct Forward<'a> {
    /// The held directory td-vmm binds `socket_name` and `control_name`
    /// in; `socket` and `control` reach them through its descriptor.
    pub(super) endpoints: &'a Endpoints,
    pub(super) socket_name: &'a str,
    pub(super) control_name: &'a str,
    pub(super) socket: &'a Path,
    pub(super) control: &'a Path,
    pub(super) client: &'a Path,
    pub(super) identity: &'a Path,
    pub(super) home: &'a Path,
    pub(super) press: bool,
    /// What the session after the login proves of the runtime.
    pub(super) runtime: Runtime<'a>,
    /// The keys this boot reported, for the next to compare.
    pub(super) reported: Cell<Keys>,
}

/// What a devbox session proves of the runtime its coding agents' CLIs
/// need (td-forge/DEVBOXES.md, "Coding agent CLIs"), with nothing fetched.
#[derive(Clone, Copy)]
pub(super) enum Runtime<'a> {
    /// Installs this foreign-shaped glibc probe in the account's
    /// `~/.local/bin`, then runs it.
    Install(&'a Path),
    /// Runs the probe an earlier boot installed: `/run` starts empty on
    /// every boot, so its glibc link must be made again.
    Run,
}

impl Forward<'_> {
    /// td-vmm's arguments for this machine.
    pub(super) fn arguments(&self, admission: &Alloc, command: &mut Command) -> Result<(), String> {
        self.endpoints.grant(admission, command)?;
        command
            .args([
                "--acpi",
                "--net",
                "public",
                "--forward-ssh",
                self.socket_name,
            ])
            .args(["--control", self.control_name]);
        Ok(())
    }

    /// After the boot's records: logs in through the forward with the
    /// reported host key pinned, then presses the button and waits for the
    /// orderly end, or cuts power.
    pub(super) fn finish(
        &self,
        admission: &Alloc,
        serial: &UnixStream,
        guest: &mut Guest,
        keys: Keys,
    ) -> Result<(), String> {
        let (host, push) = keys
            .both()
            .ok_or_else(|| message(admission, "devbox did not report both keys"))?;
        if host == push {
            return Err(message(
                admission,
                "devbox reported its host key as its push key",
            ));
        }
        self.reported.set(keys);
        let known = child(admission, self.home, "known_hosts")?;
        let host = std::str::from_utf8(&host).map_err(|_| String::new())?;
        std::fs::write(
            &known,
            line(admission, format_args!("{HOST_ALIAS} ssh-ed25519 {host}\n"))?,
        )
        .map_err(|e| error(admission, "write devbox known_hosts", e))?;
        serial
            .set_read_timeout(None)
            .map_err(|e| error(admission, "devbox console timeout", e))?;
        std::thread::scope(|scope| {
            let mut reader = serial;
            let drain = std::thread::Builder::new()
                .spawn_scoped(scope, move || scan(&mut reader))
                .map_err(|e| error(admission, "start devbox console drain", e))?;
            let login = self
                .login(admission, &known)
                .and_then(|()| self.prove_runtime(admission, &known))
                .and_then(|()| self.prove_workers(admission, &known));
            let ended = match (&login, self.press) {
                (Ok(()), true) => self.press_button(admission, guest),
                _ => guest.stop().map_err(|e| error(admission, "cut power", e)),
            };
            // The machine's end closes the console; release the reader only if
            // ending it failed, so the last lines are not discarded.
            if ended.is_err() {
                let _ = serial.shutdown(Shutdown::Read);
            }
            let seen = std::thread::ScopedJoinHandle::join(drain)
                .map_err(|_| message(admission, "devbox console drain panicked"))?;
            login?;
            ended?;
            if self.press {
                if let Some(missing) = PRESSED
                    .iter()
                    .zip(seen)
                    .find_map(|(s, seen)| (!seen).then_some(s))
                {
                    return Err(error(
                        admission,
                        "devbox did not report on the press",
                        missing,
                    ));
                }
            }
            Ok(())
        })
    }

    /// Logs in as the account with the seed key, retrying until sshd
    /// answers; the session must name the account.
    fn login(&self, admission: &Alloc, known: &Path) -> Result<(), String> {
        let start = Instant::now();
        let mut out = [0; 256];
        loop {
            let refused = match self.attempt(admission, known, "id -un", None, &mut out)? {
                Attempt::Ended(length) => {
                    let said = out.get(..length).unwrap_or_default();
                    if said.strip_suffix(b"\n").unwrap_or(said) == ACCOUNT.as_bytes() {
                        return Ok(());
                    }
                    message(admission, "the session did not name the account")
                }
                Attempt::Refused(why) => why,
            };
            if start.elapsed() >= LOGIN_DEADLINE {
                return Err(error(admission, "devbox SSH through the forward", refused));
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    /// One session as the logged-in account that proves the runtime the
    /// coding agents' CLIs need, installing the probe first when this boot
    /// carries it.
    fn prove_runtime(&self, admission: &Alloc, known: &Path) -> Result<(), String> {
        let (command, input) = match self.runtime {
            Runtime::Install(probe) => (
                line(admission, format_args!("{INSTALL}{RUNTIME}"))?,
                Some(probe),
            ),
            Runtime::Run => (message(admission, RUNTIME), None),
        };
        let mut out = [0; RUNTIME_OUTPUT];
        let length = match self.attempt(admission, known, &command, input, &mut out)? {
            Attempt::Ended(length) => length,
            Attempt::Refused(why) => {
                return Err(error(admission, "devbox runtime session", why));
            }
        };
        let said = out.get(..length).unwrap_or_default();
        let mut lines = said.split(|b| *b == b'\n');
        for expected in RUNTIME_LINES {
            if !lines.any(|said| said == expected.as_bytes()) {
                return Err(error(
                    admission,
                    "devbox runtime session did not print",
                    expected,
                ));
            }
        }
        match kvm_granted(said) {
            Some(true) => eprintln!("native-boot-devbox: the account opened /dev/kvm"),
            Some(false) => eprintln!(
                "native-boot-devbox: no nested virtualization here: the /dev/kvm grant is unproven"
            ),
            None => {
                return Err(error(
                    admission,
                    "devbox did not grant its account /dev/kvm; the session printed",
                    said.escape_ascii(),
                ))
            }
        }
        Ok(())
    }

    /// Where the first boot finds neither the check worker nor the reviewer
    /// set up, sets both up and sees them start; the next finds both
    /// started by the boot alone, and stops them.
    fn prove_workers(&self, admission: &Alloc, known: &Path) -> Result<(), String> {
        let sessions = match self.runtime {
            Runtime::Install(_) => [
                (IDLE, "", "TD-DEVBOX-WORKERS-IDLE"),
                (SET_UP, SERVED, "TD-DEVBOX-WORKERS-SERVE"),
            ],
            Runtime::Run => [
                ("", SERVED, "TD-DEVBOX-WORKERS-SERVE"),
                (STOPPED, "", "TD-DEVBOX-WORKERS-STOPPED"),
            ],
        };
        for (first, then, expected) in sessions {
            let command = line(admission, format_args!("{WORKERS}{first}{then}"))?;
            let mut out = [0; RUNTIME_OUTPUT];
            let length = match self.attempt(admission, known, &command, None, &mut out)? {
                Attempt::Ended(length) => length,
                Attempt::Refused(why) => {
                    return Err(error(admission, "devbox worker session", why));
                }
            };
            let said = out.get(..length).unwrap_or_default();
            if !said
                .split(|b| *b == b'\n')
                .any(|l| l == expected.as_bytes())
            {
                return Err(error(
                    admission,
                    "devbox worker session did not print",
                    expected,
                ));
            }
        }
        Ok(())
    }

    /// Runs `command` as the account over one td-ssh session through the
    /// forward, with `input` as its standard input, keeping what fits of its
    /// output in `out`.
    fn attempt(
        &self,
        admission: &Alloc,
        known: &Path,
        command: &str,
        input: Option<&Path>,
        out: &mut [u8],
    ) -> Result<Attempt, String> {
        let stdin = match input {
            Some(path) => Stdio::from(
                std::fs::File::open(path).map_err(|e| error(admission, "open devbox probe", e))?,
            ),
            None => Stdio::null(),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| error(admission, "bind forward relay", e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| error(admission, "forward relay", e))?;
        let port = listener
            .local_addr()
            .map_err(|e| error(admission, "forward relay", e))?
            .port();
        let mut ssh = Command::new(self.client)
            .env_clear()
            .env("HOME", self.home)
            .args([
                "-F",
                "none",
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
            ])
            .arg("-i")
            .arg(self.identity)
            .arg("-o")
            .arg(line(
                admission,
                format_args!("UserKnownHostsFile={}", known.display()),
            )?)
            .args([
                "-o",
                "GlobalKnownHostsFile=none",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
            ])
            .arg(line(admission, format_args!("HostKeyAlias={HOST_ALIAS}"))?)
            .args(["-o", "ConnectTimeout=30", "-p"])
            .arg(line(admission, format_args!("{port}"))?)
            .args(["-l", ACCOUNT, "127.0.0.1", command])
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| error(admission, "start td-ssh", e))?;
        let done = AtomicBool::new(false);
        let mut err = [0; 1024];
        let mut stdout = ssh.stdout.take();
        let mut stderr = ssh.stderr.take();
        let buffer = &mut *out;
        let joined = std::thread::scope(|scope| {
            let spawn = |what: &str, e: io::Error| error(admission, what, e);
            let spawned = std::thread::Builder::new()
                .spawn_scoped(scope, || relay(&listener, self.socket, &done))
                .map_err(|e| spawn("start forward relay", e))
                .and_then(|relay| {
                    let reader = std::thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            if let Some(stderr) = stderr.as_mut() {
                                read_bounded(stderr, &mut err);
                            }
                            err
                        })
                        .map_err(|e| spawn("read td-ssh diagnostics", e))?;
                    let output = std::thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            stdout
                                .as_mut()
                                .map_or(0, |stdout| read_bounded(stdout, buffer))
                        })
                        .map_err(|e| spawn("read td-ssh output", e))?;
                    Ok((relay, reader, output))
                });
            // Whatever failed, td-ssh is ended and the relay released before
            // the scope joins its threads.
            let start = Instant::now();
            let status = loop {
                if spawned.is_err() {
                    break Ok(None);
                }
                match ssh.try_wait() {
                    Ok(Some(status)) => break Ok(Some(status)),
                    Ok(None) if start.elapsed() < ATTEMPT_DEADLINE => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Ok(None) => break Ok(None),
                    Err(e) => break Err(error(admission, "wait for td-ssh", e)),
                }
            };
            if !matches!(status, Ok(Some(_))) {
                let _ = ssh.kill();
                let _ = ssh.wait();
            }
            done.store(true, Ordering::SeqCst);
            let (relay, reader, output) = spawned?;
            let relayed = std::thread::ScopedJoinHandle::join(relay)
                .map_err(|_| message(admission, "forward relay panicked"))?;
            let err = std::thread::ScopedJoinHandle::join(reader)
                .map_err(|_| message(admission, "td-ssh reader panicked"))?;
            let length = std::thread::ScopedJoinHandle::join(output)
                .map_err(|_| message(admission, "td-ssh reader panicked"))?;
            Ok::<_, String>((status?, length, relayed, err))
        });
        let (status, length, relayed, err) = joined?;
        let Some(status) = status else {
            return Ok(Attempt::Refused(message(
                admission,
                "td-ssh did not finish",
            )));
        };
        if status.success() {
            return Ok(Attempt::Ended(length));
        }
        let diagnostic = err.split(|b| *b == 0).next().unwrap_or_default();
        let diagnostic = std::str::from_utf8(diagnostic).unwrap_or("non-UTF-8 diagnostics");
        let said = out.get(..length).unwrap_or_default();
        let said = std::str::from_utf8(said).unwrap_or("non-UTF-8 output");
        Ok(Attempt::Refused(line(
            admission,
            format_args!(
                "{status}{}: {} {}",
                relayed.err().map_or("", |_| " (relay failed)"),
                diagnostic.trim_end(),
                said.trim_end()
            ),
        )?))
    }

    /// Presses td-vmm's ACPI power button and waits for the guest to end
    /// the machine itself.
    fn press_button(&self, admission: &Alloc, guest: &mut Guest) -> Result<(), String> {
        UnixDatagram::unbound()
            .and_then(|socket| socket.send_to(b"button", self.control))
            .map_err(|e| error(admission, "press the devbox power button", e))?;
        let start = Instant::now();
        loop {
            match guest.0.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => return Err(error(admission, "devbox ended", status)),
                Ok(None) if start.elapsed() < SHUTDOWN_DEADLINE => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) => {
                    let _ = guest.stop();
                    return Err(message(
                        admission,
                        "devbox did not power off on its power button",
                    ));
                }
                Err(e) => return Err(error(admission, "wait for devbox", e)),
            }
        }
    }
}

/// How a td-ssh session through the forward ended.
enum Attempt {
    /// It succeeded, printing this many bytes into the caller's buffer.
    Ended(usize),
    Refused(String),
}

/// Reads what fits of `from` into `into`, discarding the rest, and says how
/// much it kept.
fn read_bounded(from: &mut impl Read, into: &mut [u8]) -> usize {
    let mut kept = 0;
    let mut spill = [0; 512];
    loop {
        let target = match into.get_mut(kept..) {
            Some(rest) if !rest.is_empty() => rest,
            _ => &mut spill[..],
        };
        match from.read(target) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Ok(0) | Err(_) => return kept,
            Ok(count) if kept < into.len() => kept += count,
            Ok(_) => {}
        }
    }
}

/// Carries one TCP client of `listener` to td-vmm's forward socket, until
/// either side ends, or nothing once `done` says the client has gone.
fn relay(listener: &TcpListener, socket: &Path, done: &AtomicBool) -> io::Result<()> {
    let tcp = loop {
        match listener.accept() {
            Ok((tcp, _)) => break tcp,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if done.load(Ordering::SeqCst) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    };
    tcp.set_nonblocking(false)?;
    let unix = UnixStream::connect(socket)?;
    tcp.set_read_timeout(Some(ATTEMPT_DEADLINE))?;
    unix.set_read_timeout(Some(ATTEMPT_DEADLINE))?;
    std::thread::scope(|scope| {
        let up = std::thread::Builder::new().spawn_scoped(scope, || {
            let copied = io::copy(&mut &tcp, &mut &unix);
            // An SSH client half-closes only as it goes, so its end releases
            // the reply direction too.
            let _ = unix.shutdown(Shutdown::Both);
            copied
        })?;
        let down = io::copy(&mut &unix, &mut &tcp);
        let _ = tcp.shutdown(Shutdown::Both);
        let up = std::thread::ScopedJoinHandle::join(up)
            .unwrap_or_else(|_| Err(io::Error::other("relay panicked")));
        down.and(up).map(drop)
    })
}

/// Drains the console to its end, saying which of [`PRESSED`] it carried.
fn scan(reader: &mut impl Read) -> [bool; 2] {
    let mut seen = [false; 2];
    let longest = PRESSED.iter().map(|s| s.len()).max().unwrap_or(0);
    let mut window = [0; 4096 + 64];
    let mut carried = 0;
    loop {
        let Some(free) = window.get_mut(carried..) else {
            return seen;
        };
        let count = match reader.read(free) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => return seen,
            Ok(count) => count,
        };
        let total = carried + count;
        let filled = window.get(..total).unwrap_or_default();
        for (needle, seen) in PRESSED.iter().zip(seen.iter_mut()) {
            *seen |= filled
                .windows(needle.len())
                .any(|window| window == needle.as_bytes());
        }
        carried = total.min(longest.saturating_sub(1));
        window.copy_within(total - carried..total, 0);
    }
}

/// A copy of a glibc program in the shape of a foreign one: its interpreter
/// is [`FOREIGN_INTERP`] and its run path names nothing, so it runs only
/// where a glibc layout answers both, as a provider's prebuilt CLI does.
pub(in super::super) fn foreign_program(
    admission: &Alloc,
    from: &Path,
    to: &Path,
) -> Result<(), String> {
    std::fs::copy(from, to).map_err(|e| error(admission, "copy the foreign program", e))?;
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| error(admission, "make the foreign program writable", e))?;
    td_engine::elf_edit::set_interp(to, FOREIGN_INTERP)?;
    td_engine::elf_edit::set_rpath(to, FOREIGN_RUNPATH)?;
    let interp = td_engine::elf::read_interp(to)?;
    let runpath = td_engine::elf::read_rpath(to)?;
    let needed = td_engine::elf::read_needed(to)?;
    // Versioned library names, as a foreign build has (ripgrep names no path).
    let soname = |name: &String| td_engine::flathub_app::versioned_shared_object(name);
    if interp.as_deref() != Some(FOREIGN_INTERP)
        || runpath.as_deref() != Some(FOREIGN_RUNPATH)
        || !needed.iter().any(|name| name == "libc.so.6")
        || !needed.iter().all(soname)
    {
        return Err(message(admission, "a program has no foreign glibc shape"));
    }
    Ok(())
}

/// The image's own ripgrep in that shape.
fn foreign_probe(runner: &RecipeCheckRunner, root: &Path) -> Result<std::path::PathBuf, String> {
    let admission = runner.admission;
    let ripgrep = output(runner, "ripgrep")?;
    let probe = child(admission, root, PROBE)?;
    foreign_program(admission, &child(admission, &ripgrep, "bin/rg")?, &probe)?;
    Ok(probe)
}

/// The oracle: see the module's documentation.
pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let admission = runner.admission;
    let inputs = ImageInputs::build(runner)?;
    let scratch = TempDir::new_in(runner.scratch_dir(), "native-devbox")
        .map_err(|e| error(admission, "create devbox fixture", e))?;
    let root = scratch.path();
    let identity = root_owned_identity(runner)?;
    let selector = provision_selector(admission, &inputs.selector, root, &identity)?;
    let ssh = output(runner, "td-ssh")?;
    let keygen = child(admission, &ssh, "bin/td-ssh-keygen")?;
    let client = child(admission, &ssh, "bin/td-ssh")?;
    let probe = foreign_probe(runner, root)?;
    // The volume's builder provisions one key; the operator's arrives in
    // the seed, and only it logs in.
    let baked = keypair(admission, &keygen, &child(admission, root, "baked")?)?;
    let seed_identity = child(admission, root, "operator")?;
    let seed_key = keypair(admission, &keygen, &seed_identity)?;
    let mut account = crate::checks::provisioned_account::ProvisionedAccount::new(
        super::super::server::STEM,
        ACCOUNT,
        baked.trim_end(),
    )?;
    account.enroll_devbox()?;
    let volume = child(admission, root, "devbox.btrfs")?;
    let fixture = create_persistent_volume_layout(
        &inputs.deployment,
        &inputs.mkfs,
        &inputs.btrfs,
        &volume,
        VolumeLayout::Basic,
        false,
        &identity,
        TestProbes::NONE,
        VolumePurpose::Fixture,
        None,
        Some(&account),
        None,
    )?;
    let seed = child(admission, root, "seed.iso")?;
    super::super::server::write_seed(
        admission,
        &seed,
        line(
            admission,
            format_args!("instance-id: td-devbox\nlocal-hostname: {HOSTNAME}\n"),
        )?
        .as_bytes(),
        line(
            admission,
            format_args!(
                "#cloud-config\nusers:\n  - name: {ACCOUNT}\n    ssh_authorized_keys:\n      - {}\n",
                seed_key.trim_end()
            ),
        )?
        .as_bytes(),
    )?;
    let selected = line(
        admission,
        format_args!(
            "{} {}",
            protocol::SELECTED_CURRENT_MARKER,
            fixture.initial_id
        ),
    )?;
    let kept = line(admission, format_args!("{TD_DEVBOX_KEPT_MARKER} keys=1"))?;
    let applied = line(
        admission,
        format_args!("TD-METADATA-APPLIED nocloud /dev/vdb hostname={HOSTNAME} keys=1"),
    )?;
    let ready = line(admission, format_args!("TD-HOSTNAME-READY {HOSTNAME}"))?;
    let seeded = [
        kept.as_str(),
        applied.as_str(),
        ready.as_str(),
        "TD-CLOUD-METADATA-SKIPPED nocloud",
    ];
    // td-vmm's endpoints live under a held directory, so their names fit a
    // Unix socket address however deep the scratch tree is.
    let endpoints = Endpoints::new(admission, "td-devbox")?;
    let mut directory = [0; FD_PATH_BYTES];
    let sockets = endpoints.sockets(&mut directory)?;
    let home = TempDir::new_in(root, "client")
        .map_err(|e| error(admission, "create devbox client home", e))?;
    let boot = |name: &str,
                seed: Option<&Path>,
                metadata: Option<&[&str]>,
                markers: &[&str],
                press: bool,
                runtime: Runtime| {
        let socket_name = line(admission, format_args!("{name}.ssh"))?;
        let control_name = line(admission, format_args!("{name}.ctl"))?;
        let socket = child(admission, sockets, &socket_name)?;
        let control = child(admission, sockets, &control_name)?;
        let forward = Forward {
            endpoints: &endpoints,
            socket_name: &socket_name,
            control_name: &control_name,
            socket: &socket,
            control: &control,
            client: &client,
            identity: &seed_identity,
            home: home.path(),
            press,
            runtime,
            reported: Cell::new(Keys::default()),
        };
        Machine {
            runner,
            vmm,
            source: Source::Linux {
                kernel: &inputs.kernel,
                selector: &selector,
                btrfs: Some(&inputs.btrfs),
            },
            volume: &volume,
            seed,
            data: None,
            metadata,
            peer: None,
            devbox: Some(&forward),
        }
        .boot("", markers, super::End::Cut)?;
        for path in [&socket, &control] {
            let _ = std::fs::remove_file(path);
        }
        Ok::<_, String>(forward.reported.get())
    };
    let first = boot(
        "first",
        Some(&seed),
        Some(&seeded),
        &[
            &selected,
            KEXEC,
            &kept,
            TD_FIRSTBOOT_NEW_MARKER,
            SYSTEM_BOOT_SUCCESS_MARKER,
            SERVER_HEALTH_STEADY_MARKER,
        ],
        true,
        Runtime::Install(&probe),
    )?;
    let second = boot(
        "second",
        None,
        None,
        &[
            &selected,
            KEXEC,
            TD_FIRSTBOOT_STABLE_MARKER,
            SYSTEM_BOOT_SUCCESS_MARKER,
            SERVER_HEALTH_STEADY_MARKER,
        ],
        false,
        Runtime::Run,
    )?;
    if first != second {
        return Err(message(admission, "devbox keys changed across boots"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g";

    #[test]
    fn a_kvm_node_is_granted_absent_or_a_failure() {
        let granted = KVM_GRANTED.join("\n");
        assert_eq!(kvm_granted(granted.as_bytes()), Some(true));
        assert_eq!(
            kvm_granted(format!("x\n{KVM_ABSENT}\n").as_bytes()),
            Some(false)
        );
        for refused in [
            "",
            KVM_GRANTED[0],
            KVM_GRANTED[1],
            "TD-DEVBOX-KVM-MISSING",
            "TD-DEVBOX-KVM character special file a:e8 0:0 600",
        ] {
            assert_eq!(kvm_granted(refused.as_bytes()), None, "{refused}");
        }
    }

    #[test]
    fn a_devbox_key_record_is_one_ed25519_blob_reported_once() {
        let admission = Alloc::UNLIMITED;
        let mut keys = Keys::default();
        let host = format!("{TD_DEVBOX_HOST_KEY_PREFIX}ssh-ed25519 {BLOB}");
        assert_eq!(keys.accept(&admission, host.as_bytes()), Ok(true));
        assert!(keys.accept(&admission, host.as_bytes()).is_err());
        assert_eq!(keys.accept(&admission, b"TD-OTHER ssh-ed25519"), Ok(false));
        let push =
            format!("{TD_DEVBOX_PUSH_KEY_PREFIX}ssh-ed25519 {BLOB}random: crng init done, x");
        assert_eq!(keys.accept(&admission, push.as_bytes()), Ok(true));
        assert!(keys.both().is_some());
        for bad in [
            format!("{TD_DEVBOX_PUSH_KEY_PREFIX}ssh-rsa {BLOB}"),
            format!("{TD_DEVBOX_PUSH_KEY_PREFIX}ssh-ed25519 {}", &BLOB[1..]),
            format!("{TD_DEVBOX_PUSH_KEY_PREFIX}ssh-ed25519 {BLOB} comment"),
            format!(
                "{TD_DEVBOX_PUSH_KEY_PREFIX}ssh-ed25519 {}",
                BLOB.replace('A', "-")
            ),
        ] {
            assert!(
                Keys::default().accept(&admission, bad.as_bytes()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_console_scan_finds_each_line_across_reads() {
        struct Chunks<'a>(Vec<&'a [u8]>);
        impl Read for Chunks<'_> {
            fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    return Ok(0);
                }
                let chunk = self.0.remove(0);
                let count = chunk.len().min(into.len());
                into[..count].copy_from_slice(&chunk[..count]);
                Ok(count)
            }
        }
        let text = format!("boot\n{}\nnoise\ntd-svc: {}\n", PRESSED[0], PRESSED[1]);
        let bytes = text.as_bytes();
        let pieces: Vec<&[u8]> = bytes.chunks(7).collect();
        assert_eq!(scan(&mut Chunks(pieces)), [true, true]);
        assert_eq!(
            scan(&mut Chunks(vec![b"boot\n".as_slice()])),
            [false, false]
        );
    }

    #[test]
    fn a_bounded_read_keeps_the_head_and_drains_the_rest() {
        let mut into = [0; 4];
        assert_eq!(read_bounded(&mut &b"abcdefgh"[..], &mut into), 4);
        assert_eq!(&into, b"abcd");
    }
}
