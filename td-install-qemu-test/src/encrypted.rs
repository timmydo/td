//! The guest legs of `qemu-install-encrypted` (td-install/ENCRYPTION.md
//! "Device-bound formatting" and "Activation"): the service, started
//! without a storage operand, reviews device-bound storage with the TPM
//! and keyboard console its probes find, and is driven as both of its peers through the
//! recovery-key phase, and the installed volume then opened with the key
//! it sent; without either probe it reviews unencrypted. The key's digits
//! stay in this process and the service: no record, argv or environment
//! carries them, and every copy here is zeroed when dropped.

use super::*;
use installation_protocol::{
    Phase, RecoveryDigits, Refusal, Reply, Request, ReviewNonce, State, RECOVERY_DIGITS,
};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The verified root's static td-luks: the binary the service runs.
pub(super) const TD_LUKS: &str = "/root-image/bin/td-luks";
/// This fixture's own mapping of the installed volume.
pub(super) const MAPPING: &str = "td-oracle";
/// td-luks's exit when no keyslot accepts the passphrase (`-EPERM`).
const BAD_PASSPHRASE: i32 = 2;
/// td-luks's exit for `status` of an inactive mapping.
pub(super) const INACTIVE: i32 = 4;
/// Digits per group of the key's display form (td-protector "Recovery key").
const GROUP_DIGITS: usize = 6;
/// The display form: eight groups of six digits joined by hyphens.
const DISPLAY_BYTES: usize = RECOVERY_DIGITS + RECOVERY_DIGITS / GROUP_DIGITS - 1;
/// A GPT entry array of 128 entries of 128 bytes. The primary table is the
/// protective MBR, the header and the array; the backup, the array and the
/// header that end the disk.
const GPT_ENTRY_BYTES: u64 = 128 * 128;
/// The bounds of the command-line sampler: distinct lines kept, and the
/// bytes read of one line or environment.
const MAX_SAMPLES: usize = 4096;
const MAX_SAMPLE_BYTES: u64 = 4096;

/// The device-bound installation onto `device`. With `cut`, the leg stops
/// in the recovery-key phase, the key sent and not acknowledged, for the
/// host's power cut. With `channel`, the key acknowledged then goes to the
/// host over that private serial port, never the console, for the
/// installed system's oracle (`qemu-boot-encrypted`).
pub(super) fn install(device: &str, cut: bool, channel: Option<&Path>) -> Result<(), String> {
    let media = mount_source(device)?;
    let (deployment, id) = source_deployment()?;
    mount_system_root()?;
    let loops = bound_loops()?;
    bind_root_store()?;
    record_deployment(&id)?;
    // The host seeded a GPT, so the service is what clears it.
    require_table(device, true)?;
    let sampler = Sampler::start()?;
    let mut service = Service::start(Stdio::inherit())?;
    let driven = drive(&mut service, device, media, deployment, cut);
    let (uuid, key) = service.finish(driven)?;
    let samples = sampler.finish()?;
    let needles = Needles::new(&key);
    let invocations = require_key_unsampled(&samples, &needles, &uuid)?;
    report(
        std::io::stdout(),
        format_args!(
            "{ENCRYPTED_CMDLINES_MARKER} {} {} {invocations}",
            samples.cmdlines.len(),
            samples.luks.len()
        ),
    )?;
    // A low-space refusal leaves the header untouched. Two successful
    // preserving replacements exercise both free-slot choices and leave
    // the original fixture's final 0/1 shape for its independent host parser.
    // The boot oracle needs a fresh @var: first boot must create its home.
    // Its own reinstall legs run only after that initial boot has completed.
    if channel.is_none() {
        for pass in 0..3 {
            reinstall(device, &uuid, &key, deployment, pass, pass == 0)?;
        }
    }
    if bound_loops()? != loops {
        return Err("the installation left a loop device bound".into());
    }
    report(
        std::io::stdout(),
        format_args!("{SERVED_MARKER} {uuid} {device}"),
    )?;
    drop_page_cache()?;
    let scanned = require_key_absent(device, &needles)?;
    report(
        std::io::stdout(),
        format_args!("{ENCRYPTED_KEY_ABSENT_MARKER} {scanned}"),
    )?;
    let (volume, mapped) = open_installed(device, &key, &needles, &id)?;
    drop(needles);
    if let Some(channel) = channel {
        send_key(channel, &key)?;
        report(
            std::io::stdout(),
            format_args!("{ENCRYPTED_KEY_SENT_MARKER}"),
        )?;
    }
    drop(key);
    report(
        std::io::stdout(),
        format_args!("{ENCRYPTED_VOLUME_MARKER} {uuid} {volume} {id} {mapped}"),
    )?;
    command("/bin/umount", &["/td/store"])?;
    applet(&["sync"])?;
    report(
        std::io::stdout(),
        format_args!("{ENCRYPTED_MARKER} {uuid} {device}"),
    )?;
    report(std::io::stdout(), format_args!("{ENCRYPTED_END_MARKER}"))
}

/// Reinstall a disk that the host already booted and populated. The saved
/// recovery key arrives only in this disposable guest's private initramfs.
pub(super) fn reinstall_booted(device: &str) -> Result<(), String> {
    mount_source(device)?;
    let (deployment, id) = source_deployment()?;
    mount_system_root()?;
    bind_root_store()?;
    record_deployment(&id)?;
    let key = super::encrypted_boot::recovery_key()?;
    let uuid = configured_uuid()?;
    let loops = bound_loops()?;
    let sampler = Sampler::start()?;
    let result = reinstall(device, &uuid, &key, deployment, 1, true);
    let samples = sampler.finish()?;
    result?;
    let needles = Needles::new(&key);
    if samples.cmdlines.iter().any(|line| needles.found_in(line))
        || samples.environments != 0
        || samples.luks.is_empty()
    {
        return Err("reinstall process secret-custody check failed".into());
    }
    if bound_loops()? != loops {
        return Err("reinstall left a loop device bound".into());
    }
    drop(key);
    command("/bin/umount", &["/td/store"])?;
    applet(&["sync"])?;
    report(std::io::stdout(), format_args!("{ENCRYPTED_END_MARKER}"))
}

