use super::guest_screens::{Check, GuestScreens, Screen};
use super::*;
use td_engine::cpio::{Entry, Kind};

#[path = "../../../../fixtures/secret_vm.rs"]
#[allow(dead_code)]
mod fixture;
pub(crate) mod login_system;

pub(crate) const TARGETS: &[&str] = &[
    "linux-x86-64",
    "td-secret-vm-test",
    "td-secret",
    "td-init",
    "td-firstboot",
    "td-login",
    "td-compositor",
    "td-busd",
    "td-portal",
    "td-jail",
    "td-btrfs",
];

pub(crate) const SYSTEM_TARGETS: &[&str] = &["system-secret-vm-test", "td-btrfs"];

/// The system guest's two sequences, each on its own fresh volume and
/// TPM: a clean creation and recovery, and a creation whose next two
/// boots are cut around a write before a recovery from what survived.
const SYSTEM_SEQUENCES: &[&[&str]] = &[
    &["create", "recover"],
    &["create", "cut-queued", "cut-written", "recover-written"],
];

fn system_result(result: &BootResult, phase: &str, cut: bool) -> Result<(), String> {
    let cut_marker = format!("{} {phase}", fixture::SYSTEM_CUT);
    let ended = if cut {
        result.marker_killed
            && !result.exited_clean
            && result
                .console
                .lines()
                .filter(|line| super::reports_marker(line, &cut_marker))
                .count()
                == 1
            && !result.console.lines().any(|line| {
                super::reports_marker(line, SYSTEM_SHUTDOWN_MARKER)
                    || super::reports_marker(
                        line,
                        &format!("secret-fixture: {}", fixture::SYSTEM_PASS),
                    )
                    || line.starts_with("secret-fixture: test result:")
            })
    } else {
        result.exited_clean && !result.marker_killed
    };
    if !result.evidence.target
        || !ended
        || result.evidence.kernel_panic
        || result
            .console
            .lines()
            .any(|line| line.starts_with(&format!("secret-fixture: {}", fixture::FAIL)))
    {
        return Err(format!(
            "system secret {phase} failed: {}\n{}",
            result.reason,
            failure_lines(&result.console, 160)
        ));
    }
    Ok(())
}

pub(crate) fn run_system(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let system = output(runner, "system-secret-vm-test")?;
    let deployment = system.join("deployment");
    let (kernel, _, _) = verify_deployment(&deployment)?;
    let selector = verify_selector(&system.join("boot"))?;
    let identity = RunVolume::generate()?;
    // Keep large disposable disks with the private TPM scratch. TMPDIR can
    // place this runtime-only fixture on a roomier filesystem than the cache.
    let scratch = TempDir::new("td-secret-vm").map_err(|e| {
        native_console::error(runner.admission, "create secret fixture directory", e)
    })?;
    let initramfs = provision_selector(runner.admission, &selector, scratch.path(), &identity)?;
    // This provisioned selector is private host fixture input. The shipping
    // selector remains without a measurement policy.
    let policy = fixture_archive(
        runner.admission,
        &[Entry {
            name: "etc/td/boot-measurement",
            mode: 0o644,
            kind: Kind::File(b"td-selector-pcr11-v1\n"),
        }],
    )?;
    let length = fs::metadata(&initramfs)
        .map_err(|e| format!("stat selector: {e}"))?
        .len();
    let length = usize::try_from(length).map_err(|_| "selector is too large")?;
    append_initramfs(runner.admission, &initramfs, length, &policy)?;

    let (mkfs, btrfs) = build_btrfs_tools(runner)?;
    let id = crate::sha256::sha256_file(&deployment.join("manifest"))
        .map_err(|e| format!("hash system fixture manifest: {e}"))?;
    for (sequence, phases) in SYSTEM_SEQUENCES.iter().enumerate() {
        // Each sequence starts from a fresh volume and a new TPM, whose
        // state td-vmm keeps in this file across the sequence's boots.
        let volume = scratch
            .path()
            .join(format!("secret-system-{sequence}.btrfs"));
        let tpm = scratch.path().join(format!("secret-system-{sequence}.tpm"));
        create_persistent_volume(
            &deployment,
            &mkfs,
            &btrfs,
            &volume,
            &identity,
            VolumePurpose::Fixture,
        )?;
        for phase in *phases {
            system_phase(
                runner, vmm, &kernel, &initramfs, &volume, &tpm, &btrfs, &id, sequence, phase,
            )?;
        }
    }
    println!("PASS: full deployment firstboot, secure-attention enrollment and named write, jailed mail receipt, generation relocking, and cold recovery with only the second token; verified selector PCR 11 across kexec, all under td's TPM; synthetic enrollment PCR 7 and UHID fixtures, no authenticated-firmware or physical-presence claim");
    println!("PASS: td-vmm stopped abruptly after an unconsented submitted write and after an acknowledged write; cold locked startup, no ready request, old/new credential preservation and fresh recovery consent; host storage and td's TPM state retained, no host-power-loss or torn-sector claim");
    Ok(())
}

/// One boot of the system guest's sequence: a cut phase ends on its
/// word with td-vmm stopped, any other in an orderly power-off.
#[allow(clippy::too_many_arguments)]
fn system_phase(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    kernel: &Path,
    initramfs: &Path,
    volume: &Path,
    tpm: &Path,
    btrfs: &Path,
    id: &str,
    sequence: usize,
    phase: &str,
) -> Result<(), String> {
    let cut = phase.starts_with("cut-");
    let tokens = format!("td.hid-fixture=1 td.secret-system={phase}");
    let marker = if cut {
        format!("{} {phase}", fixture::SYSTEM_CUT)
    } else {
        format!("secret-fixture: {}", fixture::SYSTEM_PASS)
    };
    println!("[native-secret-system] {phase}: stock firstboot and supervised desktop");
    // Kept whether or not the phase passes.
    let console = runner
        .scratch_dir()
        .join(format!("secret-system-{sequence}-{phase}.log"));
    // The attention screens the guest asks for, checked through td-vmm's
    // display; refused captures are kept beside the console.
    let plan = GuestScreens {
        prompt: fixture::SYSTEM_SCREEN,
        answer: fixture::SYSTEM_SHOWN,
        screens: SYSTEM_CHECKS,
        order: fixture::system_screens(phase),
        keep: Some(runner.scratch_dir()),
        wake: None,
    };
    let result = native_live::boot(
        runner.admission,
        vmm,
        BootSource::Direct { kernel, initramfs },
        BootPlan {
            disk: Some(BootDisk::new(volume, false)),
            mem: SYSTEM_GUEST_MEMORY_MIB,
            target_marker: &marker,
            kill_on_marker: cut,
            extra_append: &tokens,
            user_net: false,
            audio: true,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: None,
            answers: None,
            cut: false,
            keep_console: Some(&console),
            screens: Some(&plan),
            devices: Devices::ALL,
            screen: None,
            shell: None,
        },
        Duration::from_secs(600),
        native_live::Machine {
            tpm: Some(tpm),
            ..Default::default()
        },
    )?;
    system_result(&result, phase, cut)?;
    require_selected_deployment(
        &result,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        id,
        phase,
    )?;
    if result
        .console
        .lines()
        .filter(|line| line.starts_with("td-boot: TD-BOOT-MEASURED-PCR11 "))
        .count()
        != 1
        || result
            .console
            .lines()
            .filter(|line| super::reports_marker(line, fixture::SYSTEM_PCR_VERIFIED))
            .count()
            != 1
    {
        return Err(format!(
            "system secret {phase} lacks selector measurement/readback evidence"
        ));
    }
    if !cut {
        validate_persistent_shutdown(&result, phase)?;
        check_persistent_volume(btrfs, volume)?;
    }
    println!(
        "[native-secret-system] {phase} passed in {:.2}s",
        result.elapsed.as_secs_f64()
    );
    Ok(())
}

fn output(runner: &RecipeCheckRunner, name: &str) -> Result<PathBuf, String> {
    runner.prepare_recipe_target(name)?;
    let log = runner.build_plan(name)?;
    runner.ladder_out_from(&log, name)
}

/// Every guest, in order.
pub(crate) fn run_all(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    run(runner, vmm, None)
}

