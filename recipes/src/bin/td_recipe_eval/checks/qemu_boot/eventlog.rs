//! Records the TPM event logs td-boot's prediction tests replay
//! (`td-boot/tests/eventlog/README`): td's OVMF boots two kernel and
//! initramfs chains from an ESP under td-vmm with td's own TPM, and the
//! guest prints the log Linux presents and the PCRs it read.
use super::native_console::{self, error, AfterMarker};
use super::native_server::child;
use super::release_delivery::fixture_temp::TempDir;
use super::{
    append_initramfs, boot_timeout, build_kernel, efi, fixture_archive, RecipeCheckRunner,
};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use td_engine::allocation::{self, Alloc};
use td_engine::cpio::{Entry, Kind};

const DONE: &str = "TD-DONE";
const BEGIN: &str = "TD-LOG-BEGIN";
const END: &str = "TD-LOG-END";
const PCR_PREFIX: &str = "TD-PCR ";
/// Each PCR the guest reads and its key in `ovmf.txt`.
const PCRS: &[(&str, &str)] = &[("4", "pcr4"), ("7", "pcr7"), ("9", "pcr9")];
/// Larger than any OVMF log Linux presents for one boot application.
const LOG_LIMIT: usize = 64 * 1024;
/// Chain b's kernel and initramfs carry this many more zero bytes:
/// Authenticode hashes the kernel's, the kernel's unpacker skips the
/// initramfs's.
const PADDING: usize = 512;
const EV_EFI_BOOT_SERVICES_APPLICATION: u32 = 0x8000_0003;
const TPM_ALG_SHA256: u16 = 0x000b;

const INIT: &str = "#!/bin/sh\n\
/bin/td-util mkdir -p /dev /proc /sys\n\
/bin/td-init mount -t devtmpfs dev /dev\n\
/bin/td-init mount -t proc proc /proc\n\
/bin/td-init mount -t sysfs sysfs /sys\n\
/bin/td-init mount -t securityfs securityfs /sys/kernel/security\n\
/bin/td-util printf '1 1 1 1\\n' > /proc/sys/kernel/printk\n\
/bin/td-util printf 'TD-LOG-BEGIN\\n'\n\
/bin/td-util od -A n -t x1 -v /sys/kernel/security/tpm0/binary_bios_measurements\n\
/bin/td-util printf 'TD-LOG-END\\n'\n\
for pcr in 4 7 9; do\n\
  /bin/td-util printf 'TD-PCR %s ' \"$pcr\"\n\
  /bin/td-util cat /sys/class/tpm/tpm0/pcr-sha256/$pcr\n\
done\n\
/bin/td-util printf 'TD-DONE\\n'\n\
exec /bin/td-util sleep 600\n";

/// The files of one chain: its context in errors, its scratch inputs and
/// the log it records.
struct Names {
    chain: &'static str,
    context: &'static str,
    kernel: &'static str,
    initrd: &'static str,
    disk: &'static str,
    vars: &'static str,
    tpm: &'static str,
    log: &'static str,
}

/// Chain a, then chain b: a's kernel and initramfs with [`PADDING`] zero
/// bytes after each.
const CHAINS: &[Names] = &[
    Names {
        chain: "a",
        context: "chain a",
        kernel: "a.efi",
        initrd: "a.initrd",
        disk: "a.img",
        vars: "a.fd",
        tpm: "a.tpm",
        log: "ovmf-a.log",
    },
    Names {
        chain: "b",
        context: "chain b",
        kernel: "b.efi",
        initrd: "b.initrd",
        disk: "b.img",
        vars: "b.fd",
        tpm: "b.tpm",
        log: "ovmf-b.log",
    },
];

/// What `record` leaves in its directory: the committed fixtures, then the
/// kernel td-boot's ignored Authenticode test reads, never committed.
const OUTPUTS: &[&str] = &["ovmf-a.log", "ovmf-b.log", "ovmf.txt", "bzImage"];