/// Exercise the production recovery unlock and preserving writer, keeping a
/// file under @var and the original slot-zero encrypted area byte for byte.
fn reinstall(
    device: &str,
    uuid: &str,
    key: &RecoveryDigits,
    deployment: [u8; 32],
    pass: u8,
    seed: bool,
) -> Result<(), String> {
    let low_space = pass == 0;
    applet(&["reread-partitions", device])?;
    let (_, volume) = partitions(device)?;
    let area = || -> Result<Vec<u8>, String> {
        let mut disk = File::open(&volume).map_err(|e| e.to_string())?;
        disk.seek(SeekFrom::Start(32768))
            .map_err(|e| e.to_string())?;
        let mut bytes = vec![0; 258048];
        disk.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        Ok(bytes)
    };
    let before = area()?;
    // Take exactly both header copies, without scanning the payload.
    let header = || -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; 32768];
        File::open(&volume)
            .and_then(|mut file| file.read_exact(&mut bytes))
            .map_err(|e| e.to_string())?;
        Ok(bytes)
    };
    let original_header = header()?;
    let retained = |create: bool| -> Result<(), String> {
        if luks(&["open", "0", &volume, MAPPING], key.as_bytes())? != Some(0) {
            return Err("fixture cannot open saved recovery slot".into());
        }
        let mapped = format!("/dev/mapper/{MAPPING}");
        command("/bin/td-boot", &["mount-var", &mapped, "/state"])?;
        let home = format!("/state/home/{USERNAME}");
        if create {
            fs::create_dir_all(&home).map_err(|e| e.to_string())?;
            std::os::unix::fs::chown(&home, Some(1000), Some(1000)).map_err(|e| e.to_string())?;
        }
        let file = format!("{home}/reinstall-kept");
        let result = if create {
            fs::write(&file, b"personal file survives encrypted reinstall\n")
                .map_err(|e| e.to_string())
        } else {
            read(Path::new(&file), 128).and_then(|bytes| {
                if bytes == b"personal file survives encrypted reinstall\n" {
                    Ok(())
                } else {
                    Err("personal file changed".into())
                }
            })
        };
        if low_space && create {
            let payloads = ["bzImage", "initramfs.cpio", "root.erofs", "manifest"]
                .iter()
                .try_fold(0u64, |sum, name| {
                    fs::metadata(Path::new("/source").join(name)).map(|m| sum + m.len())
                })
                .map_err(|e| e.to_string())?;
            let output = Command::new("/root-image/bin/df")
                .args(["--block-size=1", "--output=avail", "/state"])
                .output()
                .map_err(|e| e.to_string())?;
            if !output.status.success() {
                return Err("fixture space query failed".into());
            }
            let available: u64 = std::str::from_utf8(&output.stdout)
                .ok()
                .and_then(|s| s.lines().last())
                .and_then(|s| s.trim().parse().ok())
                .ok_or("fixture space query malformed")?;
            let mut remaining = available
                .checked_sub(payloads + 64 * 1024 * 1024)
                .ok_or("fixture lacks staging headroom")?;
            let mut filler = File::create("/state/reinstall-space").map_err(|e| e.to_string())?;
            let block = vec![0x5a; 1024 * 1024];
            while remaining != 0 {
                let count = remaining.min(block.len() as u64) as usize;
                filler
                    .write_all(block.get(..count).ok_or("filler range")?)
                    .map_err(|e| e.to_string())?;
                remaining -= count as u64;
            }
            filler.sync_all().map_err(|e| e.to_string())?;
        } else if low_space {
            fs::remove_file("/state/reinstall-space").map_err(|e| e.to_string())?;
        }
        let unmounted = applet(&["umount", "/state"]);
        let closed = luks(&["close", MAPPING], &[]);
        result?;
        unmounted?;
        if closed? != Some(0) {
            return Err("fixture mapping survived close".into());
        }
        Ok(())
    };
    if seed {
        retained(true)?;
    }
    if pass == 2 {
        let mut primary = fs::OpenOptions::new()
            .write(true)
            .open(&volume)
            .map_err(|e| e.to_string())?;
        primary
            .write_all(b"broken")
            .and_then(|()| primary.sync_all())
            .map_err(|e| e.to_string())?;
    }
    let mut service = Service::start(if low_space {
        Stdio::piped()
    } else {
        Stdio::inherit()
    })?;
    let diagnostics = service.child.stderr.take();
    let driven = (|| {
        let mut greeting = [0; 8];
        service
            .installer
            .read_exact(&mut greeting)
            .map_err(|e| e.to_string())?;
        installation_protocol::check_greeting(&greeting)?;
        service
            .installer
            .write_all(installation_protocol::GREETING)
            .map_err(|e| e.to_string())?;
        service
            .authority
            .read_exact(&mut greeting)
            .map_err(|e| e.to_string())?;
        installation_consent::check_greeting(&greeting)?;
        service
            .authority
            .write_all(installation_consent::GREETING)
            .map_err(|e| e.to_string())?;
        let Reply::Destinations(disks) = exchange(&mut service.installer, &Request::Destinations)?
        else {
            return Err("reinstall discovery refused".into());
        };
        let disk = disks
            .as_slice()
            .iter()
            .find(|disk| Some(disk.name()) == device.strip_prefix("/dev/"))
            .ok_or("reinstall disk absent")?
            .clone();
        let Reply::Unlock(challenge, false) =
            exchange(&mut service.installer, &Request::Reinstall(disk.clone()))?
        else {
            return Err("reinstall did not request recovery".into());
        };
        let mut wrong_digits = *key.as_bytes();
        let first = wrong_digits.get_mut(..6).ok_or("missing key group")?;
        let replacement = if first == b"000000" {
            b"000013"
        } else {
            b"000000"
        };
        first.copy_from_slice(replacement);
        let wrong = installation_protocol::UnlockEntry::new(&wrong_digits);
        installation_protocol::scrub(&mut wrong_digits);
        let wrong = wrong?;
        let Reply::Unlock(retry, true) =
            exchange(&mut service.installer, &Request::Unlock(challenge, wrong))?
        else {
            return Err("wrong recovery entry not refused".into());
        };
        if retry == challenge {
            return Err("recovery challenge reused".into());
        }
        let request = Request::Unlock(
            retry,
            installation_protocol::UnlockEntry::new(key.as_bytes())?,
        );
        let plan = match exchange(&mut service.installer, &request)? {
            Reply::Reviewed(plan) => plan,
            reply => return Err(format!("encrypted inspection failed: {reply:?}")),
        };
        drop(request);
        if plan.mode() != installation_plan::Mode::Preserve
            || plan.storage() != installation_plan::Storage::DeviceBound
            || plan.destination() != &disk
            || plan.deployment() != &deployment
            || plan_uuid(&plan)? != uuid
        {
            return Err("encrypted review changed identity".into());
        }
        if area()? != before {
            return Err("inspection changed recovery slot".into());
        }
        let nonce = *plan.nonce();
        if !matches!(exchange(&mut service.installer, &Request::Execute(*plan))?, Reply::Status(State::AwaitingConsent(n)) if *n.as_bytes() == nonce)
        {
            return Err("reinstall did not seek consent".into());
        }
        let installation_consent::Report::Review(review) = consent_report(&mut service.authority)?
        else {
            return Err("reinstall has no consent review".into());
        };
        if !review.preserve()
            || review.storage() != installation_consent::Storage::DeviceBound
            || review.nonce() != &nonce
        {
            return Err("reinstall consent lost encrypted preserve mode".into());
        }
        let bytes =
            installation_consent::frame(&installation_consent::Answer::Consent(nonce).encode())?;
        service
            .authority
            .write_all(&bytes)
            .map_err(|e| e.to_string())?;
        if !matches!(consent_report(&mut service.authority)?, installation_consent::Report::Started(n) if n == nonce)
        {
            return Err("reinstall did not start".into());
        }
        if low_space {
            loop {
                match exchange(&mut service.installer, &Request::Status)? {
                    Reply::Status(State::Running(n, _)) if n.as_bytes() == &nonce => {
                        std::thread::sleep(Duration::from_millis(100))
                    }
                    Reply::Status(State::Failed(
                        n,
                        installation_protocol::Failure::WriteFailed,
                    )) if n.as_bytes() == &nonce => break,
                    reply => return Err(format!("low-space reinstall was not refused: {reply:?}")),
                }
            }
            return match consent_report(&mut service.authority)? {
                installation_consent::Report::Finished(
                    n,
                    installation_consent::Outcome::Failed,
                ) if n == nonce => Ok(()),
                reply => Err(format!("low-space outcome differs: {reply:?}")),
            };
        }
        let mut phases = Vec::new();
        poll_installation(&mut service.installer, nonce, &mut phases, None)?;
        if phases.contains(&Phase::RecoveryKey) {
            return Err("reinstall requested a new recovery key".into());
        }
        require_finished(&mut service.authority, nonce)
    })();
    service.finish(driven)?;
    if low_space {
        let mut bytes = Vec::new();
        diagnostics
            .ok_or("no low-space diagnostic channel")?
            .take(4097)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 4096
            || !String::from_utf8_lossy(&bytes)
                .contains("insufficient space for deployment publication and metadata reserve")
        {
            return Err(
                "low-space attempt did not reach the publication capacity preflight".into(),
            );
        }
    }
    if low_space && header()? != original_header {
        return Err("low-space refusal changed encryption metadata".into());
    }
    if area()? != before {
        return Err("reinstall changed recovery slot".into());
    }
    retained(false)?;
    report(
        std::io::stdout(),
        format_args!("TD-ENCRYPTED-REINSTALL-OK {uuid}"),
    )
}