pub(crate) fn run(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    only: Option<&str>,
) -> Result<(), String> {
    if let Some(name) = only {
        selected(name)?;
    }
    let chosen = |name: &str| only.is_none_or(|only| only == name);
    let (kernel, base) = build_kernel(runner)?;
    let tests = output(runner, "td-secret-vm-test")?;
    let secret = output(runner, "td-secret")?;
    let init = output(runner, "td-init")?;
    let mut files = vec![
        ("init", tests.join("bin/secret-vm-init")),
        ("bin/td-authd-tests", tests.join("bin/td-authd-tests")),
        ("bin/td-secret-tests", tests.join("bin/td-secret-tests")),
        ("bin/td-secret", secret.join("bin/td-secret")),
        ("bin/td-init", init.join("bin/td-init")),
    ];
    // The paired desktop: login-desktop's, and with the portal the TPM
    // desktop guests'.
    files.push(("bin/td-authd", tests.join("bin/td-authd")));
    let paired = [
        ("td-firstboot", "bin/td-firstboot"),
        ("td-login", "bin/td-login"),
        ("td-compositor", "bin/td-compositor"),
    ];
    let portal = [
        ("td-busd", "bin/td-busd"),
        ("td-portal", "bin/td-portal"),
        ("td-jail", "bin/td-jail"),
    ];
    for (name, destination) in paired.iter().chain(portal.iter()) {
        let built = output(runner, name)?;
        files.push((destination, built.join("bin").join(name)));
    }
    // The login power-cut guest's volume, and the TPM cold-store guests'.
    let btrfs = output(runner, "td-btrfs")?;
    files.push(("bin/mkfs.btrfs", btrfs.join("bin/mkfs.btrfs")));
    let mut contents = Vec::new();
    for (name, path) in &files {
        contents.push((
            *name,
            fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?,
        ));
    }
    let base = fs::read(&base).map_err(|e| format!("read base initramfs: {e}"))?;
    if base.len() % 4 != 0 {
        return Err("base initramfs is not four-byte aligned".into());
    }
    // The disks and TPM states the TPM guests share, this run's alone.
    let tpm_scratch = TempDir::new("td-secret-vm").map_err(|e| {
        native_console::error(runner.admission, "create secret fixture directory", e)
    })?;
    let tpm_disk = fixture_disk(tpm_scratch.path(), "sealed.img", 1_048_576)?;
    let store_disk = fixture_disk(tpm_scratch.path(), "store.img", 256 * 1024 * 1024)?;
    let recovery_disk = fixture_disk(tpm_scratch.path(), "recovery-store.img", 256 * 1024 * 1024)?;
    let cases = fixture::CASES
        .iter()
        .chain(fixture::LOGIN_CASES)
        .chain(fixture::NOTEBOOK_CASES)
        .map(|case| (case, false))
        .chain(
            fixture::TPM_CASES
                .iter()
                .chain(fixture::FIDO_CASES)
                .map(|case| (case, true)),
        )
        .filter(|((name, _), _)| chosen(name));
    let keep = runner.scratch_dir().join("login-desktop-screens");
    let screens = login_desktop_screens();
    let desktop_screens = GuestScreens {
        prompt: fixture::LOGIN_SCREEN,
        answer: fixture::LOGIN_SHOWN,
        screens: &screens,
        order: fixture::LOGIN_DESKTOP_SCREENS,
        keep: Some(&keep),
        wake: None,
    };
    let primary = tpm_scratch.path().join("primary.tpm");
    let other = tpm_scratch.path().join("other.tpm");
    for ((name, test), is_tpm) in cases {
        // One TPM for the TPM guests, so a later one opens what an
        // earlier one sealed; `tpm-other` alone has another.
        let tpm = is_tpm.then(|| {
            if *name == "tpm-other" {
                other.as_path()
            } else {
                primary.as_path()
            }
        });
        let archive = case_archive(runner, &base, &contents, name)?;
        let desktop = *name == fixture::LOGIN_DESKTOP;
        if desktop {
            // Only this run's refused captures.
            match fs::remove_dir_all(&keep) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("clear {}: {error}", keep.display()));
                }
                _ => {}
            }
            fs::create_dir_all(&keep).map_err(|e| format!("create {}: {e}", keep.display()))?;
        }
        println!("[native-secret] {name}: {test}");
        let disk = if name.starts_with("fido-cold-recovery-") {
            Some(BootDisk::new(&recovery_disk, false))
        } else if name.starts_with("fido-cold-") {
            Some(BootDisk::new(&store_disk, false))
        } else if name.starts_with("tpm-") {
            Some(BootDisk::new(&tpm_disk, *name != "tpm-seal"))
        } else {
            None
        };
        let tokens = if name.starts_with("fido-")
            || name.starts_with("login-")
            || name.starts_with("notebook-")
        {
            "td.hid-fixture=1"
        } else if is_tpm {
            "td.tpm-fixture=1"
        } else {
            "td.operation-fixture=1 td.write-intake-fixture=1"
        };
        let result = case_boot(
            runner,
            vmm,
            &kernel,
            &archive,
            CaseBoot {
                disk,
                marker: fixture::PASS,
                cut: false,
                tokens,
                screens: desktop.then_some(&desktop_screens),
                tpm,
                timeout: Duration::from_secs(if desktop { 300 } else { 180 }),
            },
        )?;
        if !result.evidence.target
            || !result.exited_clean
            || result.evidence.kernel_panic
            || result
                .console
                .lines()
                .any(|line| line.starts_with(fixture::FAIL))
        {
            return Err(format!(
                "secret VM {name} failed: {}\n{}",
                result.reason,
                failure_lines(&result.console, 80)
            ));
        }
        println!(
            "[native-secret] {name} passed in {:.2}s",
            result.elapsed.as_secs_f64()
        );
    }
    if let Some(name) = only {
        if name == fixture::LOGIN_CUT_CASE.0 {
            run_powercuts(runner, vmm, &kernel, &base, &contents)?;
        }
        println!("PASS: the selected secret guest {name} alone; no other guest ran");
        return Ok(());
    }
    run_powercuts(runner, vmm, &kernel, &base, &contents)?;
    println!("PASS: secret authority VM cases ({} fresh guests); credential intake, inspection, relocking and login-worker supervision; no token or TPM release claim", fixture::CASES.len());
    println!("PASS: login-key worker over UHID virtual keys ({} fresh guests); production discovery, HID worker and operation lock for unlock, one- and two-key enrollment, addition and removal; additions to eight and a ninth refused; wrong PIN, PIN AUTH BLOCKED until reinsertion, PIN BLOCKED, no key, two keys, a stranger key, denied presence, alwaysUv, a list too small and a credProtect probe refusal; a tampered verifier or public key and a stale signature; a record changed before token I/O or at the commit and an unshared record version, with no write; keepalives through a slow touch; simulated root acknowledgements and tier marker, no TPM, physical-presence or YubiKey claim", fixture::LOGIN_CASES.len() - 1);
    println!("PASS: login-desktop over a record the worker enrolled, the production compositor and authority checked through td-vmm's screen captures: after a blank screen only blank or lock pixels are captured until the lock surface with its hostname and username, at boot and after a restart; a wrong PIN stays locked; while locked every capture shows only lock pixels; a key not in the record is refused at identify; the UHID key and its PIN typed on a UHID keyboard unlock to the client's window; a damaged directory locks and its chord shows the cause with no worker started; unenrolled starts unlocked; sampled captures and simulated root at enrollment, no physical-presence or YubiKey claim");
    println!("PASS: login record across td-vmm stopped abruptly ({} cold boots of one disposable Btrfs @var); cuts at every publication and removal stage and after a commit leave the old record or the whole new one, an unlink done or not, synced temporaries removed by the next write, and a rename or unlink before its directory sync lost; persistent virtual keys unlock whichever record survived; guest crash only, host storage retained, no host-power-loss, write-cache flush or torn-sector claim", fixture::LOGIN_CUT_PHASES.len());
    println!("PASS: td-vtpm guest device behind td-vmm, persistent sealed key, cold reopen, changed PCR and different TPM refusal; fixture measurements only, no FIDO2 or measured-deployment claim");
    println!("PASS: virtual credential creation, proof, recovery exclusion and both recovery policies; fresh assertion before TPM unseal, replay and wrong-key refusal; no physical presence or session-release claim");
    println!("PASS: guest HID discovery, production worker, signed fixture assertion and challenge refusal through the TPM, keepalive deadline and worker cleanup; no physical USB or token presence claim");
    println!("PASS: production private enrollment, unlock and named-write workers; both recovery policies, commit cancellation, locked writes and credential readback; simulated parent acknowledgements, no desktop or physical-presence claim");
    println!("PASS: production compositor attention, root authority, public sealed-descriptor credential write and generation relocking through virtual keyboard/token devices; jailed application portal retrieval, application isolation and locked refusal; no physical-presence claim");
    println!("PASS: cold Btrfs @var credential-store reopen with retained TPM state under both recovery policies; unchanged bundle, locked jailed retrieval, fresh primary or recovery assertion and per-application readback with the primary token absent during recovery; no power-loss or physical-presence claim");
    Ok(())
}

/// The base initramfs, the guest files, and the case the fixture runs.
fn case_archive(
    runner: &RecipeCheckRunner,
    base: &[u8],
    contents: &[(&str, Vec<u8>)],
    name: &str,
) -> Result<PathBuf, String> {
    use td_engine::allocation::{push_in, with_capacity_in};
    let mut entries = with_capacity_in(
        runner.admission,
        contents.len().checked_add(1).ok_or_else(String::new)?,
    )
    .map_err(|_| String::new())?;
    for (name, bytes) in contents {
        push_in(
            runner.admission,
            &mut entries,
            Entry {
                name,
                mode: 0o755,
                kind: Kind::File(bytes),
            },
        )
        .map_err(|_| String::new())?;
    }
    push_in(
        runner.admission,
        &mut entries,
        Entry {
            name: "case",
            mode: 0o444,
            kind: Kind::File(name.as_bytes()),
        },
    )
    .map_err(|_| String::new())?;
    let appendix = fixture_archive(runner.admission, &entries)?;
    let filename =
        td_engine::allocation::format_in(runner.admission, format_args!("secret-{name}.cpio"))
            .map_err(|_| String::new())?;
    let archive = fixture_path(runner.admission, runner.scratch_dir(), &filename)?;
    let mut file = File::create(&archive)
        .map_err(|e| native_console::error(runner.admission, "create fixture archive", e))?;
    file.write_all(base)
        .and_then(|_| file.write_all(&appendix))
        .map_err(|e| native_console::error(runner.admission, "write fixture archive", e))?;
    Ok(archive)
}

