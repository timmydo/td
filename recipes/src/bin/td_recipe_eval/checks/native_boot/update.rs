//! Host-only release update oracle over a private raw copy of an installation,
//! and `native-deploy-rollback`, which drives request `1d` on the system image.
use super::{fixture_path, native_console::error};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use td_engine::allocation::Alloc;
use td_recipe::{shared, td_boot_protocol};
pub(crate) mod admin;
pub(crate) mod beside_raid;
pub(crate) mod desktop;
mod native;
pub(crate) mod raw_media;

use crate::atlas::{Slot, Style, PAGE_WIDTH};
use crate::face::Face;

type Result<T> = std::result::Result<T, String>;
const USAGE: &str = "usage: native-update TD-VMM --kernel FILE --selector FILE --disk RAW --work NEW-DIR [--timeout SECONDS] [--rollback yes|no]";
const READY_NOTICE: &str = " is ready. Press Ctrl+Alt+Escape, then I to review it.";
const LINE_LIMIT: usize = 1024 * 1024;
const LOG_LIMIT: u64 = 256 * 1024 * 1024;

struct Options {
    kernel: PathBuf,
    selector: PathBuf,
    disk: PathBuf,
    work: PathBuf,
    timeout: Duration,
    profile: native::Profile,
    /// A second disk that stops answering once the guest runs.
    failing: Option<PathBuf>,
    /// The image of a USB stick that is in the port from the start.
    stick: Option<PathBuf>,
}

fn options(args: &[String]) -> Result<(&str, Options, bool)> {
    let [vmm, args @ ..] = args else {
        return Err(USAGE.into());
    };
    if vmm.is_empty() || vmm.starts_with('-') {
        return Err(USAGE.into());
    }
    let mut values = std::collections::BTreeMap::new();
    for pair in args.chunks(2) {
        let [key, value] = pair else {
            return Err(USAGE.into());
        };
        if !matches!(
            key.as_str(),
            "--kernel" | "--selector" | "--disk" | "--work" | "--timeout" | "--rollback"
        ) || values.insert(key.as_str(), value.as_str()).is_some()
        {
            return Err(USAGE.into());
        }
    }
    let get = |key| values.get(key).copied().ok_or_else(|| USAGE.to_string());
    let input = |key| -> Result<PathBuf> {
        let path = Path::new(get(key)?)
            .canonicalize()
            .map_err(|e| format!("resolve {key}: {e}"))?;
        if !fs::metadata(&path)
            .map_err(|e| format!("inspect {key}: {e}"))?
            .is_file()
        {
            return Err(format!("{key} must name a regular file"));
        }
        Ok(path)
    };
    let timeout = values
        .get("--timeout")
        .unwrap_or(&"21600")
        .parse::<u64>()
        .map_err(|_| USAGE.to_string())?;
    if !(60..=604800).contains(&timeout) {
        return Err(USAGE.into());
    }
    let rollback = match values.get("--rollback").copied().unwrap_or("no") {
        "yes" => true,
        "no" => false,
        _ => return Err(USAGE.into()),
    };
    Ok((
        vmm.as_str(),
        Options {
            kernel: input("--kernel")?,
            selector: input("--selector")?,
            disk: input("--disk")?,
            work: PathBuf::from(get("--work")?),
            timeout: Duration::from_secs(timeout),
            profile: native::Profile::Release,
            failing: None,
            stick: None,
        },
        rollback,
    ))
}

fn private_file(path: &Path) -> Result<File> {
    create_private(path).map_err(|e| format!("create {}: {e}", path.display()))
}

fn create_private(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

struct Guest<'a> {
    child: Child,
    input: native::Desktop<'a>,
    lines: Option<Receiver<String>>,
    reader: Option<JoinHandle<Result<()>>>,
    deadline: Instant,
    sequence: u64,
}