/// The 48 digits and a newline, in one write, to `channel`: a port only
/// the host reads, opened without becoming this process's terminal.
fn send_key(channel: &Path, key: &RecoveryDigits) -> Result<(), String> {
    const O_NOCTTY: i32 = 0o400;
    let mut line = Box::new([b'\n'; RECOVERY_DIGITS + 1]);
    if let Some(digits) = line.get_mut(..RECOVERY_DIGITS) {
        digits.copy_from_slice(key.as_bytes());
    }
    let sent = fs::OpenOptions::new()
        .write(true)
        .custom_flags(O_NOCTTY)
        .open(channel)
        .and_then(|mut port| port.write_all(&line[..]).and_then(|()| port.flush()))
        .map_err(|error| format!("send the recovery key over {}: {error}", channel.display()));
    installation_protocol::scrub(&mut line[..]);
    sent
}

/// Writes back and then drops the clean page cache, so the scan that
/// follows reads `/dev/vda`'s blocks from the disk rather than from pages
/// a writer left: `drop_caches` drops only clean pages, hence the sync.
pub(super) fn drop_page_cache() -> Result<(), String> {
    applet(&["sync"])?;
    fs::write("/proc/sys/vm/drop_caches", b"1\n")
        .map_err(|error| format!("drop the page cache: {error}"))
}