/// Boots both chains and writes [`OUTPUTS`] into `out`, which must not
/// exist yet. Everything is recorded in scratch first, so `out` appears
/// only once both chains have.
pub(crate) fn record(runner: &RecipeCheckRunner, vmm: &Path, out: &Path) -> Result<(), String> {
    let admission = runner.admission;
    let scratch = TempDir::new_in(runner.scratch_dir(), "eventlog")
        .map_err(|e| error(admission, "create event-log fixture", e))?;
    let root = scratch.path();
    let staged = child(admission, root, "out")?;
    fs::create_dir(&staged).map_err(|e| error(admission, "create the staged record", e))?;
    let (code, vars) = super::native_server::firmware(runner, root)?;
    let (kernel, initramfs) = build_kernel(runner)?;
    runner.prepare_recipe_target("td-install")?;
    let built = runner.build_plan("td-install")?;
    let installer = child(
        admission,
        &runner.ladder_out_from(&built, "td-install")?,
        "bin/td-install",
    )?;
    let archive = fixture_archive(
        admission,
        &[Entry {
            name: "init",
            mode: 0o755,
            kind: Kind::File(INIT.as_bytes()),
        }],
    )?;

    let mut record = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(child(admission, &staged, "ovmf.txt")?)
        .map_err(|e| error(admission, "create ovmf.txt", e))?;
    let mut log = allocation::filled_vec(admission, LOG_LIMIT, 0u8).map_err(|_| String::new())?;
    let mut first: Option<(PathBuf, PathBuf)> = None;
    for names in CHAINS {
        let name = names.chain;
        let context = names.context;
        let chain_kernel = child(admission, root, names.kernel)?;
        let chain_initrd = child(admission, root, names.initrd)?;
        match &first {
            None => {
                copy_padded(admission, &kernel, &chain_kernel, 0, 0o600)?;
                copy_padded(admission, &initramfs, &chain_initrd, 0, 0o600)?;
                let length = file_length(admission, &chain_initrd)?;
                append_initramfs(admission, &chain_initrd, length, &archive)?;
            }
            Some((kernel_a, initrd_a)) => {
                copy_padded(admission, kernel_a, &chain_kernel, PADDING, 0o600)?;
                copy_padded(admission, initrd_a, &chain_initrd, PADDING, 0o600)?;
            }
        }
        println!("   [record-eventlog] {context}");
        let disk = child(admission, root, names.disk)?;
        let template = child(admission, root, names.vars)?;
        let tpm = child(admission, root, names.tpm)?;
        efi::write_disk(&installer, &disk, Some((&chain_kernel, &chain_initrd)))?;
        efi::copy_input(&vars, &template)?;
        let mut command = Command::new(vmm);
        command
            .arg("--ovmf")
            .arg(&code)
            .arg(&template)
            .args(["--memory-mib", "512", "--disk-ro"])
            .arg(&disk)
            .arg("--tpm")
            .arg(&tpm);
        let result = native_console::boot_to_marker(
            admission,
            command,
            DONE,
            boot_timeout(),
            AfterMarker::AllowReset,
        )
        .map_err(|reason| native_console::context(admission, context, reason))?;
        let used = console_log(&result.console, &mut log).map_err(|reason| {
            let mut report = error(admission, context, reason);
            let console = result.console.as_bytes();
            let tail = console
                .get(console.len().saturating_sub(4000)..)
                .unwrap_or_default();
            match native_console::append_console(admission, &mut report, "\n", tail, "") {
                Ok(()) => report,
                Err(refused) => refused,
            }
        })?;
        let bytes = log.get(..used).ok_or_else(String::new)?;
        fs::write(child(admission, &staged, names.log)?, bytes)
            .map_err(|e| error(admission, "write the event log", e))?;
        let mut line = |key: &str, value: &[u8]| {
            [name.as_bytes(), b" ", key.as_bytes(), b" ", value, b"\n"]
                .iter()
                .try_for_each(|part| record.write_all(part))
                .map_err(|e| error(admission, "write ovmf.txt", e))
        };
        for (pcr, key) in PCRS {
            let value = console_pcr(&result.console, pcr)
                .ok_or_else(|| error(admission, context, "a PCR is missing from the console"))?;
            line(key, &value.as_bytes())?;
        }
        line(
            "kernel-sha256",
            &hex(&file_digest(admission, &chain_kernel)?),
        )?;
        let digest = application(bytes).map_err(|reason| error(admission, context, reason))?;
        line("application", &hex(&digest))?;
        line("initrd", &hex(&file_digest(admission, &chain_initrd)?))?;
        if first.is_none() {
            first = Some((chain_kernel, chain_initrd));
        }
    }
    record
        .sync_all()
        .map_err(|e| error(admission, "sync ovmf.txt", e))?;
    copy_padded(
        admission,
        &kernel,
        &child(admission, &staged, "bzImage")?,
        0,
        0o644,
    )?;

    fs::create_dir(out).map_err(|e| error(admission, "create the record directory", e))?;
    let published = OUTPUTS.iter().try_for_each(|name| {
        copy_padded(
            admission,
            &child(admission, &staged, name)?,
            &child(admission, out, name)?,
            0,
            0o644,
        )
    });
    if let Err(reason) = published {
        let _ = fs::remove_dir_all(out);
        return Err(reason);
    }
    println!(
        "recorded td's OVMF event logs under td-vmm with td's TPM, and chain a's \
         kernel as bzImage, into {}",
        out.display()
    );
    Ok(())
}