/// A cut phase ends on its own marker, killed by the host; setup and the
/// final check end as every other guest does.
fn powercut_result(result: &BootResult, phase: &str) -> Result<(), String> {
    let cut = format!("{} {phase}", fixture::LOGIN_CUT);
    let cuts = |line: &&str| line.starts_with(fixture::LOGIN_CUT);
    let ended = if is_cut(phase) {
        result.marker_killed
            && !result.exited_clean
            && result.console.lines().filter(cuts).count() == 1
            && result
                .console
                .lines()
                .any(|line| super::reports_marker(line, &cut))
            && !result
                .console
                .lines()
                .any(|line| line.starts_with(fixture::PASS) || line.starts_with("test result:"))
    } else {
        result.exited_clean
            && !result.marker_killed
            && !result.console.lines().any(|line| cuts(&line))
    };
    if !result.evidence.target
        || !ended
        || result.evidence.kernel_panic
        || result
            .console
            .lines()
            .any(|line| line.starts_with(fixture::FAIL))
    {
        return Err(format!(
            "login power-cut {phase} failed: {}\n{}",
            result.reason,
            failure_lines(&result.console, 80)
        ));
    }
    Ok(())
}

fn is_cut(phase: &str) -> bool {
    !matches!(phase, "setup" | "final")
}

/// One guest, booted once per phase on one fresh disk. Each cut phase
/// stops td-vmm with SIGKILL when the guest names it, inside or just
/// after its write; the next boot finds what the disk kept.
fn run_powercuts(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    kernel: &Path,
    base: &[u8],
    contents: &[(&str, Vec<u8>)],
) -> Result<(), String> {
    let scratch = TempDir::new("td-secret-vm").map_err(|e| {
        native_console::error(runner.admission, "create secret fixture directory", e)
    })?;
    let disk = fixture_disk(scratch.path(), "login.img", 256 * 1024 * 1024)?;
    let (name, test) = fixture::LOGIN_CUT_CASE;
    let archive = case_archive(runner, base, contents, name)?;
    for phase in fixture::LOGIN_CUT_PHASES {
        let cut = is_cut(phase);
        let marker = if cut {
            format!("{} {phase}", fixture::LOGIN_CUT)
        } else {
            fixture::PASS.to_string()
        };
        let tokens = format!("td.hid-fixture=1 td.login-cut={phase}");
        println!("[native-secret] {name} {phase}: {test}");
        let result = case_boot(
            runner,
            vmm,
            kernel,
            &archive,
            CaseBoot {
                disk: Some(BootDisk::new(&disk, false)),
                marker: &marker,
                cut,
                tokens: &tokens,
                screens: None,
                tpm: None,
                timeout: Duration::from_secs(180),
            },
        )?;
        fs::write(
            runner
                .scratch_dir()
                .join(format!("secret-{name}-{phase}.log")),
            &result.console,
        )
        .map_err(|e| format!("save login power-cut console: {e}"))?;
        powercut_result(&result, phase)?;
        println!(
            "[native-secret] {name} {phase} passed in {:.2}s",
            result.elapsed.as_secs_f64()
        );
    }
    Ok(())
}

/// A sparse, zeroed disk of `len` bytes, new in `dir`.
fn fixture_disk(dir: &Path, name: &str, len: u64) -> Result<PathBuf, String> {
    let path = dir.join(name);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|file| file.set_len(len))
        .map_err(|e| format!("create fixture disk {name}: {e}"))?;
    Ok(path)
}

/// What differs between the secret guests' boots.
struct CaseBoot<'a> {
    disk: Option<BootDisk<'a>>,
    marker: &'a str,
    /// Stop td-vmm on the marker rather than wait for the power-off.
    cut: bool,
    tokens: &'a str,
    screens: Option<&'a GuestScreens<'a>>,
    /// td-vtpm's state file, for a guest with a TPM.
    tpm: Option<&'a Path>,
    timeout: Duration,
}

/// One diskless-or-one-disk guest beneath td-vmm with ACPI, which ends
/// in the guest's power-off, or for a cut, with td-vmm stopped.
fn case_boot(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    kernel: &Path,
    archive: &Path,
    case: CaseBoot<'_>,
) -> Result<BootResult, String> {
    native_live::boot(
        runner.admission,
        vmm,
        BootSource::Direct {
            kernel,
            initramfs: archive,
        },
        BootPlan {
            disk: case.disk,
            mem: "512",
            target_marker: case.marker,
            kill_on_marker: case.cut,
            extra_append: case.tokens,
            user_net: false,
            audio: false,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: case.screens,
            devices: Devices::ALL,
            screen: None,
            shell: None,
        },
        case.timeout,
        native_live::Machine {
            link: None,
            tpm: case.tpm,
        },
    )
}

// login-desktop's screens (td-secret/DESIGN.md, "Login desktop guest"),
// each judged over a whole 1280x800 RGB capture.

/// The attention screen's and lock surface's ground and ink
/// (td-compositor/src/attention.rs).
const GROUND: [u8; 3] = [0x18, 0x20, 0x28];
const INK: [u8; 3] = [0xff, 0xff, 0xff];
/// What the guest paints before a generation starts, which no compositor
/// paints: magenta in either byte order.
const BLANK: [u8; 3] = [0xff, 0x00, 0xff];
/// The status bar's band and ground (td-compositor/src/bar.rs) and a
/// window's title band, focused or not (td-compositor/src/scene.rs), as
/// captured.
const BAR_BAND: usize = 24;
const BAR_GROUND: [u8; 3] = [0x20, 0x14, 0x18];
const TITLES: &[[u8; 3]] = &[[0x60, 0x28, 0x50], [0x3c, 0x34, 0x38]];
/// The chrome rows' place: the first at 276, 36 pixels apart, each 14
/// tall; an attention screen's last row comes below its seven.
const CHROME_TOP: usize = 276;
const CHROME_PITCH: usize = 36;
const CHROME_HEIGHT: usize = 14;
const ATTENTION_LAST: usize = CHROME_TOP + 7 * CHROME_PITCH;
/// A trusted prompt's rows: Unifont doubled, 40 pixels apart, centred.
const PROMPT_PITCH: usize = 40;
const PROMPT_HEIGHT: usize = 32;
/// The PIN field: a row gap below the prompt, its text row, a row gap and
/// one row of 6-pixel masks at an 8-pixel advance from 24 pixels in.
const FIELD_GAP: usize = 8;
const MASK_SIDE: usize = 6;
const MASK_ADVANCE: usize = 8;

fn whole(pixels: &[u8]) -> Result<(), String> {
    if pixels.len() != 1280 * 800 * 3 {
        return Err("expected a 1280x800 RGB capture".into());
    }
    Ok(())
}

fn rows_of(pixels: &[u8]) -> Result<std::slice::ChunksExact<'_, u8>, String> {
    whole(pixels)?;
    Ok(pixels.chunks_exact(1280 * 3))
}

/// Every pixel is one of `colours`.
fn only(pixels: &[u8], colours: &[[u8; 3]]) -> Result<bool, String> {
    whole(pixels)?;
    Ok(pixels
        .chunks_exact(3)
        .all(|pixel| colours.iter().any(|colour| pixel == colour)))
}

/// A screen named without arguments: one given any is the guest's error,
/// refused at once rather than waited for.
fn bare(arguments: &[&str]) -> Result<(), String> {
    match arguments {
        [] => Ok(()),
        _ => Err(format!("takes no arguments, was given {arguments:?}")),
    }
}

fn blank(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    only(pixels, &[BLANK])
}

/// While a generation is locked, and until a locked generation's first
/// frame: the blank, a black output, or the ground and ink the lock
/// surface and the attention screens paint, and nothing else, so no
/// client or desktop pixel.
fn blank_or_lock(pixels: &[u8]) -> Result<bool, String> {
    only(pixels, &[BLANK, [0; 3], GROUND, INK])
}

/// Until an unlocked generation's first frame: no attention or lock pixel.
fn never_locked(pixels: &[u8]) -> Result<bool, String> {
    whole(pixels)?;
    Ok(!pixels.chunks_exact(3).any(|pixel| pixel == GROUND))
}