/// One device-bound installation through the service's protocols: the
/// recovery key fetched once, a second ask refused, an acknowledgement
/// naming another review refused with the phase continuing, the key's own
/// acknowledgement, and the finished report. Returns the plan's UUID and
/// the key.
fn drive(
    service: &mut Service,
    device: &str,
    media: &str,
    deployment: [u8; 32],
    cut: bool,
) -> Result<(String, RecoveryDigits), String> {
    // The swtpm, the display device and the PS/2 keyboard: both probes.
    let basis = installation_plan::Basis::new(true, true);
    let plan = start_installation(service, device, media, deployment, basis)?;
    let nonce = *plan.nonce();
    let review = ReviewNonce::new(nonce)?;
    let uuid = plan_uuid(&plan)?;
    let mut phases = Vec::new();
    let installer = &mut service.installer;
    poll_installation(installer, nonce, &mut phases, Some(Phase::RecoveryKey))?;
    require_phase_order(&phases, installation_plan::Storage::DeviceBound)?;
    // Written and verified, the service holding the key: nothing yet makes
    // the disk bootable.
    require_table(device, false)?;
    report(
        std::io::stdout(),
        format_args!("{ENCRYPTED_NO_TABLE_MARKER} {uuid} {device}"),
    )?;
    let key = match exchange(installer, &Request::RecoveryKey(review))? {
        Reply::RecoveryKey(sent, digits) if *sent.as_bytes() == nonce => digits,
        other => return Err(format!("the recovery key was not sent: {other:?}")),
    };
    match exchange(installer, &Request::RecoveryKey(review))? {
        Reply::Refused(Refusal::RecoveryKeySent) => {}
        other => return Err(format!("a second ask was not refused as sent: {other:?}")),
    }
    if cut {
        report(
            std::io::stdout(),
            format_args!("{ENCRYPTED_CUT_MARKER} {uuid} {device}"),
        )?;
        report(std::io::stdout(), format_args!("{ENCRYPTED_END_MARKER}"))?;
        // The host cuts power here: both channels open, the key unconfirmed.
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    // Every byte flipped: another review. Only an all-ones nonce, drawn
    // with chance 2^-256, would flip to the zero one, refused loudly here.
    let stale = nonce.map(|byte| !byte);
    match exchange(
        installer,
        &Request::AcknowledgeRecovery(ReviewNonce::new(stale)?),
    )? {
        Reply::Refused(Refusal::StaleReview) => {}
        other => {
            return Err(format!(
                "another review's acknowledgement was not refused as stale: {other:?}"
            ))
        }
    }
    match exchange(installer, &Request::Status)? {
        Reply::Status(State::Running(running, Phase::RecoveryKey))
            if *running.as_bytes() == nonce => {}
        other => {
            return Err(format!(
                "a stale acknowledgement ended the phase: {other:?}"
            ))
        }
    }
    match exchange(installer, &Request::AcknowledgeRecovery(review))? {
        Reply::Status(State::Running(running, Phase::RecoveryKey))
            if *running.as_bytes() == nonce => {}
        other => return Err(format!("the acknowledgement was not taken: {other:?}")),
    }
    report(
        std::io::stdout(),
        format_args!("{RECOVERY_ACKNOWLEDGED_MARKER}"),
    )?;
    poll_installation(installer, nonce, &mut phases, None)?;
    require_phase_order(&phases, installation_plan::Storage::DeviceBound)?;
    require_finished(&mut service.authority, nonce)?;
    Ok((uuid, key))
}

/// The key with its last digit changed: well formed, and not the key.
fn mistyped(key: &RecoveryDigits) -> Result<RecoveryDigits, String> {
    let mut digits = *key.as_bytes();
    let wrong = match digits.last_mut() {
        Some(last) => {
            *last = b'0' + last.wrapping_sub(b'0').wrapping_add(1) % 10;
            RecoveryDigits::new(&digits)
        }
        None => Err("an empty recovery key".into()),
    };
    installation_protocol::scrub(&mut digits);
    wrong
}

/// With `present`, both of `device`'s GPT ranges hold bytes (the host's
/// seeded table); without, neither holds a byte. Read without a claim: the
/// service holds the disk's.
fn require_table(device: &str, present: bool) -> Result<(), String> {
    let name = device.strip_prefix("/dev/").ok_or("invalid target path")?;
    let sector = required_attribute(
        &Path::new("/sys/class/block")
            .join(name)
            .join("queue/logical_block_size"),
    )?
    .parse::<u64>()
    .map_err(|_| "invalid target sector size")?;
    let mut file = File::open(device).map_err(|error| format!("open {device}: {error}"))?;
    let len = file
        .seek(SeekFrom::End(0))
        .map_err(|error| format!("size {device}: {error}"))?;
    for (copy, offset, bytes) in table_ranges(len, sector)? {
        let mut range = vec![0; usize::try_from(bytes).map_err(|_| "GPT range overflow")?];
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(&mut range))
            .map_err(|error| format!("read the {copy} table range of {device}: {error}"))?;
        let written = range.iter().any(|byte| *byte != 0);
        if written != present {
            return Err(if present {
                format!("the {copy} table range of {device} holds no seeded table")
            } else {
                format!(
                    "the {copy} table range of {device} is written before the recovery key \
                     is confirmed"
                )
            });
        }
    }
    Ok(())
}

/// A disk's two GPT ranges at `sector` bytes per sector: the primary's
/// protective MBR, header and entry array, and the backup's array and
/// header ending the disk.
fn table_ranges(len: u64, sector: u64) -> Result<[(&'static str, u64, u64); 2], String> {
    let primary = sector
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(GPT_ENTRY_BYTES))
        .ok_or("GPT range overflow")?;
    let backup = sector
        .checked_add(GPT_ENTRY_BYTES)
        .ok_or("GPT range overflow")?;
    let start = len
        .checked_sub(backup)
        .filter(|start| *start >= primary)
        .ok_or("the disk is smaller than its two GPT ranges")?;
    Ok([("primary", 0, primary), ("backup", start, backup)])
}

/// The recovery key as a disk or a command line could carry it: its
/// passphrase digits, its hyphen-grouped display form and the same groups
/// joined by spaces, as the selector accepts it; zeroed on drop.
pub(super) struct Needles {
    passphrase: Box<[u8; RECOVERY_DIGITS]>,
    display: Box<[u8; DISPLAY_BYTES]>,
    spaced: Box<[u8; DISPLAY_BYTES]>,
}