impl Drop for Guest<'_> {
    fn drop(&mut self) {
        self.lines.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn serial_lines(
    mut output: impl Read,
    mut log: File,
    send: mpsc::SyncSender<String>,
) -> Result<()> {
    let mut buffer = [0; 8192];
    let mut line = Vec::new();
    let mut total = 0u64;
    loop {
        let n = output
            .read(&mut buffer)
            .map_err(|e| format!("read VM serial: {e}"))?;
        if n == 0 {
            return Ok(());
        }
        let data = buffer.get(..n).ok_or("serial read exceeded buffer")?;
        total += n as u64;
        if total > LOG_LIMIT {
            return Err("VM serial log exceeded 256 MiB".into());
        }
        log.write_all(data)
            .map_err(|e| format!("save VM serial: {e}"))?;
        for byte in data {
            if *byte == b'\n' {
                let text = String::from_utf8_lossy(&line);
                // td-sh redraws its input with CR and ANSI sequences. Retain
                // the final nonempty segment, including ordinary CRLF output.
                let text = text
                    .rsplit('\r')
                    .find(|text| !text.is_empty())
                    .unwrap_or("");
                send.send(text.to_string())
                    .map_err(|e| format!("VM serial consumer closed: {e}"))?;
                line.clear();
            } else {
                if line.len() >= LINE_LIMIT {
                    return Err("VM serial line exceeded one MiB".into());
                }
                line.push(*byte);
            }
        }
    }
}

// With panic=-1 even a late kernel panic may reset the machine and exit 0.
fn check_shutdown(line: &str) -> Result<()> {
    if line.contains("Kernel panic") {
        return Err("kernel panic during VM shutdown".into());
    }
    Ok(())
}

impl<'a> Guest<'a> {
    fn from_child(
        mut child: Child,
        log: File,
        deadline: Instant,
        input: native::Desktop<'a>,
    ) -> Result<Self> {
        let Some(output) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("VM has no serial output".into());
        };
        let (send, lines) = mpsc::sync_channel(64);
        let reader = thread::spawn(move || serial_lines(output, log, send));
        let guest = Self {
            child,
            input,
            lines: Some(lines),
            reader: Some(reader),
            deadline,
            sequence: 0,
        };
        Ok(guest)
    }

    fn failed_boot(self, expected: &str, remaining: u8) -> Result<()> {
        let end = self
            .deadline
            .min(Instant::now() + Duration::from_secs(1800));
        let mut evidence = FailureEvidence::default();
        self.wait_exit(end, |line| evidence.observe(line, expected, remaining))?;
        evidence.finish()
    }

    // Drain through EOF so the final shutdown lines cannot block the monitor.
    fn wait_exit(
        mut self,
        end: Instant,
        mut observe: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        loop {
            let budget = end
                .checked_duration_since(Instant::now())
                .ok_or("VM did not shut down before its deadline")?;
            match self
                .lines
                .as_ref()
                .ok_or("VM serial receiver closed")?
                .recv_timeout(budget.min(Duration::from_secs(1)))
            {
                Ok(line) => observe(&line)?,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.lines.take();
        if let Some(reader) = self.reader.take() {
            reader.join().map_err(|_| "VM serial reader failed")??;
        }
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .map_err(|e| format!("wait for VM exit: {e}"))?
            {
                if !status.success() {
                    return Err(format!("VM did not exit cleanly: {status}"));
                }
                return Ok(());
            }
            if Instant::now() >= end {
                return Err("VM closed serial without exiting".into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn until<T>(
        &mut self,
        budget: Duration,
        mut accept: impl FnMut(&str) -> Result<Option<T>>,
    ) -> Result<T> {
        let end = self.deadline.min(Instant::now() + budget);
        loop {
            let remaining = end
                .checked_duration_since(Instant::now())
                .ok_or("update VM phase timed out")?;
            match self
                .lines
                .as_ref()
                .ok_or("VM serial receiver closed")?
                .recv_timeout(remaining.min(Duration::from_secs(1)))
            {
                Ok(line) => {
                    if let Some(value) = accept(&line)? {
                        return Ok(value);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(reader) = self.reader.take() {
                        reader.join().map_err(|_| "VM serial reader failed")??;
                    }
                    return Err("VM serial ended before the required result".into());
                }
            }
        }
    }

    fn send(&mut self, command: &str) -> Result<()> {
        self.input.command(command, self.deadline)
    }

    fn command(&mut self, command: &str) -> Result<Vec<String>> {
        self.sequence += 1;
        let marker = format!("TD-UPDATE-ORACLE-STEP-{}=", self.sequence);
        self.send(&format!("{command}; echo {marker}$?"))?;
        let mut output = Vec::new();
        let mut bytes = 0usize;
        self.until(Duration::from_secs(600), |line| {
            if let Some(status) = line.strip_prefix(&marker) {
                if !super::reports_marker(status, "0") {
                    return Err(format!("guest command refused ({status}): {command}"));
                }
                return Ok(Some(()));
            }
            bytes += line.len();
            if output.len() >= 4096 || bytes > 4 * 1024 * 1024 {
                return Err("guest command output exceeded 4096 lines or four MiB".into());
            }
            output.push(line.to_string());
            Ok(None)
        })?;
        Ok(output)
    }

    fn wait_for_source(&mut self) -> Result<()> {
        let original_deadline = self.deadline;
        self.deadline = original_deadline.min(Instant::now() + Duration::from_secs(600));
        let result: Result<()> = (|| loop {
            if Instant::now() >= self.deadline {
                return Err("release source initialization timed out".into());
            }
            let state = self.scalar(
                    "if test -L /var/home/tester/src/td/update; then echo source-ready; else echo source-pending; fi",
                    |line| {
                        super::reports_marker(line, "source-ready")
                            || super::reports_marker(line, "source-pending")
                    },
                )?;
            if super::reports_marker(&state, "source-ready") {
                return Ok(());
            }
            thread::sleep(Duration::from_secs(1));
        })();
        self.deadline = original_deadline;
        result.map_err(|error| format!("wait for release source initialization: {error}"))
    }

    fn scalar(&mut self, command: &str, valid: impl Fn(&str) -> bool) -> Result<String> {
        let mut output = self
            .command(command)?
            .into_iter()
            .filter(|line| valid(line));
        let result = output
            .next()
            .ok_or_else(|| format!("guest command returned no value: {command}"))?;
        if output.next().is_some() {
            return Err(format!(
                "guest command returned duplicate values: {command}"
            ));
        }
        Ok(result)
    }

    fn exchange_deadline(&self) -> Result<Instant> {
        Ok(self.deadline.min(super::native_deadline()?))
    }

    fn key(&mut self, keys: &[&str]) -> Result<()> {
        self.input.key(keys, self.exchange_deadline()?)
    }

    fn finish_release(mut self) -> Result<()> {
        self.command("sync")?;
        self.send("exit 0")?;
        self.shutdown()
    }

    fn shutdown(mut self) -> Result<()> {
        self.until(Duration::from_secs(600), |line| {
            check_shutdown(line)?;
            Ok(super::reports_marker(line, shared::SYSTEM_SHUTDOWN_MARKER).then_some(()))
        })?;
        let end = self.deadline.min(Instant::now() + Duration::from_secs(60));
        self.wait_exit(end, check_shutdown)
    }

    fn stop(self) -> Result<()> {
        let end = self.deadline.min(Instant::now() + Duration::from_secs(30));
        self.input.cut(end)?;
        self.wait_exit(end, |_| Ok(()))
    }

    fn screen_until(
        &mut self,
        path: &Path,
        budget: Duration,
        what: &str,
        mut accept: impl FnMut(&[u8]) -> Result<bool>,
    ) -> Result<Vec<u8>> {
        let end = self.deadline.min(Instant::now() + budget);
        let mut bytes = Vec::new();
        loop {
            let exchange = self.exchange_deadline()?;
            self.input.capture(path, exchange, &mut bytes)?;
            if accept(ppm(&bytes)?)? {
                return Ok(bytes);
            }
            if Instant::now() >= end {
                return Err(format!("{what} did not show"));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Ctrl+Alt+Esc, the menu, and `B`: the rollback prompt for exactly
    /// this pair, asking for Enter. A busy slot, which a request that just
    /// ended holds until its end is delivered, is closed and asked again.
    fn rollback_prompt(&mut self, path: &Path, current: &str, previous: &str) -> Result<()> {
        for _ in 0..20 {
            self.key(&["ctrl", "alt", "esc"])?;
            self.screen_until(
                path,
                Duration::from_secs(20),
                "secure-attention menu",
                menu_pixels_match,
            )?;
            self.key(&["b"])?;
            let mut shown = false;
            let mut busy = false;
            self.screen_until(path, Duration::from_secs(20), "rollback prompt", |pixels| {
                shown = rollback_prompt_shown(pixels, current, previous)?;
                busy = menu_row_matches(pixels, 312, BUSY_NOTICE)?;
                Ok(shown || busy)
            })?;
            if shown {
                return Ok(());
            }
            self.key(&["esc"])?;
            thread::sleep(Duration::from_secs(2));
        }
        Err("the rollback request stayed busy".into())
    }

    /// Ctrl+Alt+Esc until the menu's `H` row reads `row`, which follows
    /// root's intake within a heartbeat; the menu is left open. `H` sits
    /// just above `S`; `HOSTNAME_EMPTY` with nothing denied is no row, so
    /// `L` or `B` is there instead.
    fn hostname_menu(&mut self, path: &Path, row: &str) -> Result<()> {
        for _ in 0..10 {
            // A chord while a screen still closes would close it again.
            self.screen_until(
                path,
                Duration::from_secs(20),
                "the attention screen closing",
                |pixels| {
                    Ok(!menu_row_matches(pixels, 276, "TD SECURE ATTENTION")?
                        && !row_matches(pixels, ROLLBACK_TOP, "TD SECURE ATTENTION")?
                        && !row_matches(pixels, HOSTNAME_TOP, "TD SECURE ATTENTION")?)
                },
            )?;
            self.key(&["ctrl", "alt", "esc"])?;
            let mut shown = false;
            self.screen_until(
                path,
                Duration::from_secs(20),
                "secure-attention menu",
                |pixels| {
                    let Some(disk) = menu_slot(pixels, "S: DISK ENCRYPTION")? else {
                        return Ok(false);
                    };
                    let above = menu_top(disk.saturating_sub(1));
                    shown = disk > 0
                        && if row == HOSTNAME_EMPTY {
                            menu_row_matches(pixels, above, "L: LOCK SCREEN  D: DISPLAY OFF")?
                                || menu_row_matches(
                                    pixels,
                                    above,
                                    "B: ROLL BACK TO THE PREVIOUS SYSTEM",
                                )?
                        } else {
                            menu_row_matches(pixels, above, row)?
                        };
                    Ok(menu_row_matches(pixels, 276, "TD SECURE ATTENTION")?
                        && menu_row_matches(
                            pixels,
                            menu_top(disk + 1),
                            "R: REBOOT  P: POWER OFF  Z: SLEEP",
                        )?
                        && menu_row_matches(pixels, menu_top(disk + 2), "ESC TO RETURN")?)
                },
            )?;
            if shown {
                return Ok(());
            }
            self.key(&["esc"])?;
            thread::sleep(Duration::from_secs(1));
        }
        Err(format!("the menu's H row did not read {row}"))
    }

    /// The menu showing a waiting change, and `H`: the prompt for exactly
    /// this change, asking for Enter. A slot still held by a request that
    /// just ended answers `9e 00`, which is closed and asked again.
    fn hostname_prompt(&mut self, path: &Path, old: &str, new: &str, denied: u8) -> Result<()> {
        for _ in 0..20 {
            self.hostname_menu(path, &hostname_row(HOSTNAME_WAITING, denied))?;
            self.key(&["h"])?;
            let mut shown = false;
            let mut none = false;
            self.screen_until(path, Duration::from_secs(20), "hostname prompt", |pixels| {
                shown = hostname_prompt_shown(pixels, old, new)?;
                none = menu_row_matches(pixels, 312, NO_HOSTNAME_NOTICE)?;
                Ok(shown || none)
            })?;
            if shown {
                return Ok(());
            }
            self.key(&["esc"])?;
            thread::sleep(Duration::from_secs(2));
        }
        Err("the hostname request stayed unavailable".into())
    }

    /// One `td-authd request-hostname` as the session user, in the
    /// background since an admitted client waits for its receipt: whether
    /// it was admitted, or the refusal it printed.
    fn request_hostname(&mut self, name: &str, attempt: u32) -> Result<Requested> {
        let output = format!("{CLIENT_OUTPUT}-{attempt}");
        self.command(&format!(
            "(/bin/td-authd request-hostname {name}; echo TD-HOSTNAME-CLIENT=$?) > {output} 2>&1 & true"
        ))?;
        let waits = format!(
            "A settings change to {name} waits. Press Ctrl+Alt+Escape, then H to review it."
        );
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let lines = self.command(&format!("cat {output}"))?;
            if lines.iter().any(|line| super::reports_marker(line, &waits)) {
                return Ok(Requested::Waiting(output));
            }
            if let Some(status) = lines
                .iter()
                .find_map(|line| line.strip_prefix("TD-HOSTNAME-CLIENT="))
            {
                if super::reports_marker(status, "0") {
                    return Err(format!(
                        "the hostname client succeeded unadmitted: {lines:?}"
                    ));
                }
                return Ok(Requested::Refused(lines.join(" | ")));
            }
            if Instant::now() >= end {
                return Err(format!("the hostname client did not answer: {lines:?}"));
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// The waiting client's last lines once it exits.
    fn client_result(&mut self, output: &str) -> Result<(String, Vec<String>)> {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let lines = self.command(&format!("cat {output}"))?;
            if let Some(status) = lines
                .iter()
                .find_map(|line| line.strip_prefix("TD-HOSTNAME-CLIENT="))
            {
                return Ok((status.to_string(), lines));
            }
            if Instant::now() >= end {
                return Err(format!("the hostname client did not exit: {lines:?}"));
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// For two seconds every capture is still the prompt for this pair.
    fn hold_rollback_prompt(
        &mut self,
        path: &Path,
        current: &str,
        previous: &str,
        after: &str,
    ) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(2);
        let mut left = false;
        self.screen_until(path, Duration::from_secs(4), after, |pixels| {
            left = !rollback_prompt_shown(pixels, current, previous)?;
            Ok(left || Instant::now() >= end)
        })?;
        if left {
            return Err(format!("the rollback prompt left after {after}"));
        }
        Ok(())
    }

    fn update_ready(&mut self, attempt: u64) -> Result<String> {
        self.send(&format!(
            "/bin/sh -c './update; echo TD-UPDATE-ORACLE-DONE-{attempt}=$?' &"
        ))?;
        let marker = format!("TD-UPDATE-ORACLE-DONE-{attempt}=");
        self.until(
            self.deadline.saturating_duration_since(Instant::now()),
            |line| {
                if line.starts_with(&marker) {
                    return Err(format!("update ended before installation request: {line}"));
                }
                Ok(ready_id(line).map(str::to_string))
            },
        )
    }

    fn update_done(&mut self, attempt: u64, success: bool) -> Result<()> {
        let marker = format!("TD-UPDATE-ORACLE-DONE-{attempt}=");
        self.until(Duration::from_secs(1800), |line| {
            let Some(status) = line.strip_prefix(&marker) else {
                return Ok(None);
            };
            let status = status
                .parse::<u8>()
                .map_err(|_| "malformed update exit status")?;
            if (status == 0) != success {
                return Err(format!("unexpected update result: {line}"));
            }
            Ok(Some(()))
        })
    }

    /// Ctrl+Alt+Esc, the menu, and `I`: the installation prompt for
    /// exactly deployment `id`, asking for Enter. `I` goes whether or not
    /// its row is drawn yet: the row follows root a worker turn behind, and
    /// the key asks root either way.
    fn prompt(&mut self, id: &str, path: &Path) -> Result<()> {
        self.key(&["ctrl", "alt", "esc"])?;
        self.screen_until(
            path,
            Duration::from_secs(20),
            "secure-attention menu",
            menu_pixels_match,
        )?;
        self.key(&["i"])?;
        self.screen_until(
            path,
            Duration::from_secs(20),
            "the full expected installation prompt",
            |pixels| install_prompt_shown(pixels, id),
        )
        .map(drop)
    }

    /// Approve the prompt on screen: a plain Enter, once the compositor's
    /// settle has passed (td-compositor/DESIGN.md, "Elevation consent").
    /// The prompt was presented before the capture that showed it, so
    /// waiting `APPROVAL_WAIT` from here is past the settle.
    fn approve(&mut self) -> Result<()> {
        thread::sleep(APPROVAL_WAIT);
        self.key(&["ret"])
    }

    /// A letter on a prompt that awaits approval, once the prompt has been
    /// on glass long enough that the press is stamped after it: it ends
    /// the request.
    fn decline(&mut self) -> Result<()> {
        thread::sleep(APPROVAL_WAIT);
        self.key(&[OTHER_KEY])
    }
}

/// What a hostname request's client reported.
enum Requested {
    /// Admitted; its output file.
    Waiting(String),
    /// Refused, with what it printed.
    Refused(String),
}

/// The menu's `H` row for a queue state and the intake's count.
fn hostname_row(state: &str, denied: u8) -> String {
    match denied {
        0 => state.to_string(),
        denied => format!("{state} - {denied} DENIED"),
    }
}

/// The names `/etc/hostname` and the kernel hold.
fn names(guest: &mut Guest) -> Result<(String, String)> {
    let saved = guest.scalar("echo \"TD-SAVED-NAME=$(cat /etc/hostname)\"", |line| {
        line.starts_with("TD-SAVED-NAME=")
    })?;
    let kernel = guest.scalar(
        "echo \"TD-KERNEL-NAME=$(cat /proc/sys/kernel/hostname)\"",
        |line| line.starts_with("TD-KERNEL-NAME="),
    )?;
    Ok((
        saved.trim_start_matches("TD-SAVED-NAME=").to_string(),
        kernel.trim_start_matches("TD-KERNEL-NAME=").to_string(),
    ))
}

/// The guest's clock, in seconds since the epoch, which root's backoff
/// deadlines are written in.
fn guest_time(guest: &mut Guest) -> Result<u64> {
    guest
        .scalar("echo TD-GUEST-TIME=$(date +%s)", |line| {
            line.strip_prefix("TD-GUEST-TIME=")
                .is_some_and(|time| time.parse::<u64>().is_ok())
        })?
        .trim_start_matches("TD-GUEST-TIME=")
        .parse()
        .map_err(|_| "malformed guest time".into())
}

/// How long the first request's refusal runs past its admission: its
/// 180-second life and the first 30-second delay (td-authd/DESIGN.md,
/// "Backoff"); and the slack either side of that edge the oracle allows
/// for the time between a request and root's reading of its clock.
const FIRST_REFUSAL: u64 = 210;
const EDGE: u64 = 10;

/// The first `set-hostname` phase (td-authd/DESIGN.md, "Elevation
/// operations"), as UID 1000 on a guest named `old`: a malformed name is
/// refused by the client; a request waits and a second is turned away
/// while it does; `H` shows tag 12 with both names asking for Enter; a
/// letter pressed first ends it unwritten, the menu's count reads 1, and
/// the backoff refuses a new request at once. The guest's clock just after the first
/// admission, from which the refusal runs.
fn hostname_denied(guest: &mut Guest, work: &Path, old: &str) -> Result<u64> {
    let capture = work.join("hostname.ppm");
    let uid = guest.scalar("echo TD-ORACLE-UID=$(id -u)", |line| {
        line.starts_with("TD-ORACLE-UID=")
    })?;
    if !super::reports_marker(&uid, "TD-ORACLE-UID=1000") {
        return Err(format!("the serial session is not UID 1000: {uid}"));
    }
    guest.hostname_menu(&capture, HOSTNAME_EMPTY)?;
    guest.key(&["esc"])?;
    match guest.request_hostname("Bad_Name", 0)? {
        Requested::Refused(_) => {}
        Requested::Waiting(_) => return Err("a malformed name was admitted".into()),
    }
    let Requested::Waiting(first) = guest.request_hostname(NEW_HOSTNAME, 1)? else {
        return Err("the first hostname request was not admitted".into());
    };
    let admitted = guest_time(guest)?;
    match guest.request_hostname("td-second", 2)? {
        Requested::Refused(why) if why.contains("admission unavailable") => {}
        Requested::Refused(why) => {
            return Err(format!("a second request was refused otherwise: {why}"))
        }
        Requested::Waiting(_) => return Err("a second request was admitted while one waits".into()),
    }
    guest.hostname_prompt(&capture, old, NEW_HOSTNAME, 0)?;
    println!(
        "[native-deploy-rollback] H shows tag 12 for {old} to {NEW_HOSTNAME}, asking for Enter"
    );
    guest.decline()?;
    guest.screen_until(
        &capture,
        Duration::from_secs(20),
        "the end of a hostname request a letter answered",
        |pixels| {
            Ok(!hostname_prompt_shown(pixels, old, NEW_HOSTNAME)?
                && !row_matches(pixels, HOSTNAME_TOP, "TD SECURE ATTENTION")?)
        },
    )?;
    let (status, lines) = guest.client_result(&first)?;
    if super::reports_marker(&status, "0")
        || !lines
            .iter()
            .any(|line| line.contains("declined, expired or failed"))
    {
        return Err(format!(
            "the client a letter answered did not report failure: {lines:?}"
        ));
    }
    if names(guest)? != (old.to_string(), old.to_string()) {
        return Err("a letter pressed first changed the hostname".into());
    }
    guest.hostname_menu(&capture, &hostname_row(HOSTNAME_EMPTY, 1))?;
    guest.key(&["esc"])?;
    match guest.request_hostname(NEW_HOSTNAME, 3)? {
        Requested::Refused(why) if why.contains(BACKING_OFF) => {}
        _ => return Err("the backoff did not refuse a request within its window".into()),
    }
    println!(
        "[native-deploy-rollback] a letter pressed first ended the hostname request \
         unwritten; the count reads 1 and the backoff refused the next request"
    );
    Ok(admitted)
}

/// The second `set-hostname` phase, after a reboot: the count survived
/// it, and so did the refusal, which runs 210 seconds from the first
/// request's admission at `admitted` by the guest's clock. Every request
/// made before that window closes, less the edge, is refused as backing
/// off, root's own reason, and none after it; the first is required to
/// come inside it, so at least one is refused, and a reboot that outlasts
/// the window fails as a slow boot rather than as a missing refusal. The
/// admitted request, approved by Enter, saves the name, which `/etc/hostname`
/// reads at once while the kernel keeps `old`, and clears the count.
fn hostname_approved(guest: &mut Guest, work: &Path, old: &str, admitted: u64) -> Result<()> {
    let capture = work.join("hostname.ppm");
    guest.hostname_menu(&capture, &hostname_row(HOSTNAME_EMPTY, 1))?;
    guest.key(&["esc"])?;
    println!("[native-deploy-rollback] the backoff's count survived the reboot");
    let closes = admitted.saturating_add(FIRST_REFUSAL);
    let mut refused = 0u32;
    let waiting = loop {
        let at = guest_time(guest)?;
        if refused == 0 && at.saturating_add(EDGE) >= closes {
            return Err(format!(
                "the boot outlasted the backoff window (t0={admitted}, first={at}): \
                 too slow to show the refusal surviving the reboot"
            ));
        }
        match guest.request_hostname(NEW_HOSTNAME, 10 + refused)? {
            Requested::Waiting(output) if at.saturating_add(EDGE) >= closes => break output,
            Requested::Waiting(_) => {
                return Err(format!(
                    "a request was admitted inside the backoff window (t0={admitted}, at={at})"
                ))
            }
            Requested::Refused(why) if why.contains(BACKING_OFF) => {
                if at > closes.saturating_add(EDGE) {
                    return Err(format!(
                        "the backoff refused past its window (t0={admitted}, at={at})"
                    ));
                }
                refused += 1;
                thread::sleep(Duration::from_secs(10));
            }
            Requested::Refused(why) => {
                return Err(format!("the hostname request was refused: {why}"))
            }
        }
    };
    println!("[native-deploy-rollback] the backoff refused {refused} requests after the reboot");
    guest.hostname_prompt(&capture, old, NEW_HOSTNAME, 1)?;
    guest.approve()?;
    guest.screen_until(
        &capture,
        Duration::from_secs(60),
        "the hostname change's success",
        |pixels| {
            Ok(menu_row_matches(pixels, 276, "TD SECURE ATTENTION")?
                && menu_row_matches(pixels, 312, HOSTNAME_SAVED_NOTICE)?
                && menu_row_matches(pixels, 348, RESTART_COMPLETES)?)
        },
    )?;
    guest.key(&["esc"])?;
    let (status, lines) = guest.client_result(&waiting)?;
    let saved =
        format!("Settings change completed: {NEW_HOSTNAME}. Hostname changes require a restart.");
    if !super::reports_marker(&status, "0")
        || !lines.iter().any(|line| super::reports_marker(line, &saved))
    {
        return Err(format!(
            "the approved client did not report the save: {lines:?}"
        ));
    }
    if names(guest)? != (NEW_HOSTNAME.to_string(), old.to_string()) {
        return Err("the approved change did not save the name, or renamed the kernel".into());
    }
    guest.hostname_menu(&capture, HOSTNAME_EMPTY)?;
    guest.key(&["esc"])?;
    println!("[native-deploy-rollback] Enter saved {NEW_HOSTNAME} and cleared the count");
    Ok(())
}

/// The `TD-HOSTNAME-READY` line a boot reports, once.
fn hostname_ready(seen: &mut Option<String>, line: &str) -> Result<()> {
    if let Some(name) = line.strip_prefix("TD-HOSTNAME-READY ") {
        if seen.replace(name.to_string()).is_some() {
            return Err("duplicate TD-HOSTNAME-READY".into());
        }
    }
    Ok(())
}

fn git_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn canonical_id(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn kernel_id(line: &str) -> Option<&str> {
    let mut ids = line
        .split_ascii_whitespace()
        .filter_map(|word| word.strip_prefix("td.deployment="));
    let id = ids.next()?;
    (canonical_id(id) && ids.next().is_none()).then_some(id)
}

fn ready_id(line: &str) -> Option<&str> {
    line.strip_prefix("Update ")
        .and_then(|line| line.strip_suffix(READY_NOTICE))
        .filter(|id| canonical_id(id))
}

fn selector(guest: &mut Guest, slot: &str) -> Result<String> {
    guest
        .scalar(&format!("readlink /run/td-volume/td/boot/{slot}"), |line| {
            line.strip_prefix("../deployments/")
                .is_some_and(canonical_id)
        })
        .map(|line| line.trim_start_matches("../deployments/").to_string())
}

/// The rollback prompt at 1280x800: nine Unifont rows 40 apart, centred,
/// the time line last (td-authd/src/consent.rs, tag 11).
const ROLLBACK_TOP: usize = 224;
/// The hostname prompt, tag 12's ten rows, one more than tag 11's.
const HOSTNAME_TOP: usize = 204;
/// The installation prompt, tag 5's nine rows, as many as tag 11's.
const INSTALL_TOP: usize = 224;
/// The update client's refusal when root answers 03, the queue's backoff
/// running.
const UPDATE_BACKING_OFF: &str = "the installation queue is backing off after unapproved requests";
const PROMPT_PITCH: usize = 40;
/// The row every prompt that awaits approval shows above Escape's
/// (td-authd/src/consent.rs `APPROVE_ROW`).
pub(super) const APPROVE_ROW: &str = "ENTER: APPROVE";
/// How long after a prompt shows before its approving Enter: the
/// compositor's 500 ms settle, and margin for the capture that showed it.
const APPROVAL_WAIT: Duration = Duration::from_millis(700);
/// The key pressed first to end a request: a letter, so neither Enter nor
/// Escape, and no selection key on any screen it reaches.
const OTHER_KEY: &str = "q";
const BUSY_NOTICE: &str = "PREVIOUS REQUEST IS STILL FINISHING";
const ROLLED_BACK_NOTICE: &str = "ROLLED BACK - RESTART TO BOOT IT";
/// The menu's `H` row's two queue states (td-compositor/DESIGN.md, "The
/// menu's rows"): the empty one is drawn only with a denial count.
const HOSTNAME_EMPTY: &str = "H: NO SETTINGS WAITING";
const HOSTNAME_WAITING: &str = "H: REVIEW SETTINGS";
const NO_HOSTNAME_NOTICE: &str = "NO SETTINGS CHANGE IS READY";
const HOSTNAME_SAVED_NOTICE: &str = "HOSTNAME SAVED";
const RESTART_COMPLETES: &str = "A RESTART COMPLETES THE CHANGE";
/// The name the oracle asks for; the fixture boots as `td`.
const NEW_HOSTNAME: &str = "td-renamed";
/// The client's refusal when root answers 03, the backoff running.
const BACKING_OFF: &str = "the intake is backing off after unapproved requests";
/// Where each request's client writes, in the session user's home.
const CLIENT_OUTPUT: &str = "/var/home/tester/td-hostname-request";
/// The compositor's control socket, which answers `td-ctl` for the session.
const CONTROL_SOCKET: &str = "/run/td-compositor/1000/td-control";

/// Whether `pixels` are the rollback prompt for exactly this pair.
fn rollback_prompt_shown(pixels: &[u8], current: &str, previous: &str) -> Result<bool> {
    if !canonical_id(current) || !canonical_id(previous) {
        return Err("invalid expected rollback pair".into());
    }
    prompt_shown(
        pixels,
        ROLLBACK_TOP,
        &[
            "ROLL BACK TO THE PREVIOUS SYSTEM",
            &format!("CURRENT: {current}"),
            &format!("PREVIOUS: {previous}"),
            "TAKES EFFECT AT THE NEXT RESTART",
        ],
    )
}

/// Whether `pixels` are the hostname prompt (tag 12) for exactly this
/// change.
fn hostname_prompt_shown(pixels: &[u8], old: &str, new: &str) -> Result<bool> {
    prompt_shown(
        pixels,
        HOSTNAME_TOP,
        &[
            "CHANGE HOSTNAME",
            "REQUESTER UID 1000",
            &format!("OLD NAME: {old}"),
            &format!("NEW NAME: {new}"),
            RESTART_COMPLETES,
        ],
    )
}

/// Whether `pixels` are the installation prompt (tag 5) for exactly
/// deployment `id`.
fn install_prompt_shown(pixels: &[u8], id: &str) -> Result<bool> {
    if !canonical_id(id) {
        return Err("invalid expected deployment ID".into());
    }
    prompt_shown(
        pixels,
        INSTALL_TOP,
        &[
            "INSTALL BUILT SYSTEM",
            &format!("DEPLOYMENT: {id}"),
            "PREVIOUS SYSTEM KEPT FOR ROLLBACK",
            "RESTART REQUIRED TO USE THIS SYSTEM",
        ],
    )
}

/// An elevation prompt from `top`: the title, the session row, `rows`,
/// Enter's row and Escape's; the time line below is not read.
fn prompt_shown(pixels: &[u8], top: usize, rows: &[&str]) -> Result<bool> {
    for (row, text) in ["TD SECURE ATTENTION", "SESSION USER 1000"]
        .iter()
        .chain(rows)
        .chain([&APPROVE_ROW, &"ESC: CANCEL"])
        .enumerate()
    {
        if !row_matches(pixels, top + row * PROMPT_PITCH, text)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn selectors(guest: &mut Guest) -> Result<(String, String)> {
    Ok((selector(guest, "current")?, selector(guest, "previous")?))
}

fn unchanged(guest: &mut Guest, current: &str, previous: &str, after: &str) -> Result<()> {
    if selectors(guest)? != (current.to_string(), previous.to_string()) {
        return Err(format!("{after} changed the deployment selectors"));
    }
    Ok(())
}

/// This boot's `boot_id`, which a reboot changes.
fn boot_id(guest: &mut Guest) -> Result<String> {
    guest.scalar(
        "echo TD-BOOT-ID=$(cat /proc/sys/kernel/random/boot_id)",
        |line| line.starts_with("TD-BOOT-ID="),
    )
}

/// Ctrl+Alt+Delete, sent through the guest's keyboard, so the
/// kernel's keymap delivers its Ctrl-Alt-Del to td-svc's sentinel as well as
/// the compositor its evdev chord: the attention menu shows, Escape closes
/// it, and with the compositor's unit running td-svc reboots nothing, so the
/// same shell answers with the same `boot_id` (td-svc/DESIGN.md §9).
fn ctrl_alt_delete_opens_attention(guest: &mut Guest, capture: &Path) -> Result<()> {
    let before = boot_id(guest)?;
    guest.key(&["ctrl", "alt", "delete"])?;
    guest.screen_until(
        capture,
        Duration::from_secs(20),
        "secure-attention menu after Ctrl+Alt+Delete",
        menu_pixels_match,
    )?;
    guest.key(&["esc"])?;
    guest.screen_until(
        capture,
        Duration::from_secs(20),
        "the attention screen closing after Ctrl+Alt+Delete",
        |pixels| Ok(!menu_row_matches(pixels, 276, "TD SECURE ATTENTION")?),
    )?;
    // An ordered reboot begun by the press would have stopped the session
    // within this wait; the serial shell answering the same id says none did.
    thread::sleep(Duration::from_secs(5));
    let after = boot_id(guest)?;
    if after != before {
        return Err("Ctrl+Alt+Delete rebooted the guest: its boot_id changed".into());
    }
    println!(
        "[native-deploy-rollback] Ctrl+Alt+Delete opened the attention menu, Escape closed it, \
         and the guest did not reboot"
    );
    Ok(())
}

/// The `deploy-rollback` phase (td-authd/DESIGN.md, "Elevation
/// operations"): on a guest whose selectors name `current` and `previous`,
/// the prompt names exactly that pair and asks for Enter; the control
/// socket's Enter and letter requests are refused and commit nothing; a
/// letter pressed first ends the request and leaves both selectors; a new
/// request, approved by Enter, makes `previous` current and shows the
/// success screen.
fn deploy_rollback(guest: &mut Guest, work: &Path, current: &str, previous: &str) -> Result<()> {
    let capture = work.join("rollback.ppm");
    unchanged(guest, current, previous, "the boot")?;
    ctrl_alt_delete_opens_attention(guest, &capture)?;
    guest.rollback_prompt(&capture, current, previous)?;
    println!(
        "[native-deploy-rollback] prompt names current {current} and previous {previous}, \
         asking for Enter"
    );
    // KEY_ENTER, then KEY_Q, as the control socket's key requests.
    for code in [28, 16] {
        for state in ["down", "up"] {
            let answer = guest.scalar(
                &format!(
                    "out=$(/bin/td-ctl --socket {CONTROL_SOCKET} key \
                     0123456789abcdef0123456789abcdef 1 {code} {state} 2>&1); \
                     echo \"TD-ROLLBACK-INJECTED=$? $out\""
                ),
                |line| line.starts_with("TD-ROLLBACK-INJECTED="),
            )?;
            if !answer.starts_with("TD-ROLLBACK-INJECTED=2 ")
                || !answer.contains("input automation is disabled")
            {
                return Err(format!("the control socket did not refuse a key: {answer}"));
            }
        }
    }
    guest.hold_rollback_prompt(&capture, current, previous, "injected keys")?;
    unchanged(guest, current, previous, "injected keys")?;
    println!(
        "[native-deploy-rollback] injected Enter and letter left the prompt and both selectors"
    );
    guest.decline()?;
    guest.screen_until(
        &capture,
        Duration::from_secs(20),
        "the end of a request a letter answered",
        |pixels| {
            Ok(!rollback_prompt_shown(pixels, current, previous)?
                && !row_matches(pixels, ROLLBACK_TOP, "TD SECURE ATTENTION")?
                && !menu_row_matches(pixels, 276, "TD SECURE ATTENTION")?)
        },
    )?;
    unchanged(guest, current, previous, "a letter pressed first")?;
    println!(
        "[native-deploy-rollback] a letter pressed first ended the request and left both selectors"
    );
    guest.rollback_prompt(&capture, current, previous)?;
    guest.approve()?;
    guest.screen_until(
        &capture,
        Duration::from_secs(60),
        "the rollback's success",
        |pixels| {
            Ok(menu_row_matches(pixels, 312, ROLLED_BACK_NOTICE)?
                && menu_row_matches(pixels, 276, "TD SECURE ATTENTION")?)
        },
    )?;
    guest.key(&["esc"])?;
    unchanged(guest, previous, previous, "the approved rollback")
        .map_err(|_| "the approved rollback did not make previous current".to_string())?;
    println!("[native-deploy-rollback] Enter rolled back to {previous}");
    Ok(())
}

/// `native-deploy-rollback`: the system image on a fixture volume whose
/// `current` is a second deployment and `previous` the recipe's
/// own, the rollback phase and the first hostname phase, then a reboot
/// that selects `previous` and the second hostname phase, then a reboot
/// that reports the new name.
pub(crate) fn run_deploy_rollback(
    runner: &crate::check_runner::RecipeCheckRunner,
    vmm: &Path,
) -> Result<()> {
    println!("[native-deploy-rollback] building the system image and the rollback fixture");
    let (kernel, selector_template, deployment) = super::build_system(runner)?;
    let (mkfs, btrfs) = super::build_btrfs_tools(runner)?;
    let identity = super::RunVolume::generate()?;
    let scratch = super::release_delivery::fixture_temp::TempDir::new("td-rollback")
        .map_err(|e| format!("create rollback fixture: {e}"))?;
    let initramfs = super::provision_selector(
        runner.admission,
        &selector_template,
        scratch.path(),
        &identity,
    )?;
    let volume = scratch.path().join("rollback.btrfs");
    let fixture = super::create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &volume,
        super::VolumeLayout::Rollback,
        false,
        &identity,
        super::TestProbes::NONE,
        super::VolumePurpose::Fixture,
        None,
        None,
        None,
    )?;
    let (current, previous) = (fixture.alternate_id, fixture.initial_id);
    if current == previous {
        return Err("the rollback fixture's current did not differ from previous".into());
    }
    let work = scratch.path().join("w");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&work)
        .map_err(|e| format!("create oracle directory: {e}"))?;
    let options = Options {
        kernel,
        selector: initramfs,
        disk: volume,
        work,
        timeout: Duration::from_secs(5400),
        profile: native::Profile::Fixture,
        failing: Some(scratch.path().join("failing.img")),
        stick: None,
    };
    let deadline = Instant::now()
        .checked_add(options.timeout)
        .ok_or("oracle deadline overflow")?;
    let run = || -> Result<()> {
        let mut ready = None;
        let mut guest = native::Desktop::boot(
            runner.admission,
            vmm,
            &options,
            1,
            deadline,
            native::Link::Isolated,
            |line| hostname_ready(&mut ready, line),
        )?;
        let old = ready.ok_or("the first boot reported no TD-HOSTNAME-READY")?;
        if old == NEW_HOSTNAME {
            return Err("the fixture already has the oracle's name".into());
        }
        let cmdline = guest.scalar("cat /proc/cmdline", |line| kernel_id(line).is_some())?;
        if kernel_id(&cmdline) != Some(current.as_str()) {
            return Err("the fixture did not boot its current deployment".into());
        }
        deploy_rollback(&mut guest, &options.work, &current, &previous)?;
        let admitted = hostname_denied(&mut guest, &options.work, &old)?;
        guest.command("sync")?;
        guest.stop()?;
        let mut ready = None;
        let mut guest = native::Desktop::boot(
            runner.admission,
            vmm,
            &options,
            2,
            deadline,
            native::Link::Isolated,
            |line| hostname_ready(&mut ready, line),
        )?;
        if ready.as_deref() != Some(old.as_str()) {
            return Err("the second boot did not keep the old name".into());
        }
        let cmdline = guest.scalar("cat /proc/cmdline", |line| kernel_id(line).is_some())?;
        if kernel_id(&cmdline) != Some(previous.as_str()) {
            return Err("the reboot after the rollback did not select previous".into());
        }
        unchanged(&mut guest, &previous, &previous, "the reboot")?;
        hostname_approved(&mut guest, &options.work, &old, admitted)?;
        guest.command("sync")?;
        guest.stop()?;
        let mut ready = None;
        let mut guest = native::Desktop::boot(
            runner.admission,
            vmm,
            &options,
            3,
            deadline,
            native::Link::Isolated,
            |line| hostname_ready(&mut ready, line),
        )?;
        if ready.as_deref() != Some(NEW_HOSTNAME) {
            return Err(format!(
                "the boot after the change reported {ready:?}, not TD-HOSTNAME-READY {NEW_HOSTNAME}"
            ));
        }
        if names(&mut guest)? != (NEW_HOSTNAME.to_string(), NEW_HOSTNAME.to_string()) {
            return Err("the boot after the change did not name the system".into());
        }
        guest.hostname_menu(&options.work.join("hostname.ppm"), HOSTNAME_EMPTY)?;
        guest.key(&["esc"])?;
        println!(
            "[native-deploy-rollback] the next boot reported TD-HOSTNAME-READY {NEW_HOSTNAME}"
        );
        guest.command("sync")?;
        guest.stop()
    };
    if let Err(error) = run() {
        // The serial logs and last capture outlive the scratch directory.
        let keep = runner.scratch_dir().join("deploy-rollback");
        if fs::create_dir_all(&keep).is_ok() {
            for name in [
                "serial-1.log",
                "serial-2.log",
                "serial-3.log",
                "vmm-1.log",
                "vmm-2.log",
                "vmm-3.log",
                "rollback.ppm",
                "hostname.ppm",
            ] {
                let _ = fs::copy(options.work.join(name), keep.join(name));
            }
            eprintln!(
                "[native-deploy-rollback] evidence kept in {}",
                keep.display()
            );
        }
        return Err(error);
    }
    println!(
        "[native-deploy-rollback] PASS (KVM): request 1d's prompt named the pair; \
         control-socket keys and a letter pressed first committed nothing; Enter rolled \
         back and the next boot selected {previous}; request 1e's prompt named both names, \
         a letter pressed first wrote nothing and counted, the backoff refused and \
         survived a reboot, Enter saved {NEW_HOSTNAME} and the next boot reported it"
    );
    Ok(())
}

/// The update queue's backoff (td-authd/DESIGN.md, "Elevation
/// operations", "Backoff"): the request admitted at `admitted`, by the
/// guest's clock, and cancelled has counted, so a request for `id` inside
/// its window is refused as backing off, root's own reason, before the
/// source is read; the oracle then waits the window out. A cancellation
/// that outlasts the window fails as slow rather than as a missing
/// refusal.
fn update_backoff(guest: &mut Guest, id: &str, admitted: u64) -> Result<()> {
    let closes = admitted.saturating_add(FIRST_REFUSAL);
    let at = guest_time(guest)?;
    if at.saturating_add(EDGE) >= closes {
        return Err(format!(
            "the cancellation outlasted the backoff window (t0={admitted}, at={at})"
        ));
    }
    let answer = guest.scalar(
        &format!(
            "out=$(/bin/td-authd request-update /var/home/tester {id} 2>&1); \
             echo \"TD-UPDATE-REFUSED=$? $out\""
        ),
        |line| line.starts_with("TD-UPDATE-REFUSED="),
    )?;
    if answer.starts_with("TD-UPDATE-REFUSED=0 ") || !answer.contains(UPDATE_BACKING_OFF) {
        return Err(format!(
            "the backoff did not refuse a request within its window: {answer}"
        ));
    }
    println!(
        "[native-update] the cancelled request counted: the queue refused the next as backing off"
    );
    loop {
        let at = guest_time(guest)?;
        if at >= closes.saturating_add(EDGE) {
            return Ok(());
        }
        thread::sleep(
            Duration::from_secs(closes.saturating_add(EDGE) - at).min(Duration::from_secs(10)),
        );
    }
}

fn once(flag: &mut bool, matches: bool, action: &str) -> Result<()> {
    if *flag || !matches {
        return Err(format!("unexpected or duplicate {action}"));
    }
    *flag = true;
    Ok(())
}

#[derive(Default)]
struct FailureEvidence {
    selected: bool,
    consumed: bool,
    markers: std::collections::BTreeSet<&'static str>,
}

const FAILURE_MARKERS: &[&str] = &[
    shared::SYSTEM_ROOT_RO_MARKER,
    shared::SYSTEM_ETC_RO_MARKER,
    shared::SYSTEM_STATE_WRITABLE_MARKER,
    shared::SYSTEM_STATE_OWNER_MARKER,
    shared::SYSTEM_SHUTDOWN_MARKER,
];

impl FailureEvidence {
    fn observe(&mut self, line: &str, id: &str, remaining: u8) -> Result<()> {
        if line.starts_with("TD-BOOT-SELECTED-") {
            once(
                &mut self.selected,
                super::reports_marker(
                    line,
                    &format!("{} {id}", td_boot_protocol::SELECTED_CURRENT_MARKER),
                ),
                "failed-boot selection",
            )?;
        }
        if line.starts_with(td_boot_protocol::ATTEMPT_CONSUMED_MARKER) {
            once(
                &mut self.consumed,
                super::reports_marker(
                    line,
                    &format!(
                        "{} {id} remaining={remaining}",
                        td_boot_protocol::ATTEMPT_CONSUMED_MARKER
                    ),
                ),
                "failed-boot attempt",
            )?;
        }
        if line.starts_with(td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER)
            || super::reports_marker(line, shared::SYSTEM_BOOT_SUCCESS_MARKER)
            || super::reports_marker(line, shared::GREETER_MARKER)
            || line.contains("Kernel panic")
        {
            return Err(format!(
                "failed candidate unexpectedly reached health or fallback: {line}"
            ));
        }
        for &marker in FAILURE_MARKERS {
            if super::reports_marker(line, marker) {
                self.markers.insert(marker);
            }
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        if !self.selected || !self.consumed || self.markers.len() != FAILURE_MARKERS.len() {
            return Err(
                "failed boot lacks selection, durable attempt, root/state or shutdown evidence"
                    .into(),
            );
        }
        Ok(())
    }
}

#[derive(Default)]
struct RollbackEvidence {
    selected: bool,
    exhausted: bool,
}

impl RollbackEvidence {
    fn observe(&mut self, line: &str, failed: &str, previous: &str, first: bool) -> Result<()> {
        if line.starts_with("TD-BOOT-SELECTED-") {
            let marker = if first {
                td_boot_protocol::SELECTED_PREVIOUS_MARKER
            } else {
                td_boot_protocol::SELECTED_CURRENT_MARKER
            };
            once(
                &mut self.selected,
                super::reports_marker(line, &format!("{marker} {previous}")),
                "rollback selection",
            )?;
        }
        if line.starts_with(td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER) {
            once(
                &mut self.exhausted,
                first
                    && super::reports_marker(
                        line,
                        &format!(
                            "{} {failed} -> {previous}",
                            td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER
                        ),
                    ),
                "attempt exhaustion",
            )?;
        }
        if line.starts_with(td_boot_protocol::ATTEMPT_CONSUMED_MARKER)
            || line.contains("Kernel panic")
        {
            return Err(format!(
                "rollback boot consumed an attempt or panicked: {line}"
            ));
        }
        Ok(())
    }

    fn finish(&self, first: bool) -> Result<()> {
        if !self.selected || self.exhausted != first {
            return Err("rollback selection evidence is incomplete".into());
        }
        Ok(())
    }
}

/// Read from the same descriptor on which we exclude a td-vmm writer.
/// Never propagate the original's mode to the guest's writable copy.
fn copy_disk(
    admission: &Alloc,
    source: &Path,
    destination: &Path,
    deadline: Instant,
) -> Result<()> {
    use std::os::unix::fs::FileExt;
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(0o400000 | 0o4000)
        .open(source)
        .map_err(|e| error(admission, "open raw installation", e))?;
    input
        .try_lock_shared()
        .map_err(|e| error(admission, "lock stopped installation", e))?;
    let meta = input
        .metadata()
        .map_err(|e| error(admission, "inspect installation", e))?;
    if !meta.is_file() || meta.len() == 0 || !meta.len().is_multiple_of(512) {
        return Err("expected a nonempty sector-aligned raw installation".into());
    }
    let mut magic = [0u8; 4];
    input
        .read_exact_at(&mut magic, 0)
        .map_err(|e| error(admission, "read disk header", e))?;
    if &magic == b"QFI\xfb" {
        return Err("expected a raw installation, found qcow".into());
    }
    write_copy(admission, &input, meta.len(), destination, deadline)
}

fn write_copy(
    admission: &Alloc,
    input: impl Read,
    length: u64,
    destination: &Path,
    deadline: Instant,
) -> Result<()> {
    if Instant::now() >= deadline {
        return Err("installation copy deadline expired".into());
    }
    let output = private_file(destination)?;
    let result = (|| {
        let copied = crate::checks::vm_template::sparse::copy(
            input.take(length),
            &output,
            &mut [0; 64 * 1024],
            Some(deadline),
        )
        .map_err(|e| error(admission, "copy installation", e))?;
        if copied != length {
            return Err("short read copying installation".into());
        }
        output
            .sync_all()
            .map_err(|e| error(admission, "flush installation copy", e))
    })();
    if result.is_err() {
        let _ = fs::remove_file(destination);
    }
    result
}

fn initial_copy(
    admission: &Alloc,
    source: &Path,
    work: &Path,
    rollback: bool,
    deadline: Instant,
) -> Result<PathBuf> {
    let disk = fixture_path(
        admission,
        work,
        if rollback { "pending.raw" } else { "disk.raw" },
    )?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(work)
        .map_err(|e| error(admission, "create new oracle directory", e))?;
    if let Err(reason) = copy_disk(admission, source, &disk, deadline) {
        // Only remove the empty directory this call created.
        let _ = fs::remove_dir(work);
        return Err(reason);
    }
    Ok(disk)
}

fn fork_pending(admission: &Alloc, options: &mut Options, deadline: Instant) -> Result<PathBuf> {
    let healthy = fixture_path(admission, &options.work, "disk.raw")?;
    let rollback = fixture_path(admission, &options.work, "rollback.raw")?;
    copy_disk(admission, &options.disk, &healthy, deadline)?;
    copy_disk(admission, &options.disk, &rollback, deadline)?;
    options.disk = healthy;
    Ok(rollback)
}

fn verify_persistence(guest: &mut Guest, expected: &str, source: &str, token: &str) -> Result<()> {
    let cmdline = guest.scalar("cat /proc/cmdline", |line| kernel_id(line).is_some())?;
    if kernel_id(&cmdline) != Some(expected) {
        return Err("reboot selected a different deployment".into());
    }
    guest.command(&format!(
        "test \"$(cat /var/home/tester/{token})\" = {token}"
    ))?;
    guest.command("cd /var/home/tester/src/td")?;
    if guest.scalar("git hash-object td-update/src/main.rs", git_id)? != source {
        return Err("reboot changed the user's source edit".into());
    }
    Ok(())
}

/// td-update assembled this successor from the checkout holding the oracle's
/// uncommitted edit, as a `td-admin` job assembles a clean one, and the booted
/// system names that checkout's commit. Needs `verify_persistence`'s `cd`.
fn verify_build_reported(guest: &mut Guest) -> Result<()> {
    let head = guest.scalar("git rev-parse HEAD", git_id)?;
    guest
        .command(&format!(
            "test \"$(grep '^BUILD_ID=' /etc/os-release)\" = 'BUILD_ID=\"{head}+dirty\"'"
        ))
        .map_err(|error| {
            format!("the successor should name {head}+dirty in /etc/os-release: {error}")
        })?;
    Ok(())
}

fn rollback(
    admission: &Alloc,
    vmm: &Path,
    options: &Options,
    deadline: Instant,
    (initial, successor): (&str, &str),
    source: &str,
    token: &str,
) -> Result<()> {
    for attempt in 0..td_boot_protocol::DEFAULT_BOOT_ATTEMPTS {
        let pass = u64::from(attempt) + 3;
        let guest = native::Desktop::spawn(
            admission,
            vmm,
            options,
            pass,
            deadline,
            shared::BOOT_FAIL_TARGET_CMDLINE_TOKEN,
        )?;
        guest.failed_boot(
            successor,
            td_boot_protocol::DEFAULT_BOOT_ATTEMPTS - attempt - 1,
        )?;
        println!(
            "[native-update] failed successor boot {} consumed its durable attempt",
            attempt + 1
        );
    }
    for (offset, first) in [true, false].into_iter().enumerate() {
        let pass = u64::from(td_boot_protocol::DEFAULT_BOOT_ATTEMPTS) + 3 + offset as u64;
        let mut evidence = RollbackEvidence::default();
        let mut guest = native::Desktop::boot(
            admission,
            vmm,
            options,
            pass,
            deadline,
            native::Link::Isolated,
            |line| evidence.observe(line, successor, initial, first),
        )?;
        evidence.finish(first)?;
        verify_persistence(&mut guest, initial, source, token)?;
        if selector(&mut guest, "current")? != initial {
            return Err("automatic rollback did not persist current".into());
        }
        guest.finish_release()?;
    }
    println!("[native-update] automatic rollback and its next boot preserved user state");
    Ok(())
}

/// Resolve the operator's monitor before creating an update fixture or copying a disk.
pub(crate) fn monitor<'a>(admission: &Alloc, vmm: &'a str) -> Result<std::borrow::Cow<'a, Path>> {
    use std::borrow::Cow;
    let unavailable =
        || crate::check_runner::command_diagnostic(admission, &["cannot execute TD-VMM: ", vmm]);
    if vmm.contains('/') {
        let path = Path::new(vmm);
        if !crate::check_runner::is_executable(path) {
            return Err(unavailable());
        }
        Ok(Cow::Borrowed(path))
    } else {
        let resolved = super::find_host_tool(vmm).ok_or_else(unavailable)?;
        Ok(Cow::Owned(PathBuf::from(resolved)))
    }
}

pub(crate) fn run_cli(admission: &Alloc, args: &[String]) -> Result<()> {
    let (vmm, mut options, check_rollback) = options(args)?;
    crate::checks::native_boot::require_native_kvm(admission)?;
    let monitor = monitor(admission, vmm)?;
    let vmm = monitor.as_ref();
    let name = options
        .work
        .file_name()
        .ok_or("oracle work directory has no final name")?;
    let parent = options
        .work
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = parent
        .canonicalize()
        .map_err(|e| format!("resolve oracle parent: {e}"))?;
    options.work = parent.join(name);
    let deadline = Instant::now()
        .checked_add(options.timeout)
        .ok_or("oracle deadline overflow")?;
    options.disk = initial_copy(
        admission,
        &options.disk,
        &options.work,
        check_rollback,
        deadline,
    )?;
    let mut nonce = [0u8; 8];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut nonce))
        .map_err(|e| format!("read fixture nonce: {e}"))?;
    let nonce = nonce
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let token = format!("td-update-oracle-{nonce}");
    let mut guest = native::Desktop::boot(
        admission,
        vmm,
        &options,
        1,
        deadline,
        native::Link::User,
        |_| Ok(()),
    )?;
    println!("[native-update] waiting for the guest source checkout");
    let source_wait = Instant::now();
    guest.wait_for_source()?;
    println!(
        "[native-update] guest source checkout ready after {}s",
        source_wait.elapsed().as_secs()
    );
    guest.command("cd /var/home/tester/src/td && test -L update")?;
    let initial = selector(&mut guest, "current")?;
    let previous = selector(&mut guest, "previous")?;
    // A unique HELP marker in the private copy distinguishes a real build.
    guest.command(&format!("test \"$(grep -c '^const HELP: ' td-update/src/main.rs)\" = 1 && sed '/^const HELP: /s/usage: td-update/usage: {token}/' td-update/src/main.rs > td-update/src/main.rs.oracle && mv td-update/src/main.rs.oracle td-update/src/main.rs"))?;
    guest.command(&format!(
        "printf '%s\\n' {token} > /var/home/tester/{token}"
    ))?;
    let source = guest.scalar("git hash-object td-update/src/main.rs", git_id)?;
    println!("[native-update] building successor from the guest checkout");
    let successor = guest.update_ready(1)?;
    let admitted = guest_time(&mut guest)?;
    if initial == successor {
        return Err("native update did not produce a distinct deployment".into());
    }
    // A letter pressed first ends the first attempt: it must end
    // unsuccessful, leave both selectors, and keep its backoff count,
    // which only a commit clears and the refusal below needs.
    let capture = options.work.join("cancel.ppm");
    guest.prompt(&successor, &capture)?;
    println!("[native-update] prompt names {successor}, asking for Enter");
    guest.decline()?;
    guest.update_done(1, false)?;
    if selector(&mut guest, "current")? != initial || selector(&mut guest, "previous")? != previous
    {
        return Err("a letter pressed first changed the deployment selectors".into());
    }
    update_backoff(&mut guest, &successor, admitted)?;
    println!(
        "[native-update] a letter pressed first installed nothing; the ended request kept both \
         selectors and the backoff count; requesting installation"
    );
    if guest.update_ready(2)? != successor {
        return Err("unchanged checkout produced a different deployment".into());
    }
    guest.prompt(&successor, &options.work.join("install.ppm"))?;
    println!("[native-update] approving with Enter");
    guest.approve()?;
    guest.update_done(2, true)?;
    if selector(&mut guest, "current")? != successor || selector(&mut guest, "previous")? != initial
    {
        return Err("installation did not publish the expected current/previous pair".into());
    }
    guest.finish_release()?;
    let recovery = if check_rollback {
        Some(fork_pending(admission, &mut options, deadline)?)
    } else {
        None
    };
    let mut guest = native::Desktop::boot(
        admission,
        vmm,
        &options,
        2,
        deadline,
        native::Link::Isolated,
        |_| Ok(()),
    )?;
    verify_persistence(&mut guest, &successor, &source, &token)?;
    verify_build_reported(&mut guest)?;
    guest.command(&format!("/bin/td-update --help | grep -q {token}"))?;
    guest.finish_release()?;
    if let Some(disk) = recovery {
        options.disk = disk;
        rollback(
            admission,
            vmm,
            &options,
            deadline,
            (&initial, &successor),
            &source,
            &token,
        )?;
    }
    let report = format!("initial={initial}\nsuccessor={successor}\nsource={source}\nletter_preserved_selectors=true\nbackoff_refused_within_window=true\nphysical_prompt_verified=true\nother_key_ended=true\nenter_installed=true\ninstalled_and_booted=true\nuser_data_preserved=true\nautomatic_rollback_verified={check_rollback}\naccelerator=kvm\n");
    private_file(&options.work.join("result.txt"))?
        .write_all(report.as_bytes())
        .map_err(|e| format!("write oracle result: {e}"))?;
    println!("[native-update] PASS: native build, a letter ending the request, backoff, Enter-approved installation, reboot and persistence");
    Ok(())
}

// Printable ASCII from the shared pinned Unifont PSF2 face.
// See td-widgets/assets/PROVENANCE. The test below binds these pixels
// and their Unicode mapping to that face.
const ASCII_HEX: &str = "000000000000000000000000000000000000000008080808080808000808000000002222222200000000000000000000000000001212127e24247e484848000000000000083e4948380e09493e08000000000000314a4a340808162929460000000000001c222214182945424639000000000808080800000000000000000000000000040808101010101010080804000000002010100808080808081010200000000000000008492a1c2a49080000000000000000000808087f080808000000000000000000000000000000180808100000000000000000003c000000000000000000000000000000000000181800000000000002020408081010204040000000000000182442464a52624224180000000000000818280808080808083e0000000000003c4242020c102040407e0000000000003c4242021c020242423c000000000000040c142444447e0404040000000000007e4040407c020202423c0000000000001c2040407c424242423c0000000000007e0202040404080808080000000000003c4242423c424242423c0000000000003c4242423e02020204380000000000000000181800000018180000000000000000001818000000180808100000000000000204081020100804020000000000000000007e0000007e0000000000000000004020100804081020400000000000003c4242020408080008080000000000001c224a565252524e201e00000000000018242442427e424242420000000000007c4242427c424242427c0000000000003c42424040404042423c000000000000784442424242424244780000000000007e4040407c404040407e0000000000007e4040407c40404040400000000000003c424240404e4242463a000000000000424242427e42424242420000000000003e08080808080808083e0000000000001f040404040404444438000000000000424448506060504844420000000000004040404040404040407e000000000000424266665a5a4242424200000000000042626252524a4a4646420000000000003c42424242424242423c0000000000007c4242427c40404040400000000000003c4242424242425a663c0300000000007c4242427c48444442420000000000003c424240300c0242423c0000000000007f0808080808080808080000000000004242424242424242423c00000000000041414122222214140808000000000000424242425a5a6666424200000000000042422424181824244242000000000000414122221408080808080000000000007e02020408102040407e00000000000e080808080808080808080e0000000000404020101008080402020000000000701010101010101010101070000000182442000000000000000000000000000000000000000000000000007f00002010080000000000000000000000000000000000003c42023e4242463a00000000004040405c6242424242625c00000000000000003c4240404040423c00000000000202023a4642424242463a00000000000000003c42427e4040423c00000000000c1010107c10101010101000000000000000023a44444438203c42423c0000004040405c624242424242420000000000080800180808080808083e00000000000404000c04040404040404483000000040404044485060504844420000000000180808080808080808083e0000000000000000764949494949494900000000000000005c6242424242424200000000000000003c4242424242423c00000000000000005c6242424242625c40400000000000003a4642424242463a02020000000000005c6242404040404000000000000000003c4240300c02423c0000000000001010107c10101010100c0000000000000000424242424242463a00000000000000004242422424241818000000000000000041494949494949360000000000000000424224181824424200000000000000004242424242261a02023c0000000000007e0204081020407e00000000000c10100808102010080810100c000008080808080808080808080808080000003008081010080408101008083000000031494600000000000000000000";

#[cfg(test)]
fn read_capture(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(1280 * 800 * 3 + 128).read_to_end(&mut bytes))
        .map_err(|e| format!("read display capture {}: {e}", path.display()))?;
    Ok(bytes)
}

pub(super) fn ppm(bytes: &[u8]) -> Result<&[u8]> {
    let body = bytes
        .strip_prefix(b"P6\n1280 800\n255\n")
        .ok_or("expected a 1280x800 RGB PPM screenshot")?;
    if body.len() != 1280 * 800 * 3 {
        return Err("truncated or oversized PPM screenshot".into());
    }
    Ok(body)
}

pub(super) fn ascii_pixel(character: u8, x: usize, y: usize) -> Result<bool> {
    if !(32..=126).contains(&character) || x >= 8 || y >= 16 {
        return Err("unsupported prompt glyph".into());
    }
    let offset = (usize::from(character - 32) * 16 + y) * 2;
    let text = ASCII_HEX
        .get(offset..offset + 2)
        .ok_or("missing ASCII bitmap")?;
    let row = u8::from_str_radix(text, 16).map_err(|_| "invalid ASCII bitmap")?;
    Ok(row & (0x80 >> x) != 0)
}

pub(super) fn row_matches(pixels: &[u8], top: usize, text: &str) -> Result<bool> {
    if text.len() > 77 || top + 32 > 800 {
        return Err("prompt row does not fit the display".into());
    }
    for y in 0..32 {
        for x in 0usize..1280 {
            let on = if let Some(column) = x.checked_sub(24) {
                match text.as_bytes().get(column / 16) {
                    Some(character) => ascii_pixel(*character, column % 16 / 2, y / 2)?,
                    None => false,
                }
            } else {
                false
            };
            let expected: &[u8] = if on { &[255, 255, 255] } else { &[24, 32, 40] };
            let offset = ((top + y) * 1280 + x) * 3;
            if pixels.get(offset..offset + 3) != Some(expected) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

// The attention menu uses the small chrome face; consent uses Unifont.
// Rows are space, colon, A through Z, hyphen and plus, then 0 through 9.
const MENU_GLYPHS: &[[u8; 7]] = &[
    [0, 0, 0, 0, 0, 0, 0],
    [0, 4, 4, 0, 4, 4, 0],
    [14, 17, 17, 31, 17, 17, 17],
    [30, 17, 17, 30, 17, 17, 30],
    [14, 17, 16, 16, 16, 17, 14],
    [30, 17, 17, 17, 17, 17, 30],
    [31, 16, 16, 30, 16, 16, 31],
    [31, 16, 16, 30, 16, 16, 16],
    [14, 17, 16, 23, 17, 17, 15],
    [17, 17, 17, 31, 17, 17, 17],
    [14, 4, 4, 4, 4, 4, 14],
    [7, 2, 2, 2, 18, 18, 12],
    [17, 18, 20, 24, 20, 18, 17],
    [16, 16, 16, 16, 16, 16, 31],
    [17, 27, 21, 21, 17, 17, 17],
    [17, 25, 21, 19, 17, 17, 17],
    [14, 17, 17, 17, 17, 17, 14],
    [30, 17, 17, 30, 16, 16, 16],
    [14, 17, 17, 17, 21, 18, 13],
    [30, 17, 17, 30, 20, 18, 17],
    [15, 16, 16, 14, 1, 1, 30],
    [31, 4, 4, 4, 4, 4, 4],
    [17, 17, 17, 17, 17, 17, 14],
    [17, 17, 17, 17, 17, 10, 4],
    [17, 17, 17, 21, 21, 21, 10],
    [17, 17, 10, 4, 10, 17, 17],
    [17, 17, 10, 4, 4, 4, 4],
    [31, 1, 2, 4, 8, 16, 31],
    [0, 0, 0, 31, 0, 0, 0],
    [0, 4, 4, 31, 4, 4, 0],
    [14, 17, 19, 21, 25, 17, 14],
    [4, 12, 4, 4, 4, 4, 14],
    [14, 17, 1, 2, 4, 8, 31],
    [30, 1, 1, 14, 1, 1, 30],
    [2, 6, 10, 18, 31, 2, 2],
    [31, 16, 16, 30, 1, 1, 30],
    [14, 16, 16, 30, 17, 17, 14],
    [31, 1, 2, 4, 8, 8, 8],
    [14, 17, 17, 14, 17, 17, 14],
    [14, 17, 17, 15, 1, 1, 14],
    [1, 2, 2, 4, 8, 8, 16],
];

/// The chrome face's rows for `character`, top first, five bits each.
fn chrome_glyph(character: u8) -> Result<&'static [u8; 7]> {
    let index = match character {
        b' ' => 0,
        b':' => 1,
        b'A'..=b'Z' => usize::from(character - b'A') + 2,
        b'-' => 28,
        b'+' => 29,
        b'/' => 40,
        b'0'..=b'9' => usize::from(character - b'0') + 30,
        _ => return Err("unsupported chrome glyph".into()),
    };
    MENU_GLYPHS
        .get(index)
        .ok_or_else(|| "missing chrome glyph".to_string())
}

/// The menu's selections: the first at 312, 36 apart, as many as the
/// fullest menu has with its Escape row. Rows that do not apply are not
/// drawn, so those below them move up (td-compositor/DESIGN.md, "The
/// menu's rows").
const MENU_SLOTS: usize = 12;

fn menu_top(slot: usize) -> usize {
    312 + slot * 36
}

/// The selection slot showing exactly `text`, if any.
pub(super) fn menu_slot(pixels: &[u8], text: &str) -> Result<Option<usize>> {
    for slot in 0..MENU_SLOTS {
        if menu_row_matches(pixels, menu_top(slot), text)? {
            return Ok(Some(slot));
        }
    }
    Ok(None)
}

pub(super) fn menu_row_matches(pixels: &[u8], top: usize, text: &str) -> Result<bool> {
    row_span_matches(pixels, top, text, 1280)
}

/// `menu_row_matches` over only the cells `text` occupies, for a row
/// whose remainder the caller does not pin.
pub(super) fn menu_row_starts_with(pixels: &[u8], top: usize, text: &str) -> Result<bool> {
    row_span_matches(pixels, top, text, 24 + 12 * text.len())
}

fn row_span_matches(pixels: &[u8], top: usize, text: &str, width: usize) -> Result<bool> {
    if text.len() > 102 || top > 800 - 14 {
        return Err("menu row does not fit the display".into());
    }
    for y in 0..14 {
        for x in 0usize..width.min(1280) {
            let on = if let Some(column) = x.checked_sub(24) {
                match text.as_bytes().get(column / 12) {
                    Some(character) if column % 12 < 10 => {
                        let bits = chrome_glyph(*character)?
                            .get(y / 2)
                            .ok_or("missing menu glyph row")?;
                        bits & (1 << (4 - column % 12 / 2)) != 0
                    }
                    _ => false,
                }
            } else {
                false
            };
            let expected: &[u8] = if on { &[255, 255, 255] } else { &[24, 32, 40] };
            let offset = ((top + y) * 1280 + x) * 3;
            if pixels.get(offset..offset + 3) != Some(expected) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The status bar's band and colours (td-compositor/src/bar.rs) and its text
/// (td-compositor/src/text.rs): one row of 8x16 cells 4 pixels down a 24-pixel
/// band, each character the pinned outline face fitted to its cell and
/// clipped to it, coverage blended from the background toward the ink, and a
/// character the face lacks Unifont's cell in ink. The colours are the
/// compositor's BGRX constants as they scan out.
const BAR_HEIGHT: usize = 24;
const BAR_TEXT_TOP: usize = 4;
const BAR_CELL_WIDTH: usize = 8;
const BAR_CELL_HEIGHT: usize = 16;
const BAR_INK: [u8; 3] = [0xe0, 0xc8, 0xd0];
const BAR_BACKGROUND: [u8; 3] = [0x20, 0x14, 0x18];

/// The recipe whose face the image's compositor draws its chrome in.
const FACE_RECIPE: &str = "jetbrains-mono-nerd-font";

/// That recipe's face files, built where they are not yet.
pub(super) fn chrome_face(runner: &crate::check_runner::RecipeCheckRunner) -> Result<PathBuf> {
    runner.prepare_recipe_target(FACE_RECIPE)?;
    let out = runner.build_plan(FACE_RECIPE)?;
    Ok(runner
        .ladder_out_from(&out, FACE_RECIPE)?
        .join(td_recipe::catalog::outline_face::DIR))
}

/// Part of the status bar's line as the compositor draws it: the band's
/// rows across `width` columns, and the last column anything marks.
pub(super) struct BarText {
    width: usize,
    pixels: Vec<[u8; 3]>,
    last: usize,
}

impl BarText {
    /// `text` drawn as the bar draws it, in the regular style of `face`.
    pub(super) fn installed(face: &Path, text: &str) -> Result<Self> {
        Self::render(
            crate::face_file::read(face, crate::face_file::REGULAR)?,
            text,
        )
    }

    /// `text` drawn as the bar draws it, in the face whose regular style is
    /// `regular`.
    fn render(regular: Vec<u8>, text: &str) -> Result<Self> {
        let mut face = Face::fit(regular.into(), None, BAR_CELL_WIDTH, BAR_CELL_HEIGHT)
            .map_err(|error| format!("bar face: {error}"))?;
        let unifont = crate::font::pinned()?;
        let width = text
            .chars()
            .count()
            .checked_mul(BAR_CELL_WIDTH)
            .ok_or("bar text is too long")?;
        let mut pixels = vec![BAR_BACKGROUND; width * BAR_HEIGHT];
        for (column, character) in text.chars().enumerate() {
            let left = column * BAR_CELL_WIDTH;
            let cell = face.cell();
            // Each glyph is clipped to its own cell, as the compositor clips.
            let mut put = |x: i64, y: i64, color: [u8; 3]| {
                let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else {
                    return;
                };
                if (left..left + BAR_CELL_WIDTH).contains(&x)
                    && (BAR_TEXT_TOP..BAR_TEXT_TOP + BAR_CELL_HEIGHT).contains(&y)
                {
                    if let Some(pixel) = pixels.get_mut(y * width + x) {
                        *pixel = color;
                    }
                }
            };
            match face.glyph(Style::Regular, character) {
                Slot::Blank => {}
                Slot::Placed(entry) => {
                    let page = face.atlas().page();
                    let pen = i64::try_from(left + cell.pen).map_err(|_| "bar pen")?;
                    let baseline =
                        i64::try_from(BAR_TEXT_TOP + cell.baseline).map_err(|_| "bar baseline")?;
                    for row in 0..entry.height {
                        for col in 0..entry.width {
                            let alpha = page
                                .get((entry.y + row) * PAGE_WIDTH + entry.x + col)
                                .copied()
                                .unwrap_or(0);
                            if alpha == 0 {
                                continue;
                            }
                            let x = pen + i64::from(entry.left) + i64::try_from(col).unwrap_or(0);
                            let y =
                                baseline - i64::from(entry.top) + i64::try_from(row).unwrap_or(0);
                            put(x, y, mix(BAR_BACKGROUND, BAR_INK, alpha));
                        }
                    }
                }
                Slot::Missing => {
                    let index = unifont.index(character);
                    for row in 0..unifont.height().min(BAR_CELL_HEIGHT) {
                        for col in 0..unifont.width().min(BAR_CELL_WIDTH) {
                            if unifont.pixel(index, col, row) {
                                let x = i64::try_from(left + col).map_err(|_| "bar column")?;
                                let y = i64::try_from(BAR_TEXT_TOP + row).map_err(|_| "bar row")?;
                                put(x, y, BAR_INK);
                            }
                        }
                    }
                }
            }
        }
        let last = (0..width)
            .rev()
            .find(|&x| (0..BAR_HEIGHT).any(|y| pixels.get(y * width + x) != Some(&BAR_BACKGROUND)))
            .ok_or("the bar text marks nothing")?;
        Ok(Self {
            width,
            pixels,
            last,
        })
    }

    /// Whether the status bar's line in a 1280x800 RGB capture ends with
    /// this text: the bar's last mark is the text's last, and every pixel
    /// from the text's first cell to the screen's right edge, across the
    /// band, is exactly as drawn here, with nothing after it.
    pub(super) fn ends(&self, pixels: &[u8]) -> Result<bool> {
        let pixel = |x: usize, y: usize| pixels.get((y * 1280 + x) * 3..(y * 1280 + x) * 3 + 3);
        if pixels.len() != 1280 * 800 * 3 {
            return Err("expected a 1280x800 RGB capture".into());
        }
        let Some(end) = (0..1280usize)
            .rev()
            .find(|&x| (0..BAR_HEIGHT).any(|y| pixel(x, y) != Some(&BAR_BACKGROUND[..])))
        else {
            return Ok(false);
        };
        let Some(start) = end.checked_sub(self.last) else {
            return Ok(false);
        };
        for y in 0..BAR_HEIGHT {
            for x in start..1280 {
                let column = x - start;
                let expected = if column < self.width {
                    self.pixels
                        .get(y * self.width + column)
                        .ok_or("bar text pixel out of range")?
                } else {
                    &BAR_BACKGROUND
                };
                if pixel(x, y) != Some(&expected[..]) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Whether the status bar's line in a 1280x800 RGB capture shows this
    /// text anywhere, every pixel across the band as drawn here.
    pub(super) fn shown(&self, pixels: &[u8]) -> Result<bool> {
        if pixels.len() != 1280 * 800 * 3 {
            return Err("expected a 1280x800 RGB capture".into());
        }
        Ok((0..=1280usize.saturating_sub(self.width)).any(|left| {
            self.pixels
                .chunks_exact(self.width)
                .enumerate()
                .all(|(y, row)| {
                    row.iter().enumerate().all(|(x, expected)| {
                        let at = (y * 1280 + left + x) * 3;
                        pixels.get(at..at + 3) == Some(&expected[..])
                    })
                })
        }))
    }
}

/// `from` moved toward `to` by `alpha` of 255 in each channel, rounded, as
/// the compositor's chrome text blends.
pub(super) fn mix(from: [u8; 3], to: [u8; 3], alpha: u8) -> [u8; 3] {
    let alpha = u16::from(alpha);
    let mut color = [0; 3];
    for ((out, from), to) in color.iter_mut().zip(from).zip(to) {
        let mixed = (u16::from(from) * (255 - alpha) + u16::from(to) * alpha + 127) / 255;
        *out = u8::try_from(mixed).unwrap_or(u8::MAX);
    }
    color
}

#[cfg(test)]
fn menu_matches(bytes: &[u8]) -> Result<bool> {
    menu_pixels_match(ppm(bytes)?)
}

/// Whether a capture's pixels are the attention menu: its title and its
/// first row, which every menu draws. The conditional rows below it are
/// a worker turn behind root, and their keys ask root whether or not
/// they are drawn (td-compositor/DESIGN.md, "The menu's rows"), so no
/// caller waits on one.
pub(super) fn menu_pixels_match(pixels: &[u8]) -> Result<bool> {
    Ok(menu_row_matches(pixels, 276, "TD SECURE ATTENTION")?
        && menu_row_matches(pixels, menu_top(0), "U: UPDATE FROM TRUSTED MAIN")?)
}

/// Whether a capture's pixels are the trusted installation prompt for
/// deployment `id`, asking for Enter.
pub(super) fn prompt_pixels_match(pixels: &[u8], id: &str) -> Result<bool> {
    install_prompt_shown(pixels, id)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn failure_lines(id: &str) -> Vec<String> {
        let mut lines: Vec<String> = FAILURE_MARKERS.iter().map(|m| m.to_string()).collect();
        lines.push(format!(
            "{} {id}",
            td_boot_protocol::SELECTED_CURRENT_MARKER
        ));
        lines.push(format!(
            "{} {id} remaining=1",
            td_boot_protocol::ATTEMPT_CONSUMED_MARKER
        ));
        lines
    }

    #[test]
    fn failed_boot_requires_complete_evidence_and_refuses_success_or_wrong_attempts() {
        let id = "a".repeat(64);
        let lines = failure_lines(&id);
        let mut good = FailureEvidence::default();
        for line in &lines {
            good.observe(line, &id, 1).unwrap();
        }
        good.finish().unwrap();
        for omitted in 0..lines.len() {
            let mut evidence = FailureEvidence::default();
            for (index, line) in lines.iter().enumerate() {
                if index != omitted {
                    evidence.observe(line, &id, 1).unwrap();
                }
            }
            assert!(evidence.finish().is_err());
        }
        for line in [
            shared::SYSTEM_BOOT_SUCCESS_MARKER.to_string(),
            "TD-GREETER-OK".into(),
            "Kernel panic - not syncing".into(),
            format!(
                "{} {id} remaining=2",
                td_boot_protocol::ATTEMPT_CONSUMED_MARKER
            ),
            format!(
                "{} {}",
                td_boot_protocol::SELECTED_CURRENT_MARKER,
                "b".repeat(64)
            ),
            format!("{} {id}", td_boot_protocol::SELECTED_PREVIOUS_MARKER),
            td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER.into(),
        ] {
            assert!(
                FailureEvidence::default().observe(&line, &id, 1).is_err(),
                "{line}"
            );
        }
        assert!(good
            .observe(
                &format!(
                    "{} {id} remaining=1",
                    td_boot_protocol::ATTEMPT_CONSUMED_MARKER
                ),
                &id,
                1
            )
            .is_err());
    }

    #[test]
    fn rollback_requires_exact_exhaustion_then_attempt_free_persisted_current() {
        let failed = "a".repeat(64);
        let previous = "b".repeat(64);
        for first in [true, false] {
            let mut evidence = RollbackEvidence::default();
            assert!(evidence.finish(first).is_err());
            let marker = if first {
                td_boot_protocol::SELECTED_PREVIOUS_MARKER
            } else {
                td_boot_protocol::SELECTED_CURRENT_MARKER
            };
            evidence
                .observe(&format!("{marker} {previous}"), &failed, &previous, first)
                .unwrap();
            if first {
                assert!(evidence.finish(first).is_err());
                evidence
                    .observe(
                        &format!(
                            "{} {failed} -> {previous}",
                            td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER
                        ),
                        &failed,
                        &previous,
                        first,
                    )
                    .unwrap();
            }
            evidence.finish(first).unwrap();
            assert!(evidence
                .observe(&format!("{marker} {previous}"), &failed, &previous, first)
                .is_err());
            assert!(RollbackEvidence::default()
                .observe(&format!("{marker} {failed}"), &failed, &previous, first)
                .is_err());
            assert!(RollbackEvidence::default()
                .observe(
                    td_boot_protocol::ATTEMPT_CONSUMED_MARKER,
                    &failed,
                    &previous,
                    first
                )
                .is_err());
        }
        assert!(RollbackEvidence::default()
            .observe(
                &format!(
                    "{} {failed} -> {previous}",
                    td_boot_protocol::ATTEMPTS_EXHAUSTED_MARKER
                ),
                &failed,
                &previous,
                false
            )
            .is_err());
    }

    #[test]
    fn ascii_oracle_matches_the_pinned_face_and_unicode_table() {
        let source = include_str!("../../../../../../td-widgets/src/font_data.rs");
        let face = source
            .lines()
            .find_map(|line| {
                line.strip_prefix("pub const UNIFONT_HEX: &str = \"")?
                    .strip_suffix("\";")
            })
            .unwrap();
        assert!(
            face.starts_with("72b54a86000000002000000001000000c1500000100000001000000008000000")
        );
        assert_eq!(face.get(64..64 + 95 * 32), Some(ASCII_HEX));
        let unicode = (32 + 20673 * 16) * 2;
        let expected = (32..=126)
            .map(|code| format!("{code:02x}ff"))
            .collect::<String>();
        assert_eq!(
            face.get(unicode..unicode + expected.len()),
            Some(expected.as_str())
        );
    }

    /// The installation prompt as td-authd renders tag 5 and the
    /// compositor centres it with its time line.
    fn install_rows(id: &str) -> Vec<(usize, String)> {
        [
            "TD SECURE ATTENTION".to_string(),
            "SESSION USER 1000".into(),
            "INSTALL BUILT SYSTEM".into(),
            format!("DEPLOYMENT: {id}"),
            "PREVIOUS SYSTEM KEPT FOR ROLLBACK".into(),
            "RESTART REQUIRED TO USE THIS SYSTEM".into(),
            APPROVE_ROW.into(),
            "ESC: CANCEL".into(),
            "TIME LEFT WHEN SHOWN: 120 S".into(),
        ]
        .into_iter()
        .enumerate()
        .map(|(row, text)| (224 + row * 40, text))
        .collect()
    }

    #[test]
    fn secure_attention_menu_uses_its_captured_small_chrome_font() {
        let chrome = include_str!("../../../../../../td-compositor/src/ui.rs");
        let mut pixels = [24, 32, 40].repeat(1280 * 800);
        // These complete row hashes came from the failed native menu capture.
        // The rest of that final capture was truncated at its deadline.
        for (top, text, captured) in [
            (
                276,
                "TD SECURE ATTENTION",
                Some("397854906d2ca6aee82037ec663f1339a0a2b29569e813eab7252652b6063bed"),
            ),
            // The menu's first row, which every menu draws.
            (312, "U: UPDATE FROM TRUSTED MAIN", None),
            (
                420,
                "I: REVIEW PENDING SYSTEM INSTALLATION",
                Some("aa378e2216f5d66058da6da5b203f0e4c3da804f3bd82dec032dbe542ab9ecf9"),
            ),
        ] {
            for (column, character) in text.chars().enumerate() {
                let prefix = format!("b'{character}' => [");
                let rows = chrome
                    .lines()
                    .find_map(|line| line.trim().strip_prefix(&prefix)?.strip_suffix("],"))
                    .unwrap();
                for (y, bits) in rows
                    .split(',')
                    .map(|row| row.trim().parse::<u8>().unwrap())
                    .enumerate()
                {
                    for x in 0..5 {
                        if bits & (1 << (4 - x)) == 0 {
                            continue;
                        }
                        for dy in 0..2 {
                            for dx in 0..2 {
                                let offset =
                                    ((top + y * 2 + dy) * 1280 + 24 + column * 12 + x * 2 + dx) * 3;
                                pixels[offset..offset + 3].fill(255);
                            }
                        }
                    }
                }
            }
            if let Some(captured) = captured {
                assert_eq!(
                    td_engine::sha256::hex_digest(&pixels[top * 3840..(top + 14) * 3840]),
                    captured
                );
            }
        }
        let mut bytes = b"P6\n1280 800\n255\n".to_vec();
        bytes.extend_from_slice(&pixels);
        assert!(menu_matches(&bytes).unwrap());
        assert_eq!(
            menu_slot(&pixels, "I: REVIEW PENDING SYSTEM INSTALLATION").unwrap(),
            Some(3)
        );
        assert_eq!(menu_slot(&pixels, "K: LOGIN KEYS").unwrap(), None);
        // The menu is up with no `I` row, as on a guest where nothing
        // waits to install; not without its first row.
        let header = b"P6\n1280 800\n255\n".len();
        bytes[header + 420 * 3840..header + 434 * 3840].fill(0);
        assert!(menu_matches(&bytes).unwrap());
        bytes[header + 312 * 3840..header + 326 * 3840].fill(0);
        assert!(!menu_matches(&bytes).unwrap());
    }

    /// Every chrome glyph the oracles draw is the compositor's own.
    #[test]
    fn chrome_glyphs_are_the_compositors() {
        let chrome = include_str!("../../../../../../td-compositor/src/ui.rs");
        for character in b" :ABCDEFGHIJKLMNOPQRSTUVWXYZ-+0123456789/" {
            let rows = chrome_glyph(*character).unwrap();
            let line = format!(
                "b'{}' => [{}],",
                char::from(*character),
                rows.map(|row| row.to_string()).join(", ")
            );
            assert!(chrome.contains(&line), "{line}");
        }
        assert!(chrome_glyph(b'a').is_err());
        assert!(chrome_glyph(b'.').is_err());
        assert!(chrome.contains("pub(crate) const GLYPH_ADVANCE: usize = 6;"));
        assert!(chrome.contains("pub(crate) const GLYPH_WIDTH: usize = 5;"));
    }

    /// The bar oracle's band, cell, colours and blend are the compositor's.
    #[test]
    fn the_bar_text_is_the_compositors() {
        let bar = include_str!("../../../../../../td-compositor/src/bar.rs");
        for line in [
            "pub const BAR_HEIGHT: usize = 24;",
            "const TEXT_TOP: usize = (BAR_HEIGHT - CELL_HEIGHT) / 2;",
            "pub(crate) const BACKGROUND: [u8; 4] = [0x18, 0x14, 0x20, 0];",
            "pub(crate) const INK: [u8; 4] = [0xd0, 0xc8, 0xe0, 0];",
            // The band is the screen's top, and the line is drawn in it at
            // the text row, in ink on the background, after the cells.
            "let bar = (0, 0, width, BAR_HEIGHT);",
            "        (text_left, TEXT_TOP),\n        text,\n        (INK, BACKGROUND),\n",
        ] {
            assert!(bar.contains(line), "{line}");
        }
        let mut fields = bar
            .split_once("impl std::fmt::Display for StatusFields")
            .unwrap()
            .1;
        for label in [
            r#""NET ""#,
            r#""LOAD {}."#,
            r#""TEMP {}{GAP}""#,
            r#""MEM {}/{}{GAP}""#,
            r#""FREE {}{GAP}""#,
            r#""UP {}{GAP}""#,
            "AudioField(readings.audio), self.clock",
        ] {
            fields = fields
                .split_once(label)
                .unwrap_or_else(|| panic!("missing or misplaced bar field {label}"))
                .1;
        }
        let text = include_str!("../../../../../../td-compositor/src/text.rs");
        for line in [
            "pub(crate) const CELL_WIDTH: usize = 8;",
            "pub(crate) const CELL_HEIGHT: usize = 16;",
            "Face::fit(regular, None, CELL_WIDTH, CELL_HEIGHT)",
            "let slot = face.glyph(Style::Regular, character);",
            "let cell = crate::ui::intersect((left, y, CELL_WIDTH, CELL_HEIGHT), clip);",
            "target.blend(page, entry, pen, ink, ground);",
            "Some((Slot::Missing, _)) | None => target.bitmap(character, (left, y), ink),",
            "self.put(x, y, mix(ground, ink, alpha));",
            "(u16::from(*from) * (255 - alpha) + u16::from(*to) * alpha + 127) / 255",
        ] {
            assert!(text.contains(line), "{line}");
        }
        assert_eq!(BAR_TEXT_TOP, (BAR_HEIGHT - BAR_CELL_HEIGHT) / 2);
        assert_eq!((BAR_CELL_WIDTH, BAR_CELL_HEIGHT), (8, 16));
        // The image's face is the one the compositor reads.
        let system = include_str!("../../../../../../recipes/src/recipes/system-x86-64.rs");
        assert!(
            system.contains("\"{in:jetbrains-mono-nerd-font}/share/fonts/jetbrains-mono-nerd\"")
        );
        assert_eq!(crate::face_file::DIR, "/etc/fonts/jetbrains-mono-nerd");
        assert_eq!(
            td_recipe::catalog::outline_face::DIR,
            "share/fonts/jetbrains-mono-nerd"
        );
    }

    /// A face with only a square for `0` and an empty space: what the face
    /// has is its coverage, anything else Unifont's cell.
    fn square_face() -> Vec<u8> {
        use crate::test_fonts::{square, Builder, Glyph, Segment};
        let mut builder = Builder::new(vec![
            Glyph::Empty,
            Glyph::Simple(vec![square(50, 0, 400)]),
            Glyph::Empty,
        ]);
        let map = |scalar: char, glyph: u16| {
            let code = u32::from(scalar) as u16;
            Segment::Delta(code, code, glyph.wrapping_sub(code))
        };
        builder.format4 = vec![map(' ', 2), map('0', 1)];
        builder.advance = Some(500);
        builder.font()
    }

    /// Each character is drawn in its own cell, clipped to it: the face's
    /// coverage blended toward the ink, Unifont's cell in ink otherwise.
    #[test]
    fn the_bar_text_draws_the_face_and_unifont_in_their_cells() {
        let drawn = BarText::render(square_face(), " 0U").unwrap();
        assert_eq!(drawn.width, 24);
        let at = |x: usize, y: usize| drawn.pixels[y * 24 + x];
        // The space marks nothing; the band outside the cell row is clear.
        for y in 0..BAR_HEIGHT {
            for x in 0..8 {
                assert_eq!(at(x, y), BAR_BACKGROUND);
            }
            if !(BAR_TEXT_TOP..BAR_TEXT_TOP + BAR_CELL_HEIGHT).contains(&y) {
                for x in 0..24 {
                    assert_eq!(at(x, y), BAR_BACKGROUND, "({x}, {y})");
                }
            }
        }
        // Fitted to the cell, 1000 units a em at a 500-unit advance is 16
        // pixels a em: the pen at 0 and the baseline at (16 / 2 + 300 *
        // 0.016).round() = 13. The square, x 50..450 and y 0..400 units, is
        // then x 0.8..7.2 and 6.4 pixels up from row 13: ink in columns 1 to
        // 6 of rows 7 to 12, partly covered beside them, nothing else.
        for row in 0..BAR_CELL_HEIGHT {
            for column in 0..BAR_CELL_WIDTH {
                let pixel = at(8 + column, BAR_TEXT_TOP + row);
                let full_row = (7..=12).contains(&row);
                let full_column = (1..=6).contains(&column);
                if full_row && full_column {
                    assert_eq!(pixel, BAR_INK, "({column}, {row})");
                } else if (6..=12).contains(&row) {
                    assert_ne!(pixel, BAR_INK, "({column}, {row})");
                    assert_ne!(pixel, BAR_BACKGROUND, "({column}, {row})");
                    for ((channel, from), to) in pixel.iter().zip(BAR_BACKGROUND).zip(BAR_INK) {
                        assert!((from.min(to)..=from.max(to)).contains(channel));
                    }
                } else {
                    assert_eq!(pixel, BAR_BACKGROUND, "({column}, {row})");
                }
            }
        }
        // U is not in the face, so it is Unifont's cell, exactly.
        let unifont = crate::font::pinned().unwrap();
        let index = unifont.index('U');
        let mut lit = 0;
        for row in 0..BAR_CELL_HEIGHT {
            for column in 0..BAR_CELL_WIDTH {
                let want = if unifont.pixel(index, column, row) {
                    lit += 1;
                    BAR_INK
                } else {
                    BAR_BACKGROUND
                };
                assert_eq!(at(16 + column, BAR_TEXT_TOP + row), want);
            }
        }
        assert!(lit > 0);
        let last = (16..24)
            .rev()
            .find(|&x| (0..BAR_HEIGHT).any(|y| at(x, y) != BAR_BACKGROUND))
            .unwrap();
        assert_eq!(drawn.last, last);
        assert_eq!(mix(BAR_BACKGROUND, BAR_INK, 0), BAR_BACKGROUND);
        assert_eq!(mix(BAR_BACKGROUND, BAR_INK, 255), BAR_INK);
        assert_eq!(mix([0, 0, 0], [255, 255, 255], 128), [128, 128, 128]);
        // Rounded, not truncated: 128 / 255 of one step is one.
        assert_eq!(mix([0, 0, 0], [1, 1, 1], 128), [1, 1, 1]);
        assert_eq!(mix([0, 0, 0], [1, 1, 1], 127), [0, 0, 0]);
        // A face that is not a face is an error, not a blank expectation.
        assert!(BarText::render(vec![0; 64], " 0").is_err());
        assert!(BarText::render(square_face(), "   ").is_err());
    }

    /// The bar's line is matched at its end, exactly, and nowhere else.
    #[test]
    fn the_bar_line_is_matched_at_its_end() {
        let face = square_face();
        // Each character is clipped to its cell, so the whole line drawn at
        // once is each character drawn where the compositor draws it.
        let bar = |text: &str, left: usize| {
            let mut pixels = [24, 32, 40].repeat(1280 * 800);
            let line = BarText::render(face.clone(), text).unwrap();
            for y in 0..24 {
                for x in 0..1280usize {
                    let color = match x.checked_sub(left) {
                        Some(column) if column < line.width => line.pixels[y * line.width + column],
                        _ => [0x20, 0x14, 0x18],
                    };
                    pixels[(y * 1280 + x) * 3..(y * 1280 + x) * 3 + 3].copy_from_slice(&color);
                }
            }
            pixels
        };
        let zone = BarText::render(face.clone(), " UTC+09:00").unwrap();
        let line = "NET ETH0 DOWN  UP 3M  2026-10-02 10:00:00 UTC+09:00";
        for left in [8, 39, 100] {
            assert!(zone.ends(&bar(line, left)).unwrap());
        }
        let drawn = bar(line, 8);
        for other in [" UTC+08:00", " UTC-09:00", "UTC+09:0", " UTC+90:00"] {
            let other_text = BarText::render(face.clone(), other).unwrap();
            assert!(!other_text.ends(&drawn).unwrap(), "{other}");
        }
        assert!(!zone.ends(&bar("2026-10-02 10:00:00 UTC", 8)).unwrap());
        // Anywhere on the line is asked for apart.
        let link = BarText::render(face.clone(), "ETH0 DOWN  ").unwrap();
        assert!(link.shown(&drawn).unwrap() && !link.ends(&drawn).unwrap());
        assert!(!link.shown(&bar("NET ETH0 UP  UP 3M", 8)).unwrap());
        assert!(link.shown(&[]).is_err());
        // Text after it, or a stray pixel beside it, is not this end.
        assert!(!zone.ends(&bar(&format!("{line}0"), 8)).unwrap());
        let mut stray = drawn.clone();
        let x = 8 + line.len() * 8 + 1;
        stray[(6 * 1280 + x) * 3..(6 * 1280 + x) * 3 + 3].copy_from_slice(&[0xe0, 0xc8, 0xd0]);
        assert!(!zone.ends(&stray).unwrap());
        // Nor is a mark of another colour after it, such as a pointer.
        let mut marked = drawn.clone();
        marked[(2 * 1280 + 1270) * 3..(2 * 1280 + 1270) * 3 + 3].copy_from_slice(&[255, 0, 0]);
        assert!(!zone.ends(&marked).unwrap());
        // Nor one pixel of the text itself off by a shade.
        let mut shaded = drawn.clone();
        let (x, y) = (BAR_TEXT_TOP..BAR_TEXT_TOP + BAR_CELL_HEIGHT)
            .flat_map(|y| (0..8).map(move |column| (8 + (line.len() - 1) * 8 + column, y)))
            .find(|&(x, y)| {
                shaded[(y * 1280 + x) * 3..(y * 1280 + x) * 3 + 3] != [0x20, 0x14, 0x18]
            })
            .unwrap();
        shaded[(y * 1280 + x) * 3] ^= 1;
        assert!(!zone.ends(&shaded).unwrap());
        assert!(!zone.ends(&[24, 32, 40].repeat(1280 * 800)).unwrap());
        assert!(zone.ends(&drawn[3..]).is_err());
    }

    /// A notice row drawn from the compositor's own chrome glyphs, hyphen
    /// and plus included, matches only where and as it is drawn.
    #[test]
    fn menu_notice_rows_match_the_chrome_font_with_its_punctuation() {
        for text in [
            "SYSTEM INSTALLED - RESTART TO BOOT IT",
            "R: REBOOT  P: POWER OFF",
            "PRESS CTRL+ALT+ESC TO UNLOCK",
            ROLLED_BACK_NOTICE,
            &hostname_row(HOSTNAME_EMPTY, 1),
            &hostname_row(HOSTNAME_WAITING, 255),
        ] {
            notice_row_matches_the_chrome_font(text);
        }
    }

    /// Unifont rows at their tops on the prompt's ground, as RGB pixels.
    fn unifont_pixels(rows: &[(usize, String)]) -> Vec<u8> {
        let mut pixels = [24, 32, 40].repeat(1280 * 800);
        for (top, text) in rows {
            for (column, character) in text.bytes().enumerate() {
                for y in 0..32 {
                    for x in 0..16 {
                        if ascii_pixel(character, x / 2, y / 2).unwrap() {
                            let offset = ((top + y) * 1280 + 24 + column * 16 + x) * 3;
                            pixels[offset..offset + 3].copy_from_slice(&[255; 3]);
                        }
                    }
                }
            }
        }
        pixels
    }

    /// The rollback prompt as td-authd renders tag 11 and the compositor
    /// centres it with its time line.
    fn rollback_rows(current: &str, previous: &str) -> Vec<(usize, String)> {
        [
            "TD SECURE ATTENTION".to_string(),
            "SESSION USER 1000".into(),
            "ROLL BACK TO THE PREVIOUS SYSTEM".into(),
            format!("CURRENT: {current}"),
            format!("PREVIOUS: {previous}"),
            "TAKES EFFECT AT THE NEXT RESTART".into(),
            APPROVE_ROW.into(),
            "ESC: CANCEL".into(),
            "TIME LEFT WHEN SHOWN: 120 S".into(),
        ]
        .into_iter()
        .enumerate()
        .map(|(row, text)| (224 + row * 40, text))
        .collect()
    }

    #[test]
    fn the_rollback_prompt_is_read_for_its_pair() {
        let (current, previous) = ("ab".repeat(32), "cd".repeat(32));
        let pixels = unifont_pixels(&rollback_rows(&current, &previous));
        assert!(rollback_prompt_shown(&pixels, &current, &previous).unwrap());
        // Another pair, or this one swapped, is not this prompt.
        assert!(!rollback_prompt_shown(&pixels, &previous, &current).unwrap());
        assert!(!rollback_prompt_shown(&pixels, &current, &"ef".repeat(32)).unwrap());
        // Every row but the time line is required, Enter's among them.
        for missing in 0..8 {
            let mut rows = rollback_rows(&current, &previous);
            rows.remove(missing);
            let pixels = unifont_pixels(&rows);
            assert!(
                !rollback_prompt_shown(&pixels, &current, &previous).unwrap(),
                "row {missing}"
            );
        }
        // A prompt asking for a typed key is not this one.
        let mut keyed = rollback_rows(&current, &previous);
        keyed[6].1 = "APPROVE: TYPE 4 THEN 7".into();
        assert!(!rollback_prompt_shown(&unifont_pixels(&keyed), &current, &previous).unwrap());
        // The installation prompt is not a rollback's.
        let install = unifont_pixels(&install_rows(&current));
        assert!(!rollback_prompt_shown(&install, &current, &previous).unwrap());
        assert!(rollback_prompt_shown(&pixels, "AB", &previous).is_err());
    }

    /// The hostname prompt as td-authd renders tag 12 and the compositor
    /// centres it with its time line.
    fn hostname_rows(old: &str, new: &str) -> Vec<(usize, String)> {
        [
            "TD SECURE ATTENTION".to_string(),
            "SESSION USER 1000".into(),
            "CHANGE HOSTNAME".into(),
            "REQUESTER UID 1000".into(),
            format!("OLD NAME: {old}"),
            format!("NEW NAME: {new}"),
            "A RESTART COMPLETES THE CHANGE".into(),
            APPROVE_ROW.into(),
            "ESC: CANCEL".into(),
            "TIME LEFT WHEN SHOWN: 120 S".into(),
        ]
        .into_iter()
        .enumerate()
        .map(|(row, text)| (204 + row * 40, text))
        .collect()
    }

    #[test]
    fn the_hostname_prompt_is_read_for_its_names() {
        let pixels = unifont_pixels(&hostname_rows("td", NEW_HOSTNAME));
        assert!(hostname_prompt_shown(&pixels, "td", NEW_HOSTNAME).unwrap());
        // The names swapped, or another new name, are not this prompt.
        assert!(!hostname_prompt_shown(&pixels, NEW_HOSTNAME, "td").unwrap());
        assert!(!hostname_prompt_shown(&pixels, "td", "td-other").unwrap());
        for missing in 0..9 {
            let mut rows = hostname_rows("td", NEW_HOSTNAME);
            rows.remove(missing);
            assert!(
                !hostname_prompt_shown(&unifont_pixels(&rows), "td", NEW_HOSTNAME).unwrap(),
                "row {missing}"
            );
        }
        // A rollback's prompt is not a hostname's, nor the reverse.
        let (current, previous) = ("ab".repeat(32), "cd".repeat(32));
        let rollback = unifont_pixels(&rollback_rows(&current, &previous));
        assert!(!hostname_prompt_shown(&rollback, "td", NEW_HOSTNAME).unwrap());
        assert!(!rollback_prompt_shown(&pixels, &current, &previous).unwrap());
    }

    /// The key that ends a request is pressed as a letter:
    /// neither Enter nor Escape, nor a selection key of the menu or
    /// prompts it can reach.
    #[test]
    fn the_ending_key_is_a_letter_no_screen_selects_with() {
        assert_eq!(OTHER_KEY.len(), 1);
        assert!(OTHER_KEY.bytes().all(|byte| byte.is_ascii_lowercase()));
        for selection in ["u", "v", "w", "i", "k", "b", "h", "s", "r", "p", "z", "l"] {
            assert_ne!(OTHER_KEY, selection);
        }
        assert!(APPROVAL_WAIT >= Duration::from_millis(600));
    }

    /// The rows read here are the ones td-authd and the compositor draw.
    #[test]
    fn the_elevation_rows_are_td_authds_and_the_compositors() {
        let consent = include_str!("../../../../../../td-authd/src/consent.rs");
        for row in [
            "\"ROLL BACK TO THE PREVIOUS SYSTEM\"",
            "format!(\"CURRENT: {current}\")",
            "format!(\"PREVIOUS: {previous}\")",
            "\"TAKES EFFECT AT THE NEXT RESTART\"",
            "pub const APPROVE_ROW: &str = \"ENTER: APPROVE\";",
            "\"ESC: CANCEL\"",
        ] {
            assert!(consent.contains(row), "{row}");
        }
        for row in [
            "\"CHANGE HOSTNAME\"",
            "format!(\"REQUESTER UID {requester}\")",
            "format!(\"OLD NAME: {old}\")",
            "format!(\"NEW NAME: {new}\")",
            "\"A RESTART COMPLETES THE CHANGE\"",
        ] {
            assert!(consent.contains(row), "{row}");
        }
        let attention = include_str!("../../../../../../td-compositor/src/attention.rs");
        for notice in [
            ROLLED_BACK_NOTICE,
            BUSY_NOTICE,
            HOSTNAME_EMPTY,
            HOSTNAME_WAITING,
            NO_HOSTNAME_NOTICE,
            HOSTNAME_SAVED_NOTICE,
            RESTART_COMPLETES,
        ] {
            assert!(attention.contains(&format!("\"{notice}\"")), "{notice}");
        }
        assert!(attention.contains("denied => format!(\"{state} - {denied} DENIED\"),"));
        assert_eq!(
            hostname_row(HOSTNAME_EMPTY, 3),
            "H: NO SETTINGS WAITING - 3 DENIED"
        );
        // The client's lines the oracle waits on and the refusals it reads.
        let client = include_str!("../../../../../../td-authd/src/set_hostname.rs");
        for line in [
            "\"A settings change to {} waits. Press Ctrl+Alt+Escape, then H to review it.\"",
            "\"Settings change completed: {}.{}\"",
            "\" Hostname changes require a restart.\"",
            "\"hostname admission unavailable (busy or disconnected): {e}\"",
            "\"hostname change was not admitted: the intake is backing off \\\n                 after unapproved requests\"",
            "\"hostname change was declined, expired or failed\"",
            "const SOCKET: &str = \"/run/td-authd/1000/hostname\";",
        ] {
            assert!(client.contains(line), "{line}");
        }
        // Tag 5's rows, and the update client's refusal and notice.
        for row in [
            "\"INSTALL BUILT SYSTEM\"",
            "format!(\"DEPLOYMENT: {deployment}\")",
            "\"PREVIOUS SYSTEM KEPT FOR ROLLBACK\"",
            "\"RESTART REQUIRED TO USE THIS SYSTEM\"",
        ] {
            assert!(consent.contains(row), "{row}");
        }
        let update = include_str!("../../../../../../td-authd/src/deployment.rs");
        for line in [
            "\"Update {deployment} is ready. Press Ctrl+Alt+Escape, then I to review it.\"",
            "\"update was not admitted: the installation queue is backing off \\\n                 after unapproved requests\"",
        ] {
            assert!(update.contains(line), "{line}");
        }
        assert!(UPDATE_BACKING_OFF.starts_with("the installation queue is backing off"));
        let main = include_str!("../../../../../../td-compositor/src/main.rs");
        assert!(main.contains(&format!(
            "const CONTROL_SOCKET_ENV: &str = \"TD_CONTROL_SOCKET\";"
        )));
        let system = include_str!("../../../../../../recipes/src/recipes/system-x86-64.rs");
        assert!(system.contains(&format!(
            "const CONTROL_SOCKET: &str = \"{CONTROL_SOCKET}\";"
        )));
    }

    fn notice_row_matches_the_chrome_font(text: &str) {
        let chrome = include_str!("../../../../../../td-compositor/src/ui.rs");
        let top = 312;
        let mut pixels = [24, 32, 40].repeat(1280 * 800);
        for (column, character) in text.chars().enumerate() {
            let prefix = format!("b'{character}' => [");
            let rows = chrome
                .lines()
                .find_map(|line| line.trim().strip_prefix(&prefix)?.strip_suffix("],"))
                .unwrap_or("0, 0, 0, 0, 0, 0, 0");
            for (y, bits) in rows
                .split(',')
                .map(|row| row.trim().parse::<u8>().unwrap())
                .enumerate()
            {
                for x in 0..5 {
                    if bits & (1 << (4 - x)) == 0 {
                        continue;
                    }
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let offset =
                                ((top + y * 2 + dy) * 1280 + 24 + column * 12 + x * 2 + dx) * 3;
                            pixels[offset..offset + 3].fill(255);
                        }
                    }
                }
            }
        }
        assert!(menu_row_matches(&pixels, top, text).unwrap());
        assert!(!menu_row_matches(&pixels, top + 36, text).unwrap());
        let blanked = text.replace(['-', '+', ':'], " ");
        assert!(!menu_row_matches(&pixels, top, &blanked).unwrap());
        assert!(menu_row_matches(&pixels, top, "a").is_err());
    }

    /// The installation prompt (tag 5) is read for its full deployment ID
    /// and Enter's row, every row but the time line required; the Enter
    /// row of an earlier prompt layout is no prompt at all.
    #[test]
    fn the_installation_prompt_is_read_for_its_id() {
        let id = "ab".repeat(32);
        let pixels = unifont_pixels(&install_rows(&id));
        assert!(install_prompt_shown(&pixels, &id).unwrap());
        assert!(prompt_pixels_match(&pixels, &id).unwrap());
        assert!(!install_prompt_shown(&pixels, &"cd".repeat(32)).unwrap());
        for missing in 0..8 {
            let mut rows = install_rows(&id);
            rows.remove(missing);
            assert!(
                !install_prompt_shown(&unifont_pixels(&rows), &id).unwrap(),
                "row {missing}"
            );
        }
        // The earlier layout of the prompt Enter confirmed; the current one moved
        // its last rows up one.
        let mut enter: Vec<(usize, String)> = install_rows(&id)
            .into_iter()
            .take(6)
            .map(|(top, text)| (top + 20, text))
            .collect();
        enter.push((484, "ENTER: INSTALL   ESC: CANCEL".into()));
        assert!(!prompt_pixels_match(&unifont_pixels(&enter), &id).unwrap());
        // A rollback's prompt is not an installation's.
        let rollback = unifont_pixels(&rollback_rows(&id, &"cd".repeat(32)));
        assert!(!install_prompt_shown(&rollback, &id).unwrap());
        assert!(install_prompt_shown(&pixels, "AB").is_err());
    }

    /// native-update cannot run without an operator's installation, so its
    /// order is pinned here: a letter pressed first ends the first attempt
    /// unsuccessful with both selectors and the backoff's refusal intact;
    /// the second attempt is installed by Enter alone.
    #[test]
    fn the_update_leg_ends_one_attempt_by_a_letter_and_approves_the_next() {
        let source = include_str!("update.rs");
        let run = source.split("\npub(crate) fn run_cli(").nth(1).unwrap();
        let run = run.split("\n}\n").next().unwrap();
        let at = |needle: &str| {
            assert_eq!(run.matches(needle).count(), 1, "{needle}");
            run.find(needle).unwrap()
        };
        let order = [
            "native::Link::User,",
            "guest.wait_for_source()?",
            "guest.update_ready(1)?",
            "guest.prompt(&successor, &capture)?",
            "guest.decline()?;",
            "guest.update_done(1, false)?;",
            "\"a letter pressed first changed the deployment selectors\"",
            "update_backoff(&mut guest, &successor, admitted)?;",
            "guest.update_ready(2)?",
            "guest.prompt(&successor, &options.work.join(\"install.ppm\"))?",
            "guest.approve()?;",
            "guest.update_done(2, true)?;",
            "fork_pending(",
            "native::Link::Isolated,",
            "verify_build_reported(",
            "rollback(",
            "result.txt",
        ];
        for pair in order.windows(2) {
            assert!(at(pair[0]) < at(pair[1]), "{} before {}", pair[0], pair[1]);
        }
        assert!(run.contains("enter_installed=true"));
        assert!(run.contains("other_key_ended=true"));
        assert!(run.contains("letter_preserved_selectors=true"));
        assert!(!run.contains("\"ret\""));
    }

    #[test]
    #[ignore = "requires an actual installation prompt capture"]
    fn captured_installation_prompt_matches() {
        let path = std::env::var("TD_UPDATE_PROMPT_CAPTURE").unwrap();
        let id = std::env::var("TD_UPDATE_PROMPT_ID").unwrap();
        let bytes = read_capture(Path::new(&path)).unwrap();
        assert!(install_prompt_shown(ppm(&bytes).unwrap(), &id).unwrap());
    }

    #[test]
    fn kernel_handoff_requires_one_complete_deployment_token() {
        let id = "ab".repeat(32);
        assert_eq!(
            kernel_id(&format!("console=ttyS0 td.deployment={id} quiet")),
            Some(id.as_str())
        );
        assert!(kernel_id(&format!("td.deployment={id} td.deployment={id}")).is_none());
        assert!(kernel_id(&format!("td.deployment={id}0")).is_none());
        assert!(kernel_id(&format!("prefix-td.deployment={id}")).is_none());
    }

    #[test]
    fn serial_results_survive_crlf_and_a_closed_consumer_unblocks_the_reader() {
        let sequence = std::sync::atomic::AtomicU64::new(16000);
        let dir = super::super::create_scratch_dir(&std::env::temp_dir(), &sequence).unwrap();
        let _scratch = super::super::Scratch { dir: dir.clone() };
        let (send, receive) = mpsc::sync_channel(1);
        let file = private_file(&dir.join("serial.log")).unwrap();
        let reader = thread::spawn(move || {
            serial_lines(&b"redraw\rRESULT=0\r\nsecond\nthird\n"[..], file, send)
        });
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(1)).unwrap(),
            "RESULT=0"
        );
        drop(receive);
        assert!(reader.join().unwrap().is_err());
    }

    #[test]
    fn duplicate_or_unknown_options_are_rejected_before_opening_inputs() {
        for args in [
            vec!["td-vmm", "--kernel"],
            vec!["td-vmm", "--unknown", "value"],
            vec!["td-vmm", "--kernel", "missing", "--kernel", "missing"],
        ] {
            let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
            assert_eq!(options(&args).err().unwrap(), USAGE);
        }
    }

    #[test]
    fn release_requires_a_monitor_and_rejects_legacy_options() {
        let input = std::env::current_exe().unwrap().display().to_string();
        let mut args = vec![
            "td-vmm".into(),
            "--kernel".into(),
            input.clone(),
            "--selector".into(),
            input.clone(),
            "--disk".into(),
            input,
            "--work".into(),
            "unused".into(),
        ];
        let (monitor, vm, rollback) = options(&args).unwrap();
        assert_eq!(monitor, "td-vmm");
        assert!(matches!(vm.profile, native::Profile::Release));
        assert_eq!(vm.timeout.as_secs(), 21600);
        assert!(!rollback);
        assert!(options(&args[1..]).is_err());
        for (flag, value) in [
            ("--accel", "kvm"),
            ("--accel", "tcg"),
            ("--format", "qcow2"),
            ("--format", "raw"),
            ("--timeout", "59"),
            ("--rollback", "1"),
        ] {
            let mut bad = args.clone();
            bad.extend([flag.into(), value.into()]);
            assert_eq!(options(&bad).err().unwrap(), USAGE);
        }
        args.extend(["--rollback".into(), "yes".into()]);
        assert!(options(&args).unwrap().2);
    }

    // Exercise the release machine without a warm guest checkout.
    #[test]
    #[ignore = "requires TD_UPDATE_VMM and TD_UPDATE_FIXTURE with kernel, selector and disk.raw"]
    fn release_machine_reboots_through_the_serial_session() -> Result<()> {
        let admission = &Alloc::UNLIMITED;
        let fixture = PathBuf::from(std::env::var_os("TD_UPDATE_FIXTURE").unwrap());
        let monitor = PathBuf::from(std::env::var_os("TD_UPDATE_VMM").unwrap());
        let dir =
            super::super::release_delivery::fixture_temp::TempDir::new("td-update-boot").unwrap();
        let vm = Options {
            kernel: fixture.join("kernel"),
            selector: fixture.join("selector"),
            disk: dir.path().join("disk.raw"),
            work: dir.path().to_owned(),
            profile: native::Profile::Release,
            failing: None,
            stick: None,
            timeout: Duration::from_secs(600),
        };
        let deadline = Instant::now() + vm.timeout;
        copy_disk(admission, &fixture.join("disk.raw"), &vm.disk, deadline)?;
        let boot = |pass| {
            native::Desktop::boot(
                admission,
                &monitor,
                &vm,
                pass,
                deadline,
                native::Link::Isolated,
                |_| Ok(()),
            )
        };
        let mut guest = boot(1)?;
        let first = boot_id(&mut guest)?;
        guest.command("test \"$(cat /sys/devices/system/cpu/online)\" = 0-3")?;
        guest.key(&["ctrl", "alt", "esc"])?;
        guest.screen_until(
            &vm.work.join("menu.ppm"),
            Duration::from_secs(20),
            "secure-attention menu",
            menu_pixels_match,
        )?;
        guest.key(&["esc"])?;
        guest.finish_release()?;
        let mut guest = boot(2)?;
        assert_ne!(boot_id(&mut guest)?, first);
        guest.finish_release()
    }

    #[test]
    fn update_copies_are_private_and_fork_before_acknowledgement() {
        use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
        let dir =
            super::super::release_delivery::fixture_temp::TempDir::new("td-update-copy").unwrap();
        let work = dir.path().join("a,very,long,work,directory".repeat(4));
        fs::create_dir(&work).unwrap();
        let source = dir.path().join("source");
        let disk = work.join("pending.raw");
        let admission = &Alloc::UNLIMITED;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut bytes = vec![0; 1024 * 1024 + 512];
        bytes[123456] = 1;
        fs::write(&source, &bytes).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o444)).unwrap();
        let locked = File::open(&source).unwrap();
        locked.try_lock().unwrap();
        assert!(copy_disk(admission, &source, &disk, deadline).is_err());
        assert!(!disk.exists());
        drop(locked);
        copy_disk(admission, &source, &disk, deadline).unwrap();
        assert_eq!(fs::read(&disk).unwrap(), bytes);
        let meta = fs::metadata(&disk).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert!(meta.blocks() * 512 < meta.len());
        let mark = |path: &Path, value: u8| {
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .write_all_at(&[value], 123456)
                .unwrap();
        };
        mark(&disk, 2);
        assert!(copy_disk(admission, &source, &disk, deadline).is_err());
        let mut vm = Options {
            kernel: PathBuf::new(),
            selector: PathBuf::new(),
            disk: disk.clone(),
            work,
            profile: native::Profile::Release,
            failing: None,
            stick: None,
            timeout: Duration::from_secs(30),
        };
        let rollback = fork_pending(admission, &mut vm, deadline).unwrap();
        assert_eq!(fs::read(&source).unwrap(), bytes);
        bytes[123456] = 2;
        assert_eq!(fs::read(&vm.disk).unwrap(), bytes);
        mark(&vm.disk, 3);
        assert_eq!(fs::read(&rollback).unwrap(), bytes);
        mark(&rollback, 4);
        assert_eq!(fs::read(&disk).unwrap(), bytes);
        assert_eq!(fs::read(&vm.disk).unwrap()[123456], 3);
    }

    #[test]
    fn update_refuses_invalid_raw_images_and_expired_copies() {
        let dir = super::super::release_delivery::fixture_temp::TempDir::new("td-update-invalid")
            .unwrap();
        let source = dir.path().join("source");
        let disk = dir.path().join("disk.raw");
        let copy = |deadline| copy_disk(&Alloc::UNLIMITED, &source, &disk, deadline);
        for bytes in [
            vec![],
            vec![0; 513],
            [b"QFI\xfb".as_slice(), &[0; 508]].concat(),
        ] {
            fs::write(&source, bytes).unwrap();
            assert!(copy(Instant::now() + Duration::from_secs(30)).is_err());
            assert!(!disk.exists());
        }
        fs::write(&source, [0; 512]).unwrap();
        assert!(copy(Instant::now()).is_err());
        assert!(!disk.exists());

        let deadline = Instant::now() + Duration::from_secs(30);
        assert!(write_copy(&Alloc::UNLIMITED, &b"short"[..], 512, &disk, deadline).is_err());
        assert!(!disk.exists());
        let work = dir.path().join("work");
        let start = || initial_copy(&Alloc::UNLIMITED, &source, &work, true, deadline);
        let locked = File::open(&source).unwrap();
        locked.try_lock().unwrap();
        assert!(start().is_err());
        assert!(!work.exists());
        drop(locked);
        assert_eq!(start().unwrap(), work.join("pending.raw"));
        assert!(start().is_err());
        assert!(work.join("pending.raw").exists());
    }

    #[test]
    fn a_shutdown_marker_does_not_excuse_a_late_panic() {
        assert!(check_shutdown(shared::SYSTEM_SHUTDOWN_MARKER).is_ok());
        assert!(check_shutdown("[ 100.0] Kernel panic - not syncing").is_err());
    }

    #[test]
    fn source_object_ids_support_sha1_and_sha256() {
        for length in [40, 64] {
            assert!(git_id(&"a".repeat(length)));
        }
        for bad in [
            "a".repeat(39),
            "a".repeat(65),
            "g".repeat(40),
            "A".repeat(64),
        ] {
            assert!(!git_id(&bad));
        }
    }

    #[test]
    fn admission_receipt_matches_the_actual_authority_notice() {
        let notice = "Update {deployment} is ready. Press Ctrl+Alt+Escape, then I to review it.";
        assert!(include_str!("../../../../../../td-authd/src/deployment.rs").contains(notice));
        let id = "ab".repeat(32);
        assert_eq!(
            ready_id(&notice.replace("{deployment}", &id)),
            Some(id.as_str())
        );
    }

    #[test]
    fn admission_receipt_requires_one_complete_canonical_id() {
        let id = "ab".repeat(32);
        assert_eq!(
            ready_id(&format!("Update {id}{READY_NOTICE}")),
            Some(id.as_str())
        );
        for bad in [
            format!("Update {} is ready.", id.to_uppercase()),
            format!("prefix Update {id} is ready."),
            format!("Update {id} is ready. suffix"),
            "Update ab is ready.".into(),
            format!("Update {id} is ready."),
        ] {
            assert!(ready_id(&bad).is_none());
        }
    }
}