/// Exactly these chrome rows on the ground, and nothing else.
fn chrome(pixels: &[u8], rows: &[(usize, String)]) -> Result<bool, String> {
    for (y, row) in rows_of(pixels)?.enumerate() {
        if rows
            .iter()
            .any(|(top, _)| (*top..top + CHROME_HEIGHT).contains(&y))
        {
            continue;
        }
        if !row.chunks_exact(3).all(|pixel| pixel == GROUND) {
            return Ok(false);
        }
    }
    for (top, text) in rows {
        if !super::update::menu_row_matches(pixels, *top, text)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The lock surface: the hostname, the username, `LOCKED` and the state's
/// rows (td-login/TOKEN-LOGIN.md, "Session lock").
fn lock_surface(state: &[&str]) -> Vec<(usize, String)> {
    lock_surface_on(fixture::LOGIN_DESKTOP_HOST, state)
}

/// `lock_surface` on a machine named `host`.
fn lock_surface_on(host: &str, state: &[&str]) -> Vec<(usize, String)> {
    [host, "tester", "locked"]
        .into_iter()
        .chain(state.iter().copied())
        .enumerate()
        .map(|(index, row)| (CHROME_TOP + index * CHROME_PITCH, row.to_ascii_uppercase()))
        .collect()
}

/// An attention screen's title, a notice's rows and its last row.
fn attention(notice: &[&str]) -> Vec<(usize, String)> {
    std::iter::once("TD SECURE ATTENTION")
        .chain(notice.iter().copied())
        .enumerate()
        .map(|(index, row)| (CHROME_TOP + index * CHROME_PITCH, row.to_string()))
        .chain(std::iter::once((ATTENTION_LAST, "ESC TO RETURN".into())))
        .collect()
}

const DAMAGED: &[&str] = &["LOGIN KEY STATE UNAVAILABLE:", "DIRECTORY DAMAGED"];

pub(in super::super) fn desktop_locked(pixels: &[u8]) -> Result<bool, String> {
    chrome(
        pixels,
        &lock_surface_on("td", &["PRESS CTRL+ALT+ESC TO UNLOCK"]),
    )
}

fn locked(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &lock_surface(&["PRESS CTRL+ALT+ESC TO UNLOCK"]))
}

fn locked_damaged(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &lock_surface(DAMAGED))
}

fn wrong_pin(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &attention(&["WRONG PIN"]))
}

fn not_enrolled(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &attention(&["THIS KEY IS NOT ENROLLED HERE"]))
}

fn damaged(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &attention(DAMAGED))
}

/// The unlock's PIN step, as td-authd's consent describes it and the
/// compositor presents it with its time line, and beneath it the PIN
/// field's row with `masks` masks, or the touch request: every pixel.
fn pin_step(
    pixels: &[u8],
    fingerprint: &str,
    retries: &str,
    field: &str,
    masks: usize,
) -> Result<bool, String> {
    if fingerprint.len() != 8
        || !fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || !matches!(retries, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8")
    {
        return Err("invalid PIN step arguments".into());
    }
    let lines = [
        "TD SECURE ATTENTION".to_string(),
        "SESSION USER 1000".into(),
        "UNLOCK SESSION WITH A LOGIN KEY".into(),
        "ACCOUNT UID 1000".into(),
        format!("UNLOCK WITH KEY {fingerprint}"),
        format!("{retries} PIN ATTEMPTS LEFT ON THIS KEY"),
        "ENTER ITS PIN, THEN TOUCH THE KEY".into(),
        "ESC TO CANCEL".into(),
    ];
    prompt_matches(pixels, &lines, Some((field, masks)))
}

/// The longest login prompt's time line: a disclosing two-key
/// enrollment's ceiling (td-authd/DESIGN.md, amendment 6).
const LONGEST_PROMPT_SECONDS: usize = 360;

/// Where a trusted prompt of `rows` rows begins: its rows and time line
/// centred on the 800-row output.
fn prompt_top(rows: usize) -> Result<usize, String> {
    let height = (rows + 1) * PROMPT_PITCH - FIELD_GAP;
    800usize
        .checked_sub(height)
        .map(|spare| spare / 2)
        .ok_or_else(|| "the prompt is taller than the output".into())
}

/// A trusted prompt of `lines`, as the compositor presents a description
/// with its time line, and beneath it the PIN field's row with that many
/// masks when `field` names one: every pixel.
fn prompt_matches(
    pixels: &[u8],
    lines: &[String],
    field: Option<(&str, usize)>,
) -> Result<bool, String> {
    if lines.is_empty() || field.is_some_and(|(_, masks)| masks > 63) {
        return Err("invalid prompt arguments".into());
    }
    let top = prompt_top(lines.len())?;
    let time = top + lines.len() * PROMPT_PITCH;
    let text = time + PROMPT_PITCH;
    let band = text + PROMPT_HEIGHT + FIELD_GAP;
    if field.is_some() && band + MASK_SIDE > 800 {
        return Err("the PIN field does not fit beneath the prompt".into());
    }
    let masks = field.map_or(0, |(_, masks)| masks);
    for (y, row) in rows_of(pixels)?.enumerate() {
        let in_rows =
            (top..time + PROMPT_HEIGHT).contains(&y) && (y - top) % PROMPT_PITCH < PROMPT_HEIGHT;
        if in_rows || (field.is_some() && (text..text + PROMPT_HEIGHT).contains(&y)) {
            continue;
        }
        let masked = field.is_some() && (band..band + MASK_SIDE).contains(&y);
        for (x, pixel) in row.chunks_exact(3).enumerate() {
            let ink = masked
                && x >= 24
                && (x - 24) / MASK_ADVANCE < masks
                && (x - 24) % MASK_ADVANCE < MASK_SIDE;
            if pixel != if ink { INK } else { GROUND } {
                return Ok(false);
            }
        }
    }
    for (index, line) in lines.iter().enumerate() {
        if !super::update::row_matches(pixels, top + index * PROMPT_PITCH, line)? {
            return Ok(false);
        }
    }
    let mut timed = false;
    for seconds in 1..=LONGEST_PROMPT_SECONDS {
        let unit = if seconds == 1 { "SECOND" } else { "SECONDS" };
        if super::update::row_matches(
            pixels,
            time,
            &format!("TIME LEFT WHEN SHOWN: {seconds} {unit}"),
        )? {
            timed = true;
            break;
        }
    }
    match field {
        Some((field, _)) if timed => super::update::row_matches(pixels, text, field),
        _ => Ok(timed),
    }
}

/// `pin FINGERPRINT RETRIES MASKS`: the PIN field open with that many masks.
fn pin(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    let [fingerprint, retries, masks] = arguments else {
        return Err("pin takes a fingerprint, retries and a mask count".into());
    };
    let masks = masks
        .parse::<usize>()
        .map_err(|_| "invalid mask count".to_string())?;
    pin_step(
        pixels,
        fingerprint,
        retries,
        "ENTER THE PIN FOR THIS KEY",
        masks,
    )
}

/// `touch FINGERPRINT RETRIES`: the PIN sent, the touch asked for.
fn touch(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    let [fingerprint, retries] = arguments else {
        return Err("touch takes a fingerprint and retries".into());
    };
    pin_step(pixels, fingerprint, retries, "TOUCH YOUR KEY", 0)
}

/// The ordinary screen: no attention or lock pixel, and the status bar's
/// band mostly its ground.
fn desktop(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    let band = pixels
        .get(..1280 * 3 * BAR_BAND)
        .ok_or("expected a 1280x800 RGB capture")?;
    let ground = band
        .chunks_exact(3)
        .filter(|pixel| *pixel == BAR_GROUND)
        .count();
    Ok(never_locked(pixels)? && ground * 2 > 1280 * BAR_BAND)
}

/// The desktop with the client's window on glass: its title band.
fn unlocked(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    let titled = pixels
        .chunks_exact(3)
        .filter(|pixel| TITLES.iter().any(|title| pixel == title))
        .count();
    Ok(desktop(pixels, arguments)? && titled >= 1000)
}

// The system guest's attention screens (td-secret/DESIGN.md, "Full
// deployment lifecycle"): the display open on the attention ground with
// the named notice as its first row below the title, or closed.

/// The attention display open with `text` as its first row, the whole
/// row or, for a notice that carries more, its start.
fn attention_shows(
    pixels: &[u8],
    arguments: &[&str],
    text: &str,
    whole_row: bool,
) -> Result<bool, String> {
    bare(arguments)?;
    whole(pixels)?;
    Ok(pixels.get(..3) == Some(&GROUND[..])
        && if whole_row {
            super::update::menu_row_matches(pixels, CHROME_TOP + CHROME_PITCH, text)?
        } else {
            super::update::menu_row_starts_with(pixels, CHROME_TOP + CHROME_PITCH, text)?
        })
}

/// The attention display gone: its ground no longer fills the corner.
fn attention_closed(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    whole(pixels)?;
    Ok(pixels.get(..3) != Some(&GROUND[..]))
}

fn system_menu(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    attention_shows(pixels, arguments, "U: UPDATE FROM TRUSTED MAIN", true)
}
fn system_store(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    attention_shows(pixels, arguments, "CREDENTIAL STORE", true)
}
fn system_enrolled(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    attention_shows(pixels, arguments, "STORE ENROLLED", false)
}
fn system_no_ready(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    attention_shows(pixels, arguments, "NO READY", false)
}
fn system_unlocked(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    attention_shows(pixels, arguments, "SECRETS UNLOCKED", true)
}
fn system_stored(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    attention_shows(pixels, arguments, "CREDENTIAL STORED", true)
}

/// Each name `fixture::system_screens` orders and its check.
const SYSTEM_CHECKS: &[Screen<'static>] = &[
    system_check("menu", &system_menu),
    system_check("store", &system_store),
    system_check("enrolled", &system_enrolled),
    system_check("no-ready", &system_no_ready),
    system_check("unlocked", &system_unlocked),
    system_check("stored", &system_stored),
    system_check("closed", &attention_closed),
];

/// A screen with nothing to hold once answered.
const fn system_check(name: &'static str, check: Check<'static>) -> Screen<'static> {
    Screen {
        name,
        check,
        then: None,
    }
}