impl Needles {
    pub(super) fn new(key: &RecoveryDigits) -> Self {
        let mut passphrase = Box::new([0; RECOVERY_DIGITS]);
        passphrase.copy_from_slice(key.as_bytes());
        let mut display = Box::new([b'-'; DISPLAY_BYTES]);
        let mut spaced = Box::new([b' '; DISPLAY_BYTES]);
        for (index, digit) in key.as_bytes().iter().enumerate() {
            let at = index + index / GROUP_DIGITS;
            for form in [&mut display, &mut spaced] {
                if let Some(slot) = form.get_mut(at) {
                    *slot = *digit;
                }
            }
        }
        Self {
            passphrase,
            display,
            spaced,
        }
    }

    pub(super) fn found_in(&self, haystack: &[u8]) -> bool {
        contains(haystack, &self.passphrase[..])
            || contains(haystack, &self.display[..])
            || contains(haystack, &self.spaced[..])
    }
}

impl Drop for Needles {
    fn drop(&mut self) {
        installation_protocol::scrub(&mut self.passphrase[..]);
        installation_protocol::scrub(&mut self.display[..]);
        installation_protocol::scrub(&mut self.spaced[..]);
    }
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else {
        return true;
    };
    let mut at = 0;
    while let Some(found) = haystack
        .get(at..)
        .and_then(|rest| rest.iter().position(|byte| *byte == first))
    {
        let start = at.saturating_add(found);
        if haystack.get(start..start.saturating_add(needle.len())) == Some(needle) {
            return true;
        }
        at = start.saturating_add(1);
    }
    false
}

/// Every byte of `device` (the whole disk: the ESP, the LUKS2 header and
/// the ciphertext alike; or the opened mapping's plaintext), read in order with an overlap no form of the key fits in; returns
/// the bytes read.
fn require_key_absent(device: &str, needles: &Needles) -> Result<u64, String> {
    require_absent(device, DISPLAY_BYTES - 1, &|window| {
        needles.found_in(window).then_some("the recovery key")
    })
}

/// Every byte of `device` read in order, each window overlapping the last
/// by `keep` bytes, so a needle of up to `keep + 1` bytes split across two
/// reads is still seen; `found` names what a window holds, if anything.
/// Returns the bytes read.
pub(super) fn require_absent(
    device: &str,
    keep: usize,
    found: &dyn Fn(&[u8]) -> Option<&'static str>,
) -> Result<u64, String> {
    const CHUNK: usize = 4 << 20;
    let mut file = File::open(device).map_err(|error| format!("open {device}: {error}"))?;
    let mut buffer = vec![0; keep + CHUNK];
    let mut carried = 0;
    let mut total = 0u64;
    loop {
        let free = buffer.get_mut(carried..).ok_or("scan buffer overflow")?;
        let read = file
            .read(free)
            .map_err(|error| format!("read {device}: {error}"))?;
        if read == 0 {
            return Ok(total);
        }
        total = total.saturating_add(read as u64);
        let filled = carried + read;
        let window = buffer.get(..filled).ok_or("scan buffer overflow")?;
        if let Some(what) = found(window) {
            return Err(format!("{what} is on {device} near byte {total}"));
        }
        let start = filled.saturating_sub(keep);
        buffer.copy_within(start..filled, 0);
        carried = filled - start;
    }
}

/// The verified root's luks with `input` on standard input and an
/// empty environment, its output on the console; its exit code.
pub(super) fn luks(args: &[&str], input: &[u8]) -> Result<Option<i32>, String> {
    let mut child = Command::new(TD_LUKS)
        .args(args)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| format!("start luks {}: {error}", args.join(" ")))?;
    // Dropped at the end of the statement, which closes the child's input.
    let fed = child
        .stdin
        .take()
        .ok_or("luks stdin is unavailable")
        .and_then(|mut stdin| stdin.write_all(input).map_err(|_| "feed luks"));
    let status = child
        .wait()
        .map_err(|error| format!("wait for luks: {error}"))?;
    fed?;
    Ok(status.code())
}

/// The installed volume, found among the disk's partitions in the kernel's
/// block inventory: keyslot 0 opens with the key the service sent and no
/// keyslot with a mistyped one; opened, it holds the published deployment
/// and the settings, and no byte of it holds the key. The mapping is
/// closed, as device-mapper answers, whatever happened. Returns the volume
/// partition and the mapping's bytes read.
fn open_installed(
    device: &str,
    key: &RecoveryDigits,
    needles: &Needles,
    id: &str,
) -> Result<(String, u64), String> {
    applet(&["reread-partitions", device])?;
    let (_, volume) = partitions(device)?;
    let test = |slot: &str, input: &[u8]| luks(&["test", slot, &volume], input);
    match test("0", key.as_bytes())? {
        Some(0) => {}
        other => {
            return Err(format!(
                "the recovery key does not open keyslot 0: {other:?}"
            ))
        }
    }
    let wrong = mistyped(key)?;
    match test("0", wrong.as_bytes())? {
        Some(BAD_PASSPHRASE) => {}
        other => return Err(format!("a mistyped key was not refused: {other:?}")),
    }
    drop(wrong);
    match luks(&["open", &volume, MAPPING], key.as_bytes())? {
        Some(0) => {}
        other => {
            return Err(format!(
                "the recovery key does not open {volume}: {other:?}"
            ))
        }
    }
    let mapped = format!("/dev/mapper/{MAPPING}");
    let inspected = require_key_absent(&mapped, needles)
        .and_then(|bytes| inspect_volume(&mapped, id).map(|()| bytes));
    let closed = luks(&["close", MAPPING], &[])
        .and_then(|_| luks(&["status", MAPPING], &[]))
        .and_then(|code| match code {
            Some(INACTIVE) => Ok(()),
            other => Err(format!(
                "the mapping {MAPPING} survives its close: {other:?}"
            )),
        });
    let mapped = inspected?;
    closed?;
    Ok((volume, mapped))
}