fn file_length(admission: &Alloc, path: &Path) -> Result<usize, String> {
    let length = fs::metadata(path)
        .map_err(|e| error(admission, "fixture metadata", e))?
        .len();
    usize::try_from(length).map_err(|e| error(admission, "fixture length", e))
}

/// Copies `source` to a new `destination` of `mode`, followed by `padding`
/// (at most [`PADDING`]) zero bytes.
fn copy_padded(
    admission: &Alloc,
    source: &Path,
    destination: &Path,
    padding: usize,
    mode: u32,
) -> Result<(), String> {
    let zeros = [0; PADDING];
    let zeros = zeros.get(..padding).ok_or_else(String::new)?;
    let (input, length) = efi::input(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(destination)
        .map_err(|e| error(admission, "create a recording file", e))?;
    let copied = std::io::copy(&mut input.take(length), &mut output)
        .map_err(|e| error(admission, "copy a recording file", e))?;
    if copied != length {
        return Err(error(
            admission,
            "copy a recording file",
            "its source shortened during the copy",
        ));
    }
    output
        .write_all(zeros)
        .and_then(|()| output.sync_all())
        .map_err(|e| error(admission, "write a recording file", e))
}

fn file_digest(admission: &Alloc, path: &Path) -> Result<[u8; 32], String> {
    let file = fs::File::open(path).map_err(|e| error(admission, "open a chain file", e))?;
    td_engine::sha256::reader_digest(file).map_err(|e| error(admission, "hash a chain file", e))
}

fn hex(digest: &[u8; 32]) -> [u8; 64] {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0; 64];
    for ([high, low], byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(digest) {
        *high = DIGITS.get(usize::from(byte >> 4)).copied().unwrap_or(b'0');
        *low = DIGITS.get(usize::from(byte & 15)).copied().unwrap_or(b'0');
    }
    out
}

/// The bytes the guest printed between [`BEGIN`] and [`END`], decoded into
/// `log`; returns how many it holds.
fn console_log(console: &str, log: &mut [u8]) -> Result<usize, &'static str> {
    let mut lines = console.lines().map(|line| line.trim_end_matches('\r'));
    if !lines.by_ref().any(|line| line == BEGIN) {
        return Err("the console has no event log");
    }
    let mut used = 0;
    for line in lines {
        if line == END {
            return if used == 0 {
                Err("the event log is empty")
            } else {
                Ok(used)
            };
        }
        for token in line.split_ascii_whitespace() {
            let byte = match token.as_bytes() {
                [high, low] => nibble(*high)
                    .zip(nibble(*low))
                    .map(|(high, low)| high << 4 | low),
                _ => None,
            }
            .ok_or("the event log holds a line that is not hex bytes")?;
            let slot = log
                .get_mut(used)
                .ok_or("the event log is larger than any OVMF writes")?;
            *slot = byte;
            used += 1;
        }
    }
    Err("the event log has no end")
}

fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// The lowercase SHA-256 value the guest read for `pcr`.
fn console_pcr<'a>(console: &'a str, pcr: &str) -> Option<PcrValue<'a>> {
    let mut found = console.lines().filter_map(|line| {
        let rest = line.trim_end_matches('\r').strip_prefix(PCR_PREFIX)?;
        let (index, value) = rest.split_once(' ')?;
        (index == pcr).then_some(value.trim())
    });
    let value = found.next()?;
    let valid = value.len() == 64 && value.bytes().all(|b| nibble(b).is_some());
    (valid && found.next().is_none()).then_some(PcrValue(value))
}

struct PcrValue<'a>(&'a str);

impl PcrValue<'_> {
    fn as_bytes(&self) -> [u8; 64] {
        let mut out = [0; 64];
        for (slot, byte) in out.iter_mut().zip(self.0.bytes()) {
            *slot = byte.to_ascii_lowercase();
        }
        out
    }
}

/// The SHA-256 digest of the log's one PCR 4 boot-application event, the
/// value td-boot's tests require its own Authenticode to reproduce.
fn application(log: &[u8]) -> Result<[u8; 32], &'static str> {
    const MALFORMED: &str = "the event log is malformed";
    let u16_at = |at: usize| -> Result<u16, &'static str> {
        log.get(at..at + 2)
            .and_then(|b| b.try_into().ok())
            .map(u16::from_le_bytes)
            .ok_or(MALFORMED)
    };
    let u32_at = |at: usize| -> Result<usize, &'static str> {
        log.get(at..at + 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes)
            .map(|v| v as usize)
            .ok_or(MALFORMED)
    };
    // The SHA-1 Spec ID event header names each algorithm's digest size.
    let spec_size = u32_at(28)?;
    let spec = 32;
    let count = u32_at(spec + 24)?;
    let size_of = |algorithm: u16| -> Result<usize, &'static str> {
        for i in 0..count {
            let at = spec + 28 + 4 * i;
            if u16_at(at)? == algorithm {
                return u16_at(at + 2).map(usize::from);
            }
        }
        Err(MALFORMED)
    };
    let mut at = spec.checked_add(spec_size).ok_or(MALFORMED)?;
    let mut found = None;
    while at < log.len() {
        let pcr = u32_at(at)?;
        let kind = u32_at(at + 4)?;
        let digests = u32_at(at + 8)?;
        at += 12;
        let mut sha256 = None;
        for _ in 0..digests {
            let algorithm = u16_at(at)?;
            let size = size_of(algorithm)?;
            if algorithm == TPM_ALG_SHA256 {
                sha256 = log
                    .get(at + 2..at + 2 + size)
                    .and_then(|d| <[u8; 32]>::try_from(d).ok());
            }
            at = at.checked_add(2 + size).ok_or(MALFORMED)?;
        }
        let data = u32_at(at)?;
        at = at
            .checked_add(4)
            .and_then(|at| at.checked_add(data))
            .ok_or(MALFORMED)?;
        if pcr == 4 && kind == EV_EFI_BOOT_SERVICES_APPLICATION as usize {
            if found.is_some() {
                return Err("the event log measures more than one boot application");
            }
            found = Some(sha256.ok_or("the boot application has no SHA-256 digest")?);
        }
    }
    if at != log.len() {
        return Err(MALFORMED);
    }
    found.ok_or("the event log measures no boot application")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Spec ID event naming SHA-1 and SHA-256, then `events`.
    fn log(events: &[(u32, u32, [u8; 32])]) -> Vec<u8> {
        let mut spec = Vec::new();
        spec.extend_from_slice(b"Spec ID Event03\0");
        spec.extend_from_slice(&[0; 8]);
        spec.extend_from_slice(&2u32.to_le_bytes());
        spec.extend_from_slice(&[0x04, 0x00, 20, 0, 0x0b, 0x00, 32, 0]);
        spec.push(0);
        let mut out = Vec::new();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&[0; 20]);
        out.extend_from_slice(&(spec.len() as u32).to_le_bytes());
        out.extend_from_slice(&spec);
        for (pcr, kind, digest) in events {
            out.extend_from_slice(&pcr.to_le_bytes());
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&2u32.to_le_bytes());
            out.extend_from_slice(&0x0004u16.to_le_bytes());
            out.extend_from_slice(&[0; 20]);
            out.extend_from_slice(&0x000bu16.to_le_bytes());
            out.extend_from_slice(digest);
            out.extend_from_slice(&3u32.to_le_bytes());
            out.extend_from_slice(b"abc");
        }
        out
    }

    #[test]
    fn the_one_boot_application_is_found() {
        let bytes = log(&[
            (7, 4, [1; 32]),
            (4, EV_EFI_BOOT_SERVICES_APPLICATION, [9; 32]),
            (4, 4, [2; 32]),
        ]);
        assert_eq!(application(&bytes), Ok([9; 32]));
    }

    #[test]
    fn none_two_or_a_cut_log_are_refused() {
        assert!(application(&log(&[(7, 4, [1; 32])])).is_err());
        let two = log(&[
            (4, EV_EFI_BOOT_SERVICES_APPLICATION, [9; 32]),
            (4, EV_EFI_BOOT_SERVICES_APPLICATION, [8; 32]),
        ]);
        assert!(application(&two).is_err());
        let one = log(&[(4, EV_EFI_BOOT_SERVICES_APPLICATION, [9; 32])]);
        for cut in 1..one.len() {
            assert!(application(&one[..cut]).is_err(), "{cut}");
        }
    }

    #[test]
    fn the_console_log_and_pcrs_are_read() {
        let pcr = "AB".repeat(32);
        let console = format!(
            "boot noise\r\n{BEGIN}\r\n 00 01 fe\r\n ff\r\n{END}\r\n\
             {PCR_PREFIX}4 {pcr}\r\n{PCR_PREFIX}7 {}\n{DONE}\n",
            "0".repeat(64)
        );
        let mut log = [0; 8];
        assert_eq!(console_log(&console, &mut log), Ok(4));
        assert_eq!(&log[..4], &[0, 1, 0xfe, 0xff]);
        let read = console_pcr(&console, "4").unwrap().as_bytes();
        assert_eq!(&read[..], "ab".repeat(32).as_bytes());
        assert!(console_pcr(&console, "7").is_some());
        assert!(console_pcr(&console, "9").is_none());
    }

    #[test]
    fn a_malformed_console_log_is_refused() {
        let mut log = [0; 2];
        for console in [
            "no log\n".to_string(),
            format!("{BEGIN}\n{END}\n"),
            format!("{BEGIN}\n00 0g\n{END}\n"),
            format!("{BEGIN}\n00 01 02\n{END}\n"),
            format!("{BEGIN}\n00\n"),
        ] {
            assert!(console_log(&console, &mut log).is_err(), "{console}");
        }
    }

    #[test]
    fn digests_are_written_in_lowercase_hex() {
        let mut digest = [0; 32];
        digest[0] = 0xa5;
        digest[31] = 0x0f;
        let text = hex(&digest);
        assert_eq!(&text[..2], b"a5");
        assert_eq!(&text[62..], b"0f");
    }

    #[test]
    fn the_guest_reads_exactly_the_pcrs_recorded() {
        let pcrs: Vec<&str> = PCRS.iter().map(|(pcr, _)| *pcr).collect();
        let reads = format!("for pcr in {}; do", pcrs.join(" "));
        assert_eq!(INIT.matches(&reads).count(), 1, "{reads}");
        for (pcr, key) in PCRS {
            assert_eq!(*key, format!("pcr{pcr}"));
        }
    }

    #[test]
    fn the_chains_name_distinct_files() {
        let all: Vec<&str> = CHAINS
            .iter()
            .flat_map(|c| [c.kernel, c.initrd, c.disk, c.vars, c.tpm, c.log])
            .collect();
        let unique: std::collections::BTreeSet<_> = all.iter().collect();
        assert_eq!(unique.len(), all.len());
        for chain in CHAINS {
            assert_eq!(chain.context, format!("chain {}", chain.chain));
            assert!(OUTPUTS.contains(&chain.log));
        }
    }
}