/// Each screen's check, and what holds from it until the next is
/// accepted: while locked, only lock pixels, the next screen asked for or
/// not; after an unlock, no lock pixel until the next blank. The touch
/// request's successor is the unlock, and the desktop is the last.
fn login_desktop_screens() -> Vec<Screen<'static>> {
    vec![
        Screen {
            name: "blank",
            check: &blank,
            then: Some(&blank_or_lock),
        },
        Screen {
            name: "blank-unlocked",
            check: &blank,
            then: Some(&never_locked),
        },
        Screen {
            name: "locked",
            check: &locked,
            then: Some(&blank_or_lock),
        },
        Screen {
            name: "locked-damaged",
            check: &locked_damaged,
            then: Some(&blank_or_lock),
        },
        Screen {
            name: "pin",
            check: &pin,
            then: Some(&blank_or_lock),
        },
        Screen {
            name: "touch",
            check: &touch,
            then: None,
        },
        Screen {
            name: "wrong-pin",
            check: &wrong_pin,
            then: Some(&blank_or_lock),
        },
        Screen {
            name: "not-enrolled",
            check: &not_enrolled,
            then: Some(&blank_or_lock),
        },
        Screen {
            name: "damaged",
            check: &damaged,
            then: Some(&blank_or_lock),
        },
        Screen {
            name: "unlocked",
            check: &unlocked,
            then: Some(&never_locked),
        },
        Screen {
            name: "desktop",
            check: &desktop,
            then: None,
        },
    ]
}

const USAGE: &str = "usage: td-recipe-eval native-secret TD-VMM [--case NAME]";

/// The one guest a trailing `--case NAME` selects, or every guest.
pub(crate) fn selection(args: &[String]) -> Result<(&str, Option<&str>), String> {
    match args {
        [vmm] => Ok((vmm, None)),
        [vmm, flag, name] if flag == "--case" => {
            selected(name)?;
            Ok((vmm, Some(name)))
        }
        _ => Err(USAGE.into()),
    }
}

/// Guests that open what an earlier guest of the same run left on its
/// disk or TPM state, and that guest: none can run alone.
const DEPENDENT: &[(&str, &str)] = &[
    ("tpm-reopen", "tpm-seal"),
    ("tpm-pcr", "tpm-seal"),
    ("tpm-other", "tpm-seal"),
    ("fido-cold-reopen", "fido-cold-create"),
    ("fido-cold-recovery-reopen", "fido-cold-recovery-create"),
];