/// The destination's partitions as the kernel lists them under the disk:
/// exactly 1 and 2, as `/dev` paths.
pub(super) fn partitions(device: &str) -> Result<(String, String), String> {
    let name = device.strip_prefix("/dev/").ok_or("invalid target path")?;
    let disk = Path::new("/sys/class/block").join(name);
    let mut found = Vec::new();
    for entry in fs::read_dir(&disk).map_err(|error| format!("list {}: {error}", disk.display()))? {
        let entry = entry.map_err(|error| format!("read {}: {error}", disk.display()))?;
        // A partition is a directory named after its disk; the disk's own
        // attributes are files beside it.
        let child = entry.file_name();
        let directory = entry
            .file_type()
            .map_err(|error| format!("inspect {}: {error}", entry.path().display()))?
            .is_dir();
        if !directory || !child.as_bytes().starts_with(name.as_bytes()) {
            continue;
        }
        let Some(number) = attribute(&entry.path().join("partition"), true)? else {
            continue;
        };
        let number = number
            .parse::<u32>()
            .map_err(|_| format!("invalid partition number under {name}"))?;
        let child = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("non-UTF-8 partition under {name}"))?;
        found.push((number, child));
    }
    found.sort();
    match found.as_slice() {
        [(1, esp), (2, volume)] => Ok((format!("/dev/{esp}"), format!("/dev/{volume}"))),
        _ => Err(format!(
            "{device} does not hold exactly partitions 1 and 2: {found:?}"
        )),
    }
}

/// Inside the opened volume: td-boot verifies the current deployment as
/// the one validated, and `@var` holds the reviewed settings.
fn inspect_volume(mapped: &str, id: &str) -> Result<(), String> {
    command("/bin/td-boot", &["mount-root", mapped, "/volume"])?;
    let verified = Command::new("/bin/td-boot")
        .args(["verify", "/volume"])
        .output()
        .map_err(|error| format!("run td-boot verify: {error}"));
    let unmounted = applet(&["umount", "/volume"]);
    let verified = verified?;
    unmounted?;
    let line = String::from_utf8_lossy(&verified.stdout);
    if !verified.status.success() || !line.starts_with(&format!("current {id} ")) {
        return Err(format!(
            "the installed volume does not verify the deployment {id}: {} {line:?} {}",
            verified.status,
            String::from_utf8_lossy(&verified.stderr).trim_end()
        ));
    }
    command("/bin/td-boot", &["mount-var", mapped, "/state"])?;
    let settings = check_timezone(Path::new("/state"))
        .and_then(|()| check_hostname(Path::new("/state")))
        .and_then(|()| check_username(Path::new("/state")));
    let unmounted = applet(&["umount", "/state"]);
    settings?;
    unmounted
}

/// What the sampler saw of `/proc` while the service ran.
#[derive(Clone, Default)]
struct Samples {
    cmdlines: BTreeSet<Vec<u8>>,
    /// The distinct command lines whose program is named luks.
    luks: BTreeSet<Vec<u8>>,
    /// luks processes seen with a nonempty environment.
    environments: usize,
}

/// Samples every process's command line, and each td-luks's
/// environment, every two milliseconds on its own thread until finished.
struct Sampler {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Result<Samples, String>>>,
}

impl Sampler {
    fn start() -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("cmdline-sampler".into())
            .spawn(move || sample(&flag))
            .map_err(|error| format!("start the command-line sampler: {error}"))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    fn finish(mut self) -> Result<Samples, String> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread
            .take()
            .ok_or("the command-line sampler is gone")?
            .join()
            .map_err(|_| "the command-line sampler failed")?
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A `/proc` file of at most `MAX_SAMPLE_BYTES`; `None` when the process
/// is gone. A longer file refuses, so no line escapes the check unread.
fn sampled(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let Ok(file) = File::open(path) else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_SAMPLE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Ok(None);
    }
    if bytes.len() as u64 > MAX_SAMPLE_BYTES {
        return Err(format!("{} exceeds the sampler's bound", path.display()));
    }
    Ok(Some(bytes))
}

fn sample(stop: &AtomicBool) -> Result<Samples, String> {
    let mut samples = Samples::default();
    while !stop.load(Ordering::Relaxed) {
        for entry in fs::read_dir("/proc").map_err(|error| format!("list /proc: {error}"))? {
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_name().as_bytes().iter().all(u8::is_ascii_digit) {
                continue;
            }
            let path = entry.path();
            // Empty for a kernel thread or a process exiting.
            let Some(cmdline) = sampled(&path.join("cmdline"))?.filter(|line| !line.is_empty())
            else {
                continue;
            };
            let program = cmdline.split(|byte| *byte == 0).next().unwrap_or_default();
            if Path::new(OsStr::from_bytes(program)).file_name() == Some(OsStr::new("td-luks")) {
                if sampled(&path.join("environ"))?.is_some_and(|environ| !environ.is_empty()) {
                    samples.environments += 1;
                }
                samples.luks.insert(cmdline.clone());
            }
            if samples.cmdlines.len() >= MAX_SAMPLES && !samples.cmdlines.contains(&cmdline) {
                return Err("the sampler saw too many distinct command lines".into());
            }
            samples.cmdlines.insert(cmdline);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(samples)
}

/// No sampled command line holds the key, luks was seen running,
/// each time as exactly one of td-install's argument lists and always
/// with an empty environment. Returns the invocations seen, comma-joined.
fn require_key_unsampled(
    samples: &Samples,
    needles: &Needles,
    uuid: &str,
) -> Result<String, String> {
    if samples.cmdlines.iter().any(|line| needles.found_in(line)) {
        return Err("a command line sampled during the installation holds the recovery key".into());
    }
    if samples.luks.is_empty() {
        return Err("no luks command line was sampled while the service ran".into());
    }
    let mut seen = BTreeSet::new();
    for line in &samples.luks {
        // The program, then its arguments.
        let words: Vec<&[u8]> = line
            .strip_suffix(&[0])
            .unwrap_or(line)
            .split(|byte| *byte == 0)
            .skip(1)
            .collect();
        let Some(name) = invocation(&words, uuid) else {
            return Err(format!(
                "a sampled luks command line is none of td-install's: {} words",
                words.len()
            ));
        };
        seen.insert(name);
    }
    if samples.environments != 0 {
        return Err(format!(
            "{} sampled luks processes had an environment",
            samples.environments
        ));
    }
    Ok(seen.into_iter().collect::<Vec<_>>().join(","))
}

/// One word of a documented luks argument list.
#[derive(Clone, Copy)]
enum Word {
    /// Exactly these bytes.
    Is(&'static str),
    /// The loop over the volume: `/dev/loopN`.
    Loop,
    /// The service's mapping: `td-install-` and 16 lowercase hex digits.
    Mapping,
    /// The new key's descriptor: `/proc/PID/fd/N`.
    Descriptor,
    /// The plan's volume UUID.
    Uuid,
    /// Keyslot 0 or 1.
    Slot,
}

use Word::{Descriptor, Is, Loop, Mapping, Slot, Uuid};

/// td-install's luks argument lists after the program (td-install
/// `device_bound`: `format_args`, `add_key_args`, `token_import_args`,
/// `open_args`, `test_args`, `close_args`, `status_args`), by name. A
/// secret in any encoding matches none of their words.
const INVOCATIONS: &[(&str, &[Word])] = &[
    ("format", &[Is("format"), Uuid, Is("td-system"), Loop]),
    (
        "add-key",
        &[Is("add-key"), Is("0"), Is("1"), Loop, Descriptor],
    ),
    ("token-import", &[Is("token-import"), Is("0"), Loop]),
    ("open", &[Is("open"), Loop, Mapping]),
    ("test", &[Is("test"), Slot, Loop]),
    ("close", &[Is("close"), Mapping]),
    ("status", &[Is("status"), Mapping]),
];

/// The name of the documented argument list `words` is exactly, if any.
fn invocation(words: &[&[u8]], uuid: &str) -> Option<&'static str> {
    INVOCATIONS.iter().find_map(|(name, list)| {
        (list.len() == words.len()
            && list
                .iter()
                .zip(words)
                .all(|(expected, word)| matches(*expected, word, uuid)))
        .then_some(*name)
    })
}

fn matches(expected: Word, word: &[u8], uuid: &str) -> bool {
    fn number(digits: &[u8]) -> bool {
        (1..=7).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit)
    }
    match expected {
        Is(text) => word == text.as_bytes(),
        Loop => word.strip_prefix(b"/dev/loop").is_some_and(number),
        Mapping => word.strip_prefix(b"td-install-").is_some_and(|tag| {
            tag.len() == 16
                && tag
                    .iter()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
        }),
        Descriptor => word.strip_prefix(b"/proc/").is_some_and(|rest| {
            rest.iter()
                .position(|byte| *byte == b'/')
                .is_some_and(|slash| {
                    let (pid, fd) = rest.split_at(slash);
                    number(pid) && fd.strip_prefix(b"/fd/").is_some_and(number)
                })
        }),
        Uuid => word == uuid.as_bytes(),
        Slot => word == b"0" || word == b"1",
    }
}

/// Without a TPM the service reviews unencrypted storage, its plan
/// recording the TPM probe failed and the keyboard console found: nothing
/// refuses. The review is withdrawn by closing its channels, so the service
/// exits successfully and the disk is left as it was.
pub(super) fn review_without_tpm(device: &str) -> Result<(), String> {
    for node in ["/dev/tpm0", "/dev/tpmrm0"] {
        match fs::symlink_metadata(node) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(format!("the no-TPM leg has {node}")),
            Err(error) => return Err(format!("inspect {node}: {error}")),
        }
    }
    let before = canaries(device)?;
    let media = mount_source(device)?;
    let (deployment, id) = source_deployment()?;
    mount_system_root()?;
    bind_root_store()?;
    record_deployment(&id)?;
    let mut service = Service::start(Stdio::inherit())?;
    let basis = installation_plan::Basis::new(false, true);
    let reviewed = review_installation(&mut service, device, media, deployment, basis);
    service.finish(reviewed)?;
    if canaries(device)? != before {
        return Err("the withdrawn review changed the disk".into());
    }
    command("/bin/umount", &["/td/store"])?;
    report(std::io::stdout(), format_args!("{NO_TPM_MARKER}"))
}