/// A guest name `--case` may select: no guest that depends on an
/// earlier one.
fn selected(name: &str) -> Result<(), String> {
    if let Some((_, first)) = DEPENDENT.iter().find(|(case, _)| *case == name) {
        return Err(format!(
            "secret guest {name} opens what {first} leaves and cannot run alone; run native-secret without --case"
        ));
    }
    let known = fixture::CASES
        .iter()
        .chain(fixture::LOGIN_CASES)
        .chain(fixture::NOTEBOOK_CASES)
        .chain(fixture::TPM_CASES)
        .chain(fixture::FIDO_CASES)
        .chain(std::iter::once(&fixture::LOGIN_CUT_CASE))
        .any(|(case, _)| *case == name);
    if known {
        Ok(())
    } else {
        Err(format!("no secret guest is named {name}; {USAGE}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_sequences_and_guest_phases_reject_ambiguous_cuts() {
        // Each sequence creates on its fresh volume and TPM; every phase
        // the guest knows runs, and a cut is followed by a boot.
        let mut seen = std::collections::BTreeSet::new();
        for sequence in SYSTEM_SEQUENCES {
            assert_eq!(sequence.first(), Some(&"create"));
            assert!(!sequence.last().unwrap().starts_with("cut-"));
            for phase in *sequence {
                assert!(fixture::SYSTEM_PHASES.contains(phase), "{phase}");
                seen.insert(*phase);
            }
        }
        assert_eq!(seen.len(), fixture::SYSTEM_PHASES.len());
        for phase in fixture::SYSTEM_PHASES {
            assert_eq!(
                fixture::system_phase(&format!("console=ttyS0 td.secret-system={phase}")).unwrap(),
                *phase
            );
        }
        for cmdline in [
            "",
            "td.secret-system=unknown",
            "td.secret-system=create td.secret-system=create",
            "td.secret-system=cut-queued td.secret-system=recover",
            "td.secret-system=create td.secret-system=",
        ] {
            assert!(fixture::system_phase(cmdline).is_err());
        }
    }

    #[test]
    fn system_cut_requires_an_observed_kill_at_one_exact_boundary() {
        let valid = || BootResult {
            evidence: ConsoleEvidence {
                target: true,
                ..ConsoleEvidence::default()
            },
            exited_clean: false,
            marker_killed: true,
            reason: String::new(),
            console: format!("{} cut-queued\n", fixture::SYSTEM_CUT),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        assert!(system_result(&valid(), "cut-queued", true).is_ok());
        for case in 0..10 {
            let mut result = valid();
            match case {
                0 => result.evidence.target = false,
                1 => result.marker_killed = false,
                2 => result.exited_clean = true,
                3 => result.evidence.kernel_panic = true,
                4 => result.console.clear(),
                5 => result.console.push_str(&result.console.clone()),
                6 => result
                    .console
                    .push_str(&format!("{SYSTEM_SHUTDOWN_MARKER}\n")),
                7 => result
                    .console
                    .push_str(&format!("secret-fixture: {}\n", fixture::SYSTEM_PASS)),
                8 => result
                    .console
                    .push_str("secret-fixture: test result: ok. 1 passed; 0 failed;\n"),
                _ => result
                    .console
                    .push_str(&format!("secret-fixture: {}: refused\n", fixture::FAIL)),
            }
            assert!(
                system_result(&result, "cut-queued", true).is_err(),
                "case {case}"
            );
        }
        assert!(system_result(&valid(), "cut-written", true).is_err());
        assert!(system_result(&valid(), "cut-queued", false).is_err());
    }

    #[test]
    fn the_tpm_guests_name_their_tests() {
        let source = include_str!("../../../../../../td-secret/src/tpm.rs");
        let names: std::collections::BTreeSet<_> =
            fixture::TPM_CASES.iter().map(|(name, _)| name).collect();
        assert_eq!(names.len(), 4);
        for (_, test) in fixture::TPM_CASES {
            assert!(source.contains(&format!("fn {}()", test.rsplit("::").next().unwrap())));
        }
        let source = include_str!("../../../../../../td-secret/src/fido_device.rs");
        for (_, test) in fixture::FIDO_CASES {
            assert!(source.contains(&format!("fn {}()", test.rsplit("::").next().unwrap())));
        }
    }

    #[test]
    fn login_guest_roster_is_pinned_and_each_guest_guards_its_own_case() {
        let names: Vec<&str> = fixture::LOGIN_CASES.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "login-unlock",
                "login-blocked",
                "login-enroll-one",
                "login-enroll-two",
                "login-add-remove",
                "login-keepalive",
                "login-probe",
                "login-refusals",
                "login-verify",
                "login-changed",
                "login-eight",
                "login-desktop",
            ]
        );
        let source = include_str!("../../../../../../td-secret/src/login_vm.rs");
        for (name, test) in fixture::LOGIN_CASES {
            let function = test.strip_prefix("login_operation::tests::vm::").unwrap();
            assert!(
                function.starts_with("vm_login_worker_")
                    || (*name == fixture::LOGIN_DESKTOP
                        && function.starts_with("vm_login_desktop_"))
            );
            let body = source.split(&format!("fn {function}() {{")).nth(1).unwrap();
            assert!(
                body.trim_start()
                    .starts_with(&format!("guard(\"{name}\");")),
                "{name}"
            );
        }
        // The module's every guest is on a roster, and only those.
        assert_eq!(
            source.matches("#[ignore = ").count(),
            fixture::LOGIN_CASES.len() + 1
        );
        let all: std::collections::BTreeSet<_> = fixture::CASES
            .iter()
            .chain(fixture::TPM_CASES)
            .chain(fixture::FIDO_CASES)
            .chain(fixture::LOGIN_CASES)
            .chain(fixture::NOTEBOOK_CASES)
            .chain(std::iter::once(&fixture::LOGIN_CUT_CASE))
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            all.len(),
            5 + 4 + 11 + 12 + 1 + fixture::NOTEBOOK_CASES.len()
        );
        assert!(fixture::LOGIN_CASES
            .iter()
            .all(|(name, _)| name.starts_with("login-")));
    }

    #[test]
    fn login_power_cut_phases_are_the_guests_boots_in_order() {
        let (name, test) = fixture::LOGIN_CUT_CASE;
        assert_eq!(name, "login-powercut");
        let source = include_str!("../../../../../../td-secret/src/login_vm.rs");
        let function = test.strip_prefix("login_operation::tests::vm::").unwrap();
        let body = source
            .split(&format!("fn {function}() -> Result<(), String> {{"))
            .nth(1)
            .unwrap();
        assert!(body
            .trim_start()
            .starts_with(&format!("guard(\"{name}\");")));
        // The guest's boots, between its setup and final check.
        let table = source
            .split("const BOOTS: &[Boot] = &[")
            .nth(1)
            .and_then(|rest| rest.split("\n];").next())
            .unwrap();
        let boots: Vec<&str> = table
            .split("phase: \"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        let phases = fixture::LOGIN_CUT_PHASES;
        assert_eq!(phases.first(), Some(&"setup"));
        assert_eq!(phases.last(), Some(&"final"));
        assert_eq!(boots, phases[1..phases.len() - 1]);
        assert_eq!(phases.iter().filter(|phase| is_cut(phase)).count(), 10);
        for phase in phases {
            assert_eq!(
                fixture::login_cut_phase(&format!("console=ttyS0 td.login-cut={phase}")),
                Ok(*phase)
            );
        }
        for cmdline in [
            "",
            "td.login-cut=unknown",
            "td.login-cut=setup td.login-cut=setup",
            "td.login-cut=setup td.login-cut=final",
            "td.login-cut=",
        ] {
            assert!(fixture::login_cut_phase(cmdline).is_err(), "{cmdline}");
        }
    }

    #[test]
    fn a_login_cut_requires_an_observed_kill_at_its_own_marker() {
        let cut = || BootResult {
            evidence: ConsoleEvidence {
                target: true,
                ..ConsoleEvidence::default()
            },
            exited_clean: false,
            marker_killed: true,
            reason: String::new(),
            console: format!("boot\n{} add-written\n", fixture::LOGIN_CUT),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        assert!(powercut_result(&cut(), "add-written").is_ok());
        for case in 0..10 {
            let mut result = cut();
            match case {
                0 => result.evidence.target = false,
                1 => result.marker_killed = false,
                2 => result.exited_clean = true,
                3 => result.evidence.kernel_panic = true,
                4 => result.console.clear(),
                5 => result
                    .console
                    .push_str(&format!("{} add-written\n", fixture::LOGIN_CUT)),
                6 => result
                    .console
                    .push_str(&format!("{} add-synced\n", fixture::LOGIN_CUT)),
                7 => result.console.push_str(&format!("{}\n", fixture::PASS)),
                8 => result
                    .console
                    .push_str("test result: ok. 1 passed; 0 failed;\n"),
                _ => result
                    .console
                    .push_str(&format!("{}: refused\n", fixture::FAIL)),
            }
            assert!(
                powercut_result(&result, "add-written").is_err(),
                "case {case}"
            );
        }
        assert!(powercut_result(&cut(), "add-synced").is_err());
        // Setup and the final check end cleanly, with no cut.
        assert!(powercut_result(&cut(), "setup").is_err());
        let clean = || BootResult {
            exited_clean: true,
            marker_killed: false,
            console: format!("{}\n", fixture::PASS),
            ..cut()
        };
        for phase in ["setup", "final"] {
            assert!(powercut_result(&clean(), phase).is_ok());
            let mut result = clean();
            result
                .console
                .push_str(&format!("{} {phase}\n", fixture::LOGIN_CUT));
            assert!(powercut_result(&result, phase).is_err());
        }
        assert!(powercut_result(&clean(), "enroll-created").is_err());
    }

    #[test]
    fn secret_vm_requires_a_real_single_test_pass() {
        let pass =
            "test result: ok. 1 passed; 0 failed; 0 ignored; 42 filtered out; finished in 0.01s";
        assert!(fixture::test_passed(true, pass));
        assert!(!fixture::test_passed(false, pass));
        for bad in [
            "",
            "test result: ok. 0 passed; 0 failed; 0 ignored;",
            "test result: ok. 0 passed; 0 failed; 1 ignored;",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored;",
        ] {
            assert!(!fixture::test_passed(true, bad));
        }
        assert!(!fixture::test_passed(
            true,
            &format!("{pass}\ntest result: ok. 0 passed; 0 failed; 0 ignored;")
        ));
    }

    #[test]
    fn secret_vm_roster_names_only_explicit_root_oracles() {
        let source = [
            include_str!("../../../../../../td-authd/tests/secret_intake.rs"),
            include_str!("../../../../../../td-authd/tests/session.rs"),
            include_str!("../../../../../../td-authd/tests/unlock.rs"),
        ]
        .join("\n");
        let names: std::collections::BTreeSet<_> =
            fixture::CASES.iter().map(|(name, _)| name).collect();
        assert_eq!(names.len(), 5);
        for (_, test) in fixture::CASES {
            let name = test.rsplit("::").next().unwrap();
            assert!(name.starts_with("root_"));
            assert!(source.contains(&format!("fn {name}()")));
        }
        let recipe = td_recipe::catalog::lookup("td-secret-vm-test").unwrap();
        assert!(recipe.checks.is_none());
        let readers = td_recipe::catalog::named_dirs("td-secret-vm-test");
        for source in ["td-authd", "td-firstboot", "td-secret", "td-busd"] {
            assert!(readers.contains(&source));
        }
        let system = crate::check_runner::recipe_closure(&["system-x86-64"]).unwrap();
        // Test executables are deliberately absent from the system closure.
        assert!(!system.iter().any(|node| node.stem == "td-secret-vm-test"));
    }
    /// The guest asks for exactly the host's order of screens, each one
    /// the host checks, in the console words the host reads.
    #[test]
    fn login_desktop_asks_for_the_screens_the_host_checks_in_order() {
        let source = include_str!("../../../../../../td-secret/src/login_vm.rs");
        let (_, test) = fixture::LOGIN_CASES
            .iter()
            .find(|(name, _)| *name == fixture::LOGIN_DESKTOP)
            .unwrap();
        let function = test.strip_prefix("login_operation::tests::vm::").unwrap();
        let body = source
            .split(&format!("fn {function}() {{"))
            .nth(1)
            .unwrap()
            .split("\n}\n")
            .next()
            .unwrap();
        let asked: Vec<&str> = body
            .split("host.screen(\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert_eq!(asked, fixture::LOGIN_DESKTOP_SCREENS);
        let screens = login_desktop_screens();
        let names: std::collections::BTreeSet<_> =
            screens.iter().map(|screen| screen.name).collect();
        assert_eq!(names.len(), screens.len());
        assert_eq!(
            names,
            fixture::LOGIN_DESKTOP_SCREENS.iter().copied().collect()
        );
        for pin in [
            format!("const SCREEN: &str = \"{}\";", fixture::LOGIN_SCREEN),
            format!("const SHOWN: &str = \"{}\";", fixture::LOGIN_SHOWN),
            format!(
                "const HOSTNAME: &str = \"{}\";",
                fixture::LOGIN_DESKTOP_HOST
            ),
        ] {
            assert_eq!(source.matches(&pin).count(), 1, "{pin}");
        }
    }

    /// The system guest asks for exactly the screens the host checks, in
    /// the host's words, and reads nothing of the display itself.
    #[test]
    fn the_system_guest_asks_the_host_for_each_attention_screen() {
        let guest = include_str!("../../../../../../td-secret/src/system_vm.rs");
        assert!(guest.contains(&format!(
            "const SCREEN: &str = \"{}\";",
            fixture::SYSTEM_SCREEN
        )));
        assert!(guest.contains(&format!(
            "const SHOWN: &str = \"{}\";",
            fixture::SYSTEM_SHOWN
        )));
        assert!(guest.contains(&format!(
            "const PCR_VERIFIED: &str = \"{}\";",
            fixture::SYSTEM_PCR_VERIFIED
        )));
        assert!(!guest.contains("/dev/fb0") && !guest.contains("graphics/fb0"));
        let checks = SYSTEM_CHECKS;
        let checked: Vec<&str> = checks.iter().map(|screen| screen.name).collect();
        for phase in fixture::SYSTEM_PHASES {
            for name in fixture::system_screens(phase) {
                assert!(checked.contains(name), "{phase}: {name}");
            }
        }
        for name in &checked {
            assert!(
                guest.contains(&format!("host.screen(\"{name}\")")),
                "{name}"
            );
        }
        assert_eq!(guest.matches("host.screen(\"").count(), checked.len());
    }

    /// A notice shows only on the open attention display as its first
    /// row's start; closed is any frame without the ground in the corner.
    #[test]
    fn system_attention_screens_read_the_first_row_and_the_corner() {
        let menu = chrome_frame(&[
            (CHROME_TOP, "TD SECURE ATTENTION"),
            (CHROME_TOP + CHROME_PITCH, "U: UPDATE FROM TRUSTED MAIN"),
            (CHROME_TOP + 2 * CHROME_PITCH, "V: CREDENTIAL STORE"),
        ]);
        assert!(system_menu(&menu, &[]).unwrap());
        assert!(!system_store(&menu, &[]).unwrap());
        assert!(!attention_closed(&menu, &[]).unwrap());
        assert!(system_menu(&menu, &["extra"]).is_err());
        let stored = chrome_frame(&[(CHROME_TOP + CHROME_PITCH, "CREDENTIAL STORED")]);
        assert!(system_stored(&stored, &[]).unwrap());
        // A whole-row notice is not taken for another it begins.
        assert!(!system_store(&stored, &[]).unwrap());
        let enrolled = chrome_frame(&[(CHROME_TOP + CHROME_PITCH, "STORE ENROLLED TWO KEYS")]);
        assert!(system_enrolled(&enrolled, &[]).unwrap());
        let mut desktop = menu.clone();
        desktop[..3].copy_from_slice(&BAR_GROUND);
        assert!(attention_closed(&desktop, &[]).unwrap());
        assert!(!system_menu(&desktop, &[]).unwrap());
        assert!(system_menu(&menu[..3], &[]).is_err());
    }

    /// Chrome rows drawn from the compositor's own 5x7 glyphs, doubled
    /// from 24 pixels in, on the attention ground.
    pub(super) fn chrome_frame(rows: &[(usize, &str)]) -> Vec<u8> {
        let chrome = include_str!("../../../../../../td-compositor/src/ui.rs");
        let mut pixels = GROUND.repeat(1280 * 800);
        for (top, text) in rows {
            for (column, character) in text.chars().enumerate() {
                let prefix = format!("b'{character}' => [");
                let glyph = chrome
                    .lines()
                    .find_map(|line| line.trim().strip_prefix(&prefix)?.strip_suffix("],"))
                    .unwrap();
                for (y, bits) in glyph
                    .split(',')
                    .map(|row| row.trim().parse::<u8>().unwrap())
                    .enumerate()
                {
                    for x in (0..5).filter(|x| bits & (1 << (4 - x)) != 0) {
                        for (dx, dy) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                            let at =
                                ((top + y * 2 + dy) * 1280 + 24 + column * 12 + x * 2 + dx) * 3;
                            pixels[at..at + 3].copy_from_slice(&INK);
                        }
                    }
                }
            }
        }
        pixels
    }

    fn put(pixels: &mut [u8], x: usize, y: usize, colour: [u8; 3]) {
        let at = (y * 1280 + x) * 3;
        pixels[at..at + 3].copy_from_slice(&colour);
    }

    #[test]
    fn login_desktop_lock_and_attention_screens_are_whole_frames() {
        let enrolled = chrome_frame(&[
            (276, "TD-LOGIN-DESKTOP"),
            (312, "TESTER"),
            (348, "LOCKED"),
            (384, "PRESS CTRL+ALT+ESC TO UNLOCK"),
        ]);
        assert!(locked(&enrolled, &[]).unwrap());
        assert!(locked(&enrolled, &["extra"]).is_err());
        assert!(!locked_damaged(&enrolled, &[]).unwrap());
        assert!(blank_or_lock(&enrolled).unwrap());
        assert!(!never_locked(&enrolled).unwrap());
        // A client's pixel anywhere, a cursor or a bar, is no lock surface.
        for (x, y, colour) in [
            (0, 0, BAR_GROUND),
            (640, 700, [0x11, 0x22, 0x33]),
            (1279, 799, INK),
            (24, 276, GROUND),
        ] {
            let mut shown = enrolled.clone();
            put(&mut shown, x, y, colour);
            assert!(!locked(&shown, &[]).unwrap(), "{x},{y}");
        }
        let mut leaked = enrolled.clone();
        put(&mut leaked, 0, 0, BAR_GROUND);
        assert!(!blank_or_lock(&leaked).unwrap());
        let damaged_lock = chrome_frame(&[
            (276, "TD-LOGIN-DESKTOP"),
            (312, "TESTER"),
            (348, "LOCKED"),
            (384, "LOGIN KEY STATE UNAVAILABLE:"),
            (420, "DIRECTORY DAMAGED"),
        ]);
        assert!(locked_damaged(&damaged_lock, &[]).unwrap());
        assert!(!locked(&damaged_lock, &[]).unwrap());
        let wrong = chrome_frame(&[
            (276, "TD SECURE ATTENTION"),
            (312, "WRONG PIN"),
            (528, "ESC TO RETURN"),
        ]);
        assert!(wrong_pin(&wrong, &[]).unwrap());
        assert!(!damaged(&wrong, &[]).unwrap());
        assert!(!not_enrolled(&wrong, &[]).unwrap());
        let stranger = chrome_frame(&[
            (276, "TD SECURE ATTENTION"),
            (312, "THIS KEY IS NOT ENROLLED HERE"),
            (528, "ESC TO RETURN"),
        ]);
        assert!(not_enrolled(&stranger, &[]).unwrap());
        assert!(!wrong_pin(&stranger, &[]).unwrap());
        assert!(!locked(&wrong, &[]).unwrap());
        let cause = chrome_frame(&[
            (276, "TD SECURE ATTENTION"),
            (312, "LOGIN KEY STATE UNAVAILABLE:"),
            (348, "DIRECTORY DAMAGED"),
            (528, "ESC TO RETURN"),
        ]);
        assert!(damaged(&cause, &[]).unwrap());
        assert!(!wrong_pin(&cause, &[]).unwrap());
        assert!(locked(&[0; 3], &[]).is_err());
    }

    #[test]
    fn login_desktop_blank_and_desktop_screens() {
        let blank_frame = BLANK.repeat(1280 * 800);
        assert!(blank(&blank_frame, &[]).unwrap());
        assert!(blank(&blank_frame, &["x"]).is_err());
        assert!(blank_or_lock(&blank_frame).unwrap());
        assert!(never_locked(&blank_frame).unwrap());
        let mut black = blank_frame.clone();
        put(&mut black, 3, 3, [0, 0, 0]);
        assert!(!blank(&black, &[]).unwrap());
        assert!(blank_or_lock(&black).unwrap());
        let mut touched = blank_frame.clone();
        put(&mut touched, 3, 3, BAR_GROUND);
        assert!(!blank_or_lock(&touched).unwrap());
        // The ordinary screen: the bar's band over the desktop's ground.
        let mut screen = [0x20, 0x25, 0x30].repeat(1280 * 800);
        screen[..1280 * 3 * BAR_BAND].copy_from_slice(&BAR_GROUND.repeat(1280 * BAR_BAND));
        assert!(desktop(&screen, &[]).unwrap());
        assert!(!unlocked(&screen, &[]).unwrap());
        for y in 100..110 {
            for x in 100..200 {
                put(&mut screen, x, y, TITLES[0]);
            }
        }
        assert!(unlocked(&screen, &[]).unwrap());
        // Any attention pixel, and a missing bar, are no desktop.
        let mut attention = screen.clone();
        put(&mut attention, 640, 400, GROUND);
        assert!(!desktop(&attention, &[]).unwrap());
        assert!(!never_locked(&attention).unwrap());
        let mut barless = screen.clone();
        barless[..1280 * 3 * BAR_BAND].copy_from_slice(&[0x20, 0x25, 0x30].repeat(1280 * BAR_BAND));
        assert!(!desktop(&barless, &[]).unwrap());
    }

    /// The unlock's PIN step as the compositor lays it out: eight Unifont
    /// rows and the time line, doubled and centred, then the field.
    fn prompt_frame(retries: u8, field: &str, masks: usize, seconds: u32) -> Vec<u8> {
        let mut pixels = GROUND.repeat(1280 * 800);
        let rows = [
            "TD SECURE ATTENTION".to_string(),
            "SESSION USER 1000".into(),
            "UNLOCK SESSION WITH A LOGIN KEY".into(),
            "ACCOUNT UID 1000".into(),
            "UNLOCK WITH KEY 3fa2c1d0".into(),
            format!("{retries} PIN ATTEMPTS LEFT ON THIS KEY"),
            "ENTER ITS PIN, THEN TOUCH THE KEY".into(),
            "ESC TO CANCEL".into(),
            format!("TIME LEFT WHEN SHOWN: {seconds} SECONDS"),
        ];
        fn text(pixels: &mut [u8], top: usize, row: &str) {
            for (column, character) in row.bytes().enumerate() {
                for y in 0..32 {
                    for x in 0..16 {
                        if super::super::update::ascii_pixel(character, x / 2, y / 2).unwrap() {
                            put(pixels, 24 + column * 16 + x, top + y, INK);
                        }
                    }
                }
            }
        }
        for (index, row) in rows.iter().enumerate() {
            text(&mut pixels, 224 + index * 40, row);
        }
        text(&mut pixels, 584, field);
        for mask in 0..masks {
            for y in 624..630 {
                for x in 0..6 {
                    put(&mut pixels, 24 + mask * 8 + x, y, INK);
                }
            }
        }
        pixels
    }

    /// Any login prompt as the compositor lays it out: `lines` and the
    /// time line in Unifont, doubled and centred, then the field's row and
    /// its masks when one is named.
    pub(super) fn login_prompt_frame(
        lines: &[String],
        seconds: usize,
        field: Option<(&str, usize)>,
    ) -> Vec<u8> {
        let mut pixels = GROUND.repeat(1280 * 800);
        let unit = if seconds == 1 { "SECOND" } else { "SECONDS" };
        let time = format!("TIME LEFT WHEN SHOWN: {seconds} {unit}");
        let top = prompt_top(lines.len()).unwrap();
        let mut put_text = |top: usize, row: &str| {
            for (column, character) in row.bytes().enumerate() {
                for y in 0..32 {
                    for x in 0..16 {
                        if super::super::update::ascii_pixel(character, x / 2, y / 2).unwrap() {
                            put(&mut pixels, 24 + column * 16 + x, top + y, INK);
                        }
                    }
                }
            }
        };
        for (index, row) in lines
            .iter()
            .map(String::as_str)
            .chain([time.as_str()])
            .enumerate()
        {
            put_text(top + index * PROMPT_PITCH, row);
        }
        let text = top + (lines.len() + 1) * PROMPT_PITCH;
        if let Some((field, masks)) = field {
            put_text(text, field);
            let band = text + PROMPT_HEIGHT + FIELD_GAP;
            for mask in 0..masks {
                for y in band..band + MASK_SIDE {
                    for x in 0..MASK_SIDE {
                        put(&mut pixels, 24 + mask * MASK_ADVANCE + x, y, INK);
                    }
                }
            }
        }
        pixels
    }

    /// The general prompt check reads the unlock's PIN step as the fixed
    /// layout does, and a prompt of any height its own way.
    #[test]
    fn a_prompt_of_any_height_is_its_rows_time_and_field() {
        let lines: Vec<String> = [
            "TD SECURE ATTENTION",
            "SESSION USER 1000",
            "UNLOCK SESSION WITH A LOGIN KEY",
            "ACCOUNT UID 1000",
            "UNLOCK WITH KEY 3fa2c1d0",
            "8 PIN ATTEMPTS LEFT ON THIS KEY",
            "ENTER ITS PIN, THEN TOUCH THE KEY",
            "ESC TO CANCEL",
        ]
        .map(String::from)
        .to_vec();
        let field = Some(("ENTER THE PIN FOR THIS KEY", 4));
        assert!(
            login_prompt_frame(&lines, 117, field)
                == prompt_frame(8, "ENTER THE PIN FOR THIS KEY", 4, 117)
        );
        let tall: Vec<String> = (0..17).map(|row| format!("ROW {row}")).collect();
        let frame = login_prompt_frame(&tall, 360, None);
        assert!(prompt_matches(&frame, &tall, None).unwrap());
        assert!(!prompt_matches(&frame, &tall[1..], None).unwrap());
        // Seventeen rows leave no room for a field beneath them.
        assert!(prompt_matches(&frame, &tall, Some(("TOUCH YOUR KEY", 0))).is_err());
        let short = &tall[..9];
        let touch = login_prompt_frame(short, 240, Some(("TOUCH YOUR KEY", 0)));
        assert!(prompt_matches(&touch, short, Some(("TOUCH YOUR KEY", 0))).unwrap());
        assert!(!prompt_matches(&touch, short, None).unwrap());
        assert!(!prompt_matches(&login_prompt_frame(&tall, 361, None), &tall, None).unwrap());
        let taller: Vec<String> = (0..20).map(|row| format!("ROW {row}")).collect();
        assert!(prompt_matches(&frame, &taller, None).is_err());
        assert!(prompt_matches(&frame, &[], None).is_err());
    }

    #[test]
    fn login_desktop_pin_step_is_the_whole_prompt_and_field() {
        let open = prompt_frame(8, "ENTER THE PIN FOR THIS KEY", 4, 117);
        assert!(pin(&open, &["3fa2c1d0", "8", "4"]).unwrap());
        assert!(!pin(&open, &["3fa2c1d0", "8", "3"]).unwrap());
        assert!(!pin(&open, &["3fa2c1d0", "8", "5"]).unwrap());
        assert!(!pin(&open, &["3fa2c1d0", "7", "4"]).unwrap());
        assert!(!pin(&open, &["3fa2c1d1", "8", "4"]).unwrap());
        assert!(!touch(&open, &["3fa2c1d0", "8"]).unwrap());
        let empty = prompt_frame(7, "ENTER THE PIN FOR THIS KEY", 0, 120);
        assert!(pin(&empty, &["3fa2c1d0", "7", "0"]).unwrap());
        let touching = prompt_frame(7, "TOUCH YOUR KEY", 0, 120);
        assert!(touch(&touching, &["3fa2c1d0", "7"]).unwrap());
        assert!(!pin(&touching, &["3fa2c1d0", "7", "0"]).unwrap());
        // No other pixel: a stray mask, or one below the field.
        for (x, y) in [(24 + 4 * 8, 624), (24, 640), (1279, 0)] {
            let mut stray = open.clone();
            put(&mut stray, x, y, INK);
            assert!(!pin(&stray, &["3fa2c1d0", "8", "4"]).unwrap(), "{x},{y}");
        }
        for arguments in [
            &["3fa2c1d0", "8"][..],
            &["3FA2C1D0", "8", "4"],
            &["3fa2c1d0", "9", "4"],
            &["3fa2c1d0", "8", "64"],
            &["3fa2c1d0", "8", "x"],
        ] {
            assert!(pin(&open, arguments).is_err(), "{arguments:?}");
        }
    }

    #[test]
    fn native_secret_selects_one_guest_by_name() {
        let args = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let vmm = args(&["td-vmm"]);
        assert_eq!(selection(&vmm).unwrap(), ("td-vmm", None));
        for name in ["login-desktop", "fido-desktop", "login-powercut"] {
            assert_eq!(
                selection(&args(&["td-vmm", "--case", name])).unwrap(),
                ("td-vmm", Some(name))
            );
        }
        for values in [
            &[][..],
            &["td-vmm", "--case", "nothing"],
            &["td-vmm", "--case"],
            &["--case", "login-desktop"],
            &["td-vmm", "--case", "login-desktop", "extra"],
            &["td-vmm", "--tpm", "/tmp/swtpm"],
        ] {
            assert!(selection(&args(values)).is_err(), "{values:?}");
        }
        // A guest that opens what an earlier one left cannot run alone;
        // the guest that leaves it can.
        for (dependent, first) in DEPENDENT {
            let error = selection(&args(&["td-vmm", "--case", dependent])).unwrap_err();
            assert!(error.contains(first), "{error}");
            assert!(selection(&args(&["td-vmm", "--case", first])).is_ok());
        }
        // Every guest that opens a disk an earlier one wrote is named.
        let opened: Vec<&str> = fixture::TPM_CASES
            .iter()
            .chain(fixture::FIDO_CASES)
            .map(|(name, _)| *name)
            .filter(|name| {
                (name.starts_with("tpm-") && *name != "tpm-seal")
                    || (name.starts_with("fido-cold-") && !name.ends_with("-create"))
            })
            .collect();
        let named: Vec<&str> = DEPENDENT.iter().map(|(name, _)| *name).collect();
        assert_eq!(opened, named);
    }

    /// While locked, every screen holds only lock pixels until the next is
    /// accepted; the touch request and the desktop hold nothing, and the
    /// unlock holds no lock pixel.
    #[test]
    fn login_desktop_locked_screens_hold_only_lock_pixels() {
        let lock = chrome_frame(&[
            (276, "TD-LOGIN-DESKTOP"),
            (312, "TESTER"),
            (348, "LOCKED"),
            (384, "PRESS CTRL+ALT+ESC TO UNLOCK"),
        ]);
        let mut client = lock.clone();
        put(&mut client, 640, 400, [0x11, 0x22, 0x33]);
        let mut bar = lock.clone();
        put(&mut bar, 0, 0, BAR_GROUND);
        let blank_frame = BLANK.repeat(1280 * 800);
        let screens = login_desktop_screens();
        for screen in &screens {
            let holds = screen.then;
            match screen.name {
                "blank" | "locked" | "locked-damaged" | "pin" | "wrong-pin" | "not-enrolled"
                | "damaged" => {
                    let holds = holds.unwrap();
                    assert!(holds(&lock).unwrap(), "{}", screen.name);
                    assert!(holds(&blank_frame).unwrap(), "{}", screen.name);
                    assert!(!holds(&client).unwrap(), "{}", screen.name);
                    assert!(!holds(&bar).unwrap(), "{}", screen.name);
                }
                "blank-unlocked" | "unlocked" => {
                    let holds = holds.unwrap();
                    assert!(!holds(&lock).unwrap(), "{}", screen.name);
                    assert!(holds(&blank_frame).unwrap(), "{}", screen.name);
                }
                "touch" | "desktop" => assert!(holds.is_none(), "{}", screen.name),
                other => panic!("unexpected screen {other}"),
            }
        }
    }
}