/// With the TPM and without a keyboard console (no display device, or no
/// keyboard), the service reviews unencrypted storage and installs it.
pub(super) fn install_without_console(device: &str) -> Result<(), String> {
    let media = mount_source(device)?;
    let (deployment, id) = source_deployment()?;
    mount_system_root()?;
    let loops = bound_loops()?;
    bind_root_store()?;
    let basis = installation_plan::Basis::new(true, false);
    let uuid = served_install(device, media, deployment, &id, basis)?;
    if bound_loops()? != loops {
        return Err("the installation left a loop device bound".into());
    }
    command("/bin/umount", &["/td/store"])?;
    applet(&["sync"])?;
    report(
        std::io::stdout(),
        format_args!("{NO_CONSOLE_MARKER} {uuid} {device}"),
    )?;
    report(std::io::stdout(), format_args!("{ENCRYPTED_END_MARKER}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    const KEY: &[u8; RECOVERY_DIGITS] = b"123456789012345678901234567890123456789012345678";

    #[test]
    fn a_mistyped_key_differs_only_in_its_last_digit() {
        let key = RecoveryDigits::new(KEY).unwrap();
        let wrong = mistyped(&key).unwrap();
        assert_ne!(wrong, key);
        assert_eq!(wrong.as_bytes()[..47], KEY[..47]);
        assert_eq!(wrong.as_bytes()[47], b'9');
        let nine = RecoveryDigits::new(&[b'9'; RECOVERY_DIGITS]).unwrap();
        assert_eq!(mistyped(&nine).unwrap().as_bytes()[47], b'0');
    }

    #[test]
    fn needles_find_the_passphrase_and_its_grouped_forms_only() {
        let needles = Needles::new(&RecoveryDigits::new(KEY).unwrap());
        assert_eq!(
            &needles.display[..],
            b"123456-789012-345678-901234-567890-123456-789012-345678"
        );
        let mut haystack = b"prefix ".to_vec();
        haystack.extend_from_slice(KEY);
        assert!(needles.found_in(&haystack));
        assert!(needles.found_in(b"x123456-789012-345678-901234-567890-123456-789012-345678y"));
        assert!(!needles.found_in(&KEY[1..]));
        assert!(needles.found_in(b"123456 789012 345678 901234 567890 123456 789012 345678"));
        assert!(!needles.found_in(b"123456_789012_345678_901234_567890_123456_789012_345678"));
        assert!(!needles.found_in(b""));
    }

    #[test]
    fn contains_finds_a_needle_at_every_position() {
        assert!(contains(b"abc", b"abc"));
        assert!(contains(b"aabc", b"abc"));
        assert!(contains(b"xxab", b"ab"));
        assert!(!contains(b"xxa", b"ab"));
        assert!(!contains(b"", b"a"));
        assert!(contains(b"a", b""));
    }

    #[test]
    fn table_ranges_cover_both_gpt_copies_at_either_sector_size() {
        assert_eq!(
            table_ranges(1 << 30, 512).unwrap(),
            [
                ("primary", 0, 34 * 512),
                ("backup", (1 << 30) - 33 * 512, 33 * 512)
            ]
        );
        assert_eq!(
            table_ranges(1 << 30, 4096).unwrap(),
            [
                ("primary", 0, 6 * 4096),
                ("backup", (1 << 30) - 5 * 4096, 5 * 4096)
            ]
        );
        assert!(table_ranges(67 * 512 - 1, 512).is_err());
        assert!(table_ranges(67 * 512, 512).is_ok());
    }

    #[test]
    fn the_key_scan_finds_a_key_split_across_reads() {
        let dir =
            std::env::temp_dir().join(format!("td-install-qemu-test-scan-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let needles = Needles::new(&RecoveryDigits::new(KEY).unwrap());
        let clean = dir.join("clean");
        let mut bytes = vec![0x5a; (4 << 20) + 100];
        fs::write(&clean, &bytes).unwrap();
        assert_eq!(
            require_key_absent(clean.to_str().unwrap(), &needles).unwrap(),
            bytes.len() as u64
        );
        // Straddling the first read's end, and in display form.
        let at = (4 << 20) - 20;
        bytes[at..at + DISPLAY_BYTES].copy_from_slice(&needles.display[..]);
        let dirty = dir.join("dirty");
        fs::write(&dirty, &bytes).unwrap();
        assert!(require_key_absent(dirty.to_str().unwrap(), &needles).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sampled_lines_holding_the_key_or_no_luks_refuse() {
        const UUID: &str = "5a5a5a5a-5a5a-405a-805a-5a5a5a5a5a5a";
        let needles = Needles::new(&RecoveryDigits::new(KEY).unwrap());
        let mut samples = Samples::default();
        samples.cmdlines.insert(b"/bin/td-install\0serve".to_vec());
        assert!(require_key_unsampled(&samples, &needles, UUID).is_err());
        let program = "/root-image/bin/td-luks";
        let format = format!("format {UUID} td-system /dev/loop0");
        let lines = [
            format.as_str(),
            "add-key 0 1 /dev/loop0 /proc/812/fd/5",
            "token-import 0 /dev/loop0",
            "open /dev/loop0 td-install-0123456789abcdef",
            "test 1 /dev/loop12",
            "close td-install-0123456789abcdef",
            "status td-install-0123456789abcdef",
        ];
        let argv = |line: &str| {
            let mut bytes = program.as_bytes().to_vec();
            for word in line.split(' ') {
                bytes.push(0);
                bytes.extend_from_slice(word.as_bytes());
            }
            bytes.push(0);
            bytes
        };
        for line in lines {
            samples.luks.insert(argv(line));
        }
        assert_eq!(
            require_key_unsampled(&samples, &needles, UUID).unwrap(),
            "add-key,close,format,open,status,test,token-import"
        );
        samples.environments = 1;
        assert!(require_key_unsampled(&samples, &needles, UUID).is_err());
        samples.environments = 0;
        // Each documented list with one word changed, dropped or added.
        for line in lines {
            let words: Vec<&str> = line.split(' ').collect();
            for index in 0..words.len() {
                for replacement in [
                    "6a5a5a5a-5a5a-405a-805a-5a5a5a5a5a5a",
                    "/dev/shm/aGVsbG8td29ybGQtc2VjcmV0",
                    "/proc/self/environ",
                    "--key=0123456789abcdef",
                    "/dev/loop",
                    "td-install-0123",
                    "2",
                ] {
                    if words.get(index) == Some(&replacement) {
                        continue;
                    }
                    let mut changed = words.clone();
                    changed[index] = replacement;
                    let mut odd = samples.clone();
                    odd.luks.insert(argv(&changed.join(" ")));
                    assert!(
                        require_key_unsampled(&odd, &needles, UUID).is_err(),
                        "{changed:?}"
                    );
                }
                let mut dropped = words.clone();
                dropped.remove(index);
                let mut odd = samples.clone();
                odd.luks.insert(argv(&dropped.join(" ")));
                assert!(require_key_unsampled(&odd, &needles, UUID).is_err());
            }
            let mut odd = samples.clone();
            odd.luks.insert(argv(&format!("{line} --debug")));
            assert!(require_key_unsampled(&odd, &needles, UUID).is_err());
        }
        let mut line = b"/root-image/bin/td-luks\0".to_vec();
        line.extend_from_slice(KEY);
        samples.cmdlines.insert(line);
        assert!(require_key_unsampled(&samples, &needles, UUID).is_err());
    }
}
