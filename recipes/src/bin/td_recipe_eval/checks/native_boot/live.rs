//! `native-boot-live`: the production live profile boots from its own medium
//! into the graphical session, opens the installer wizard, and a person's
//! keys carry it through the destination and settings pages to the
//! installation service's review, back, to a second review, and through
//! the compositor's consent to an installed disk (td-install/INSTALLER.md,
//! "Evidence").
//!
//! The native run boots the same hybrid image as build-iso through the
//! optical drive. A private EFI boot entry carries the autotest and setup
//! evidence tokens through the unmodified kernel and live selector.
//! The host types on the AT keyboard as each wizard page appears. It checks
//! the private target for writes after withdrawal and before confirmation,
//! then requires the guest to complete an orderly restart and verifies both
//! GPT copies on the installed disk.
//!
//! With the medium detached, the installed disk then cold-boots through
//! firmware twice, alone and then renamed behind a decoy disk, and each boot
//! must bind the volume the image holds and the medium's deployment, activate
//! the account and host the wizard was given, report a healthy deployment and
//! flip the compositor's pages, with a fresh machine identity and home the
//! second boot keeps; each boot's compositor must name the configured zone
//! for its clock, and its status bar, captured from the display, must end
//! that clock in the zone's offset. The account's serial login shell must
//! say who it is, its home and zone, and read back on the second boot the
//! file it wrote into that same home on the first.
use super::build_iso::{live_medium, LiveMedium};
use super::install::{
    cold_boots_inner, image_volume_identity, installation_timeout, system_target_capacity,
    ColdBoots, Firmware, Installed, TargetDisk,
};
use super::recovery_screen::KeyGlyphs;
use super::setup_input::{typed, Act, KeyCell, SetupStep, INSTALL_TIMEOUT, STEP_TIMEOUT};
use super::*;
use std::rc::Rc;
use td_engine::allocation::Alloc;

const TD_SETUP_LIVE_MARKER: &str = td_recipe::shared::TD_SETUP_LIVE_MARKER;
/// The live volume is half of RAM and the live session runs on the rest.
const LIVE_MEMORY_MIB: &str = "4096";
/// The destination the wizard should list: the only virtio disk. The
/// medium, attached read-only, is excluded twice: as the
/// source's disk and as unwritable.
const TARGET_KERNEL_NAME: &str = "vda";
pub(super) const USERNAME: &str = "dana";
const HOSTNAME: &str = "td-wizard";
/// Typed into the time zone row, which seeks the first zone it begins.
const ZONE_SEEK: &str = "asia/tok";
const ZONE: &str = "Asia/Tokyo";
/// This oracle's machine has no TPM, so the review names unencrypted
/// storage for want of one (ENCRYPTION.md "Activation").
const LIVE_WIZARD: Wizard<'static> = Wizard {
    username: USERNAME,
    hostname: HOSTNAME,
    zone_seek: ZONE_SEEK,
    zone: ZONE,
    storage: WizardStorage::Unencrypted,
};

/// What a run of the wizard types, and the storage its review must name.
pub(super) struct Wizard<'a> {
    pub(super) username: &'a str,
    pub(super) hostname: &'a str,
    pub(super) zone_seek: &'a str,
    pub(super) zone: &'a str,
    pub(super) storage: WizardStorage,
}

/// The storage a wizard's review names, by the live system's probes.
pub(super) enum WizardStorage {
    /// No TPM, the display and the PS/2 keyboard attached.
    Unencrypted,
    Reinstall,
    /// The TPM, the display and the PS/2 keyboard: the key the completion
    /// page shows is read with `glyphs` into `key` and said kept.
    DeviceBound {
        glyphs: Rc<KeyGlyphs>,
        key: KeyCell,
    },
}

impl WizardStorage {
    /// The review's storage fields in td-setup's evidence.
    fn review_fields(&self) -> &'static str {
        match self {
            Self::Reinstall => {
                "storage=unencrypted tpm=missing console=missing disclosure=no-tpm-no-console"
            }
            Self::Unencrypted => "storage=unencrypted tpm=missing console=found disclosure=no-tpm",
            Self::DeviceBound { .. } => {
                "storage=device-bound tpm=found console=found disclosure=device-bound"
            }
        }
    }
}

/// One live boot of `iso` through firmware, with the
/// wizard driven through `wizard` onto `target`, a disk of `capacity`
/// bytes, to the restart its completion page asks for.
pub(super) struct LiveRun<'a> {
    pub(super) monitor: native_live::Monitor<'a>,
    pub(super) code: &'a Path,
    pub(super) vars: &'a Path,
    pub(super) iso: &'a Path,
    pub(super) target: &'a TargetDisk,
    pub(super) wizard: &'a Wizard<'a>,
    pub(super) tpm_socket: Option<&'a Path>,
    pub(super) keep_console: Option<&'a Path>,
    pub(super) label: &'a str,
    /// Start the medium as a USB stick, with these disks in the machine.
    pub(super) beside: Option<&'a [PathBuf]>,
}

/// Boots `run`, prints what td-setup showed, and requires the live session
/// to have carried the wizard to its restart.
pub(super) fn drive_wizard(admission: &Alloc, run: &LiveRun<'_>) -> Result<BootResult, String> {
    let wizard = run.wizard;
    let script = script(wizard, run.beside)?;
    let timeout = boot_timeout();
    let tokens = format!(
        "{AUTOTEST_CMDLINE_TOKEN} {} {}",
        autotest_wait_token(timeout),
        td_recipe::shared::SETUP_INPUT_CMDLINE_TOKEN
    );
    let result = run.monitor.boot(
        admission,
        BootSource::LiveSetup {
            code: run.code,
            vars: run.vars,
            target: run.target,
            script: &script,
            beside: run.beside,
        },
        BootPlan {
            disk: Some(BootDisk::new(run.iso, true)),
            mem: LIVE_MEMORY_MIB,
            target_marker: TD_SETUP_LIVE_MARKER,
            kill_on_marker: false,
            extra_append: &tokens,
            user_net: false,
            // The live session's audio service supervises the emulated sound
            // device, as an installed one does.
            audio: true,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: run.tpm_socket,
            answers: None,
            cut: false,
            keep_console: run.keep_console,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: None,
        },
        timeout,
    )?;
    println!(
        "   [{}] live wizard elapsed: {:.2}s",
        run.label,
        result.elapsed.as_secs_f64()
    );
    for (sequence, state) in &result.evidence.td_setup_shown {
        println!("   [{}] td-setup showed {sequence}: {state}", run.label);
    }
    require_live_session(&result)?;
    Ok(result)
}
/// What the settings page starts at: the catalog's UTC.
const DEFAULT_ZONE: &str = "Etc/UTC";
/// How the installed session's status bar ends its clock in `ZONE`, which
/// keeps nine hours ahead of UTC all year.
const ZONE_ON_BAR: &str = " UTC+09:00";

/// The build this oracle assembles onto its deployment, as `./update` and
/// `build-iso` do: fixed, since the proof is that the appendix reaches
/// `/etc/os-release`, and the machinery reads no checkout's identity.
fn oracle_build() -> td_engine::boot_info::Info {
    td_engine::boot_info::Info {
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        commit_date: "2026-11-03".into(),
        build_date: "2026-11-04".into(),
        dirty: false,
    }
}

/// `/etc/rootcheck` read this boot's assembled commit back from `/etc/os-release`.
fn require_build_reported(result: &BootResult, what: &str) -> Result<(), String> {
    let expected = format!("\"{}\"", oracle_build().commit);
    let reported = result.evidence.os_release_build.as_deref();
    if reported != Some(expected.as_str()) {
        return Err(format!(
            "{what} should report BUILD_ID={expected} from /etc/os-release, reported {reported:?}\n{}",
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

/// The production live medium, the firmware it boots through and what an
/// installation from it needs.
pub(super) struct Release {
    pub(super) id: String,
    pub(super) code: PathBuf,
    pub(super) vars: PathBuf,
    iso: PathBuf,
    capacity: u64,
}

/// Build the system and its medium in `scratch`.
pub(super) fn release(runner: &RecipeCheckRunner, scratch: &Path) -> Result<Release, String> {
    let (kernel, selector, deployment) = build_system(runner)?;
    let (code, vars) = native_server::firmware(runner, scratch)?;
    let assembled = scratch.join("deployment");
    td_engine::boot_info_source::assemble(&deployment, &assembled, &oracle_build())?;
    let LiveMedium {
        id,
        selector: live,
        payloads,
    } = live_medium(runner.admission, &selector, &assembled, scratch)?;
    let iso = scratch.join("live.iso");
    media::write_image_with_payloads(&iso, &kernel, &live, &payloads)?;
    let mut payload_bytes = 0u64;
    for (_, path) in &payloads {
        let bytes = fs::metadata(path)
            .map_err(|error| format!("stat {}: {error}", path.display()))?
            .len();
        payload_bytes = payload_bytes
            .checked_add(bytes)
            .ok_or("live payload length overflow")?;
    }
    Ok(Release {
        id,
        code,
        vars,
        iso,
        capacity: system_target_capacity(payload_bytes)?,
    })
}

/// A new blank disk for the installer.
fn target_disk(scratch: &Path, capacity: u64) -> Result<TargetDisk, String> {
    TargetDisk::with_capacity(scratch, "target.raw", capacity)
}

/// Install onto a new disk of `scratch` from the medium in a USB port,
/// beside the machine's further disks: the installed disk's image.
pub(super) fn install_beside(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    release: &Release,
    scratch: &Path,
    beside: &[PathBuf],
    label: &str,
) -> Result<PathBuf, String> {
    let target = target_disk(scratch, release.capacity)?;
    drive_wizard(
        runner.admission,
        &LiveRun {
            monitor: native_live::Monitor::Native(vmm),
            code: &release.code,
            vars: &release.vars,
            iso: &release.iso,
            target: &target,
            wizard: &LIVE_WIZARD,
            tpm_socket: None,
            keep_console: None,
            beside: Some(beside),
            label,
        },
    )?;
    require_partitioned(&target.path, release.capacity)?;
    Ok(target.path)
}

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    // The bar draws in the image's outline face: the oracle draws the
    // expected text from the same recipe's regular style, before the long
    // run, so a face it cannot draw fails first.
    let zone_text = update::BarText::installed(&update::chrome_face(runner)?, ZONE_ON_BAR)?;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let scratch = Scratch {
        dir: create_scratch_dir(runner.scratch_dir(), &SEQ)?,
    };
    let Release {
        id,
        code,
        vars,
        iso,
        capacity,
    } = release(runner, &scratch.dir)?;
    let monitor = native_live::Monitor::Native(vmm);
    let target = target_disk(&scratch.dir, capacity)?;
    println!("   [native-boot-live] booting deployment {id} live from its medium through firmware");
    let live_session = drive_wizard(
        runner.admission,
        &LiveRun {
            monitor,
            code: &code,
            vars: &vars,
            iso: &iso,
            target: &target,
            wizard: &LIVE_WIZARD,
            tpm_socket: None,
            keep_console: None,
            beside: None,
            label: "native-boot-live",
        },
    )?;
    require_build_reported(&live_session, "the live session")?;
    require_partitioned(&target.path, capacity)?;
    // The medium is detached: the disk the wizard installed boots alone
    // through firmware, as the account and host it was given.
    let uuid = image_volume_identity(&target.path)?;
    let zone_on_bar = |pixels: &[u8]| zone_text.ends(pixels);
    let before_reinstall = cold_boots_inner(
        runner.admission,
        monitor,
        &Firmware {
            code: &code,
            vars: &vars,
        },
        &target,
        &Installed {
            uuid: &uuid,
            id: &id,
            username: USERNAME,
            hostname: HOSTNAME,
            zone: Some(ZONE),
        },
        &ColdBoots {
            scratch: &scratch.dir,
            name: "wizard",
            timeout: installation_timeout(env::var("TD_VM_BOOT_TIMEOUT_SECS").ok().as_deref(), 900),
            label: "native-boot-live",
            screen: Some(ScreenExpect {
                what: "the status bar's clock in the configured zone",
                check: &zone_on_bar,
            }),
            session: true,
        },
        None,
    )?;
    require_build_reported(&before_reinstall, "the installed system")?;
    let reinstall_wizard = Wizard {
        storage: WizardStorage::Reinstall,
        ..LIVE_WIZARD
    };
    drive_wizard(
        runner.admission,
        &LiveRun {
            monitor,
            code: &code,
            vars: &vars,
            iso: &iso,
            target: &target,
            wizard: &reinstall_wizard,
            tpm_socket: None,
            keep_console: None,
            beside: None,
            label: "native-reinstall-live",
        },
    )?;
    if image_volume_identity(&target.path)? != uuid {
        return Err("reinstall changed the existing volume UUID".into());
    }
    cold_boots_inner(
        runner.admission,
        monitor,
        &Firmware {
            code: &code,
            vars: &vars,
        },
        &target,
        &Installed {
            uuid: &uuid,
            id: &id,
            username: USERNAME,
            hostname: HOSTNAME,
            zone: Some(ZONE),
        },
        &ColdBoots {
            scratch: &scratch.dir,
            name: "reinstalled",
            timeout: installation_timeout(env::var("TD_VM_BOOT_TIMEOUT_SECS").ok().as_deref(), 900),
            label: "native-reinstall-live",
            screen: None,
            session: true,
        },
        Some(&before_reinstall),
    )?;
    println!(
        "PASS: optical firmware boot, wizard confirmation, installation and two cold boots; \
         preserving reinstall and two more cold boots retained volume {uuid}, \
         {USERNAME}@{HOSTNAME}, timezone {ZONE} and the personal file's bytes and home directory inode"
    );
    Ok(())
}

/// The installed target holds a whole, consistent GPT, primary and backup,
/// with exactly the installer's layout: the ESP from the first aligned
/// sector, then the volume to the last usable sector.
fn require_partitioned(path: &Path, capacity: u64) -> Result<(), String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    const SECTOR: u64 = 512;
    let protocol = |error: String| format!("the installed target's GPT: {error}");
    let entries = td_engine::gpt::entry_array_sectors(SECTOR).map_err(protocol)?;
    let read = |offset: u64, sectors: u64| -> Result<Vec<u8>, String> {
        let length = sectors
            .checked_mul(SECTOR)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .ok_or("GPT read length overflow")?;
        let mut bytes = vec![0u8; length];
        File::open(path)
            .and_then(|mut file| {
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(&mut bytes)
            })
            .map_err(|error| format!("read the installed target's GPT: {error}"))?;
        Ok(bytes)
    };
    let disk_sectors = capacity / SECTOR;
    let backup_sectors = entries.checked_add(1).ok_or("GPT size overflow")?;
    let primary = read(0, backup_sectors.checked_add(1).ok_or("GPT size overflow")?)?;
    let backup = read(
        disk_sectors
            .checked_sub(backup_sectors)
            .and_then(|sector| sector.checked_mul(SECTOR))
            .ok_or("the target is smaller than a GPT")?,
        backup_sectors,
    )?;
    let table = td_engine::gpt::parse(&primary, &backup, SECTOR).map_err(protocol)?;
    let align = td_boot_protocol::PARTITION_ALIGN_BYTES / SECTOR;
    let esp_end = align + td_boot_protocol::ESP_BYTES / SECTOR - 1;
    let layout: Vec<_> = table
        .partitions
        .iter()
        .map(|part| {
            (
                part.type_guid,
                part.name.as_str(),
                part.start_lba,
                part.end_lba,
            )
        })
        .collect();
    let expected = [
        (
            td_engine::gpt::TYPE_ESP,
            td_boot_protocol::ESP_PARTITION_NAME,
            align,
            esp_end,
        ),
        (
            td_engine::gpt::TYPE_LINUX_FS,
            td_boot_protocol::VOLUME_PARTITION_NAME,
            esp_end + 1,
            td_engine::gpt::last_usable_lba(SECTOR, disk_sectors).map_err(protocol)?,
        ),
    ];
    if table.disk_sectors != disk_sectors || layout != expected {
        return Err(format!(
            "the installed target's GPT has {} sectors and partitions {layout:?}, \
             not {disk_sectors} and {expected:?}",
            table.disk_sectors
        ));
    }
    Ok(())
}

/// Welcome, the one destination, the settings typed a key at a time, the
/// review of exactly those naming the wizard's storage, back from it until
/// the service has released the review, the same review again, consent to
/// it showing `rows`, a device-bound installation's recovery key read from
/// the display and said kept, and the completed installation. Every act
/// waits on its own state.
fn script(wizard: &Wizard<'_>, beside: Option<&[PathBuf]>) -> Result<Vec<SetupStep>, String> {
    let Wizard {
        username,
        hostname,
        zone_seek,
        zone,
        storage,
    } = wizard;
    fn press(steps: &mut Vec<SetupStep>, shown: String, key: &'static str) {
        steps.push(SetupStep::press(shown, key));
    }
    fn prefix(text: &str, index: usize) -> Result<&str, String> {
        text.get(..=index)
            .ok_or_else(|| format!("{text:?} has no prefix through {index}"))
    }
    let settings = |field: usize, username: &str, hostname: &str| {
        format!("page=settings field={field} username={username} hostname={hostname}")
    };
    let mut steps = Vec::new();
    if matches!(storage, WizardStorage::Reinstall) {
        press(&mut steps, "page=welcome".into(), "r");
        press(
            &mut steps,
            "page=destinations disks=1 selected=-".into(),
            "down",
        );
        press(
            &mut steps,
            format!("page=destinations disks=1 selected={TARGET_KERNEL_NAME}"),
            "ret",
        );
        press(&mut steps, format!("page=review disk={TARGET_KERNEL_NAME} username={username} hostname={hostname} zone={zone} {}", storage.review_fields()), "ret");
        steps.push(SetupStep {
            shown: "page=complete choice=restart end=offered".into(),
            act: Act::Keys(vec!["ret"]),
            untouched: false,
            within: INSTALL_TIMEOUT,
        });
        return Ok(steps);
    }
    press(&mut steps, "page=welcome".into(), "ret");
    let destinations = |field: &str, disk: &str| {
        let disks = 1 + beside.map_or(0, <[PathBuf]>::len);
        format!("page=destinations disks={disks}{field}{disk}")
    };
    let chosen = destinations(" selected=", TARGET_KERNEL_NAME);
    match beside {
        None => {
            press(&mut steps, destinations(" selected=", "-"), "down");
            press(&mut steps, chosen, "ret");
        }
        // The list is in the order of the names, so the target is its last.
        // Which `sd` name a further disk has depends on when the medium's
        // USB port was probed.
        Some(disks) => {
            press(&mut steps, destinations(" selected=", "-"), "down");
            for _ in disks {
                press(&mut steps, destinations("", ""), "down");
            }
            press(&mut steps, chosen, "ret");
        }
    }
    // The catalog has arrived once UTC is chosen.
    let mut shown = format!(
        "{} seek= zone={DEFAULT_ZONE} withdrawal=none",
        settings(0, "", "")
    );
    for (index, key) in typed(username)?.into_iter().enumerate() {
        press(&mut steps, shown, key);
        shown = settings(0, prefix(username, index)?, "");
    }
    press(&mut steps, shown, "tab");
    shown = settings(1, username, "");
    for (index, key) in typed(hostname)?.into_iter().enumerate() {
        press(&mut steps, shown, key);
        shown = settings(1, username, prefix(hostname, index)?);
    }
    // Past the fixed keyboard row to the time zone.
    press(&mut steps, shown, "tab");
    press(&mut steps, settings(2, username, hostname), "tab");
    shown = format!(
        "{} seek= zone={DEFAULT_ZONE}",
        settings(3, username, hostname)
    );
    for (index, key) in typed(zone_seek)?.into_iter().enumerate() {
        press(&mut steps, shown, key);
        shown = format!(
            "{} seek={}",
            settings(3, username, hostname),
            prefix(zone_seek, index)?
        );
    }
    press(&mut steps, format!("{shown} zone={zone}"), "ret");
    let review = format!(
        "page=review disk={TARGET_KERNEL_NAME} username={username} \
         hostname={hostname} zone={zone} {}",
        storage.review_fields()
    );
    press(&mut steps, review.clone(), "esc");
    steps.push(SetupStep {
        untouched: true,
        ..SetupStep::press(
            format!(
                "{} zone={zone} withdrawal=none",
                settings(3, username, hostname)
            ),
            "ret",
        )
    });
    steps.push(SetupStep {
        untouched: true,
        ..SetupStep::press(review.clone(), "ret")
    });
    match storage {
        WizardStorage::Unencrypted | WizardStorage::Reinstall => {}
        WizardStorage::DeviceBound { glyphs, key } => {
            steps.push(SetupStep {
                shown: "page=recovery step=shown".into(),
                act: Act::ReadKey(Rc::clone(glyphs), Rc::clone(key)),
                untouched: false,
                within: INSTALL_TIMEOUT,
            });
            steps.push(SetupStep {
                shown: "page=recovery step=kept".into(),
                act: Act::Keys(vec!["ret"]),
                untouched: false,
                within: STEP_TIMEOUT,
            });
        }
    }
    // td-authd ends the attention only once the installation finished, so
    // td-setup's next poll says so; Return then restarts the computer.
    steps.push(SetupStep {
        shown: "page=complete choice=restart end=offered".into(),
        act: Act::Keys(vec!["ret"]),
        untouched: false,
        within: INSTALL_TIMEOUT,
    });
    Ok(steps)
}

/// The kernel's own line for a restart, which a power-off does not print.
const KERNEL_RESTART: &str = "reboot: Restarting system";

/// Whether the console's tail shows the teardown's marker and, after it,
/// the kernel restarting rather than powering off.
fn restarted(console: &str) -> bool {
    let lines: Vec<&str> = console.lines().map(str::trim_end).collect();
    let shutdown = lines
        .iter()
        .rposition(|line| super::reports_marker(line, td_recipe::shared::SYSTEM_SHUTDOWN_MARKER));
    let restart = lines
        .iter()
        .rposition(|line| line.ends_with(KERNEL_RESTART));
    matches!((shutdown, restart), (Some(shutdown), Some(restart)) if shutdown < restart)
}

/// The live session reported the wizard's window focused with the intake
/// bound, the script ran to its restart, and the guest then shut down in
/// order and caused td-vmm to exit.
fn require_live_session(result: &BootResult) -> Result<(), String> {
    let ready = result
        .console
        .lines()
        .any(|line| super::reports_marker(line, TD_SETUP_LIVE_MARKER));
    if !result.evidence.td_setup_script_complete
        || !result.exited_clean
        || result.evidence.kernel_panic
        || !result.evidence.shutdown
        || !restarted(&result.console)
        || !result.evidence.target
        || !ready
    {
        return Err(format!(
            "the live session did not carry the installer wizard through its review \
             and consent to an installation: {}\n{}",
            result.reason,
            tail(&result.console, 160)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_orderly_restart_ends_the_live_session() {
        let marker = td_recipe::shared::SYSTEM_SHUTDOWN_MARKER;
        assert!(restarted(&format!(
            "{marker}\n[  812.004211] reboot: Restarting system\n"
        )));
        assert!(restarted(&format!(
            "{marker}BTRFS info (device ram0): last unmount of filesystem 659de014\n\n\
             reboot: Restarting system\n"
        )));
        for console in [
            format!("{marker}\n[  812.004211] reboot: Power down\n"),
            format!("[  812.004211] reboot: Restarting system\n{marker}\n"),
            "[  812.004211] reboot: Restarting system\n".to_string(),
            format!("{marker}\n"),
        ] {
            assert!(!restarted(&console), "{console}");
        }
    }

    #[test]
    fn the_script_types_only_its_closed_keys_and_waits_on_distinct_states() {
        let script = script(&LIVE_WIZARD, None).unwrap();
        let typed_keys = USERNAME.len() + HOSTNAME.len() + ZONE_SEEK.len();
        // The three tabs and Enter; Escape; Enter from the release and from
        // the second review; consent; and the completion's restart.
        assert_eq!(script.len(), 3 + typed_keys + 4 + 1 + 2 + 1);
        let last = &script[script.len() - 1];
        for step in &script[..script.len() - 1] {
            assert!(step.shown.starts_with("page="), "{}", step.shown);
            let Act::Keys(keys) = &step.act else {
                panic!("{} does not press", step.shown);
            };
            assert_eq!(keys.len(), 1, "{}", step.shown);
            assert!(super::super::native_input::scan(keys[0]).is_some());
            assert_eq!(step.within, STEP_TIMEOUT);
        }
        // The target is untouched at the release and at the consent asked.
        let untouched: Vec<&str> = script
            .iter()
            .filter(|step| step.untouched)
            .map(|step| step.shown.as_str())
            .collect();
        assert_eq!(untouched.len(), 2);
        assert!(untouched[0].ends_with(" withdrawal=none"));
        assert!(untouched[1].starts_with("page=review "));
        // Return on the completion page restarts the computer.
        assert_eq!(last.shown, "page=complete choice=restart end=offered");
        assert!(matches!(&last.act, Act::Keys(keys) if keys == &["ret"]));
        assert_eq!(last.within, INSTALL_TIMEOUT);
        // Without a TPM the review names unencrypted storage.
        assert!(script
            .iter()
            .find(|step| step.shown.starts_with("page=review "))
            .unwrap()
            .shown
            .ends_with(" storage=unencrypted tpm=missing console=found disclosure=no-tpm"));
        // The same review is asked twice, and consent follows the second.
        let reviews: Vec<usize> = (0..script.len())
            .filter(|index| script[*index].shown.starts_with("page=review "))
            .collect();
        assert_eq!(reviews.len(), 2);
        assert_eq!(script[reviews[0]].shown, script[reviews[1]].shown);
        assert_eq!(reviews[1] + 1, script.len() - 1);
        // The installed target must carry exactly the installer's layout.
        let dir = std::env::temp_dir().join(format!("td-live-gpt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("target.raw");
        let capacity = 2 * 1024 * 1024 * 1024u64;
        let sectors = capacity / 512;
        let last = td_engine::gpt::last_usable_lba(512, sectors).unwrap();
        let write = |volume_end: u64, esp_name: &str| {
            let table = td_engine::gpt::build(&td_engine::gpt::Layout {
                sector_size: 512,
                disk_sectors: sectors,
                disk_guid: td_engine::gpt::Guid([7; 16]),
                align_sectors: 2048,
                partitions: vec![
                    td_engine::gpt::Partition {
                        type_guid: td_engine::gpt::TYPE_ESP,
                        unique_guid: td_engine::gpt::Guid([1; 16]),
                        start_lba: 2048,
                        end_lba: 2048 + 1024 * 1024 - 1,
                        attributes: 0,
                        name: esp_name.into(),
                    },
                    td_engine::gpt::Partition {
                        type_guid: td_engine::gpt::TYPE_LINUX_FS,
                        unique_guid: td_engine::gpt::Guid([2; 16]),
                        start_lba: 2048 + 1024 * 1024,
                        end_lba: volume_end,
                        attributes: 0,
                        name: td_boot_protocol::VOLUME_PARTITION_NAME.into(),
                    },
                ],
            })
            .unwrap();
            let file = File::create(&image).unwrap();
            file.set_len(capacity).unwrap();
            use std::os::unix::fs::FileExt as _;
            file.write_all_at(&table.primary, table.primary_offset)
                .unwrap();
            file.write_all_at(&table.backup, table.backup_offset)
                .unwrap();
        };
        write(last, td_boot_protocol::ESP_PARTITION_NAME);
        assert_eq!(require_partitioned(&image, capacity), Ok(()));
        assert!(require_partitioned(&image, capacity + 512).is_err());
        write(last - 1, td_boot_protocol::ESP_PARTITION_NAME);
        assert!(require_partitioned(&image, capacity).is_err());
        write(last, "other");
        assert!(require_partitioned(&image, capacity).is_err());
        // Nor is a whole table for a disk one sector shorter.
        {
            use std::os::unix::fs::FileExt as _;
            let short = sectors - 1;
            let table = td_engine::gpt::build(&td_engine::gpt::Layout {
                sector_size: 512,
                disk_sectors: short,
                disk_guid: td_engine::gpt::Guid([7; 16]),
                align_sectors: 2048,
                partitions: vec![
                    td_engine::gpt::Partition {
                        type_guid: td_engine::gpt::TYPE_ESP,
                        unique_guid: td_engine::gpt::Guid([1; 16]),
                        start_lba: 2048,
                        end_lba: 2048 + 1024 * 1024 - 1,
                        attributes: 0,
                        name: td_boot_protocol::ESP_PARTITION_NAME.into(),
                    },
                    td_engine::gpt::Partition {
                        type_guid: td_engine::gpt::TYPE_LINUX_FS,
                        unique_guid: td_engine::gpt::Guid([2; 16]),
                        start_lba: 2048 + 1024 * 1024,
                        end_lba: td_engine::gpt::last_usable_lba(512, short).unwrap(),
                        attributes: 0,
                        name: td_boot_protocol::VOLUME_PARTITION_NAME.into(),
                    },
                ],
            })
            .unwrap();
            let file = File::create(&image).unwrap();
            file.set_len(capacity).unwrap();
            file.write_all_at(&table.primary, 0).unwrap();
            file.write_all_at(&table.backup, capacity - table.backup.len() as u64)
                .unwrap();
        }
        assert!(require_partitioned(&image, capacity).is_err());
        // A damaged backup is not a whole table.
        write(last, td_boot_protocol::ESP_PARTITION_NAME);
        {
            use std::os::unix::fs::FileExt as _;
            let file = fs::OpenOptions::new().write(true).open(&image).unwrap();
            file.write_all_at(b"X", capacity - 512 + 16).unwrap();
        }
        assert!(require_partitioned(&image, capacity).is_err());
        fs::write(&image, b"short").unwrap();
        assert!(require_partitioned(&image, capacity).is_err());
        fs::remove_dir_all(&dir).unwrap();
        // The defaults the script starts from are td-setup's.
        let settings = include_str!("../../../../../../td-setup-model/src/settings.rs");
        assert!(settings.contains(&format!("const DEFAULT_ZONE: &str = \"{DEFAULT_ZONE}\";")));
        // Each step waits on a state its predecessor's keys change.
        for pair in script.windows(2) {
            assert_ne!(pair[0].shown, pair[1].shown);
        }
        assert_eq!(
            typed("td-wizard/").unwrap(),
            ["t", "d", "minus", "w", "i", "z", "a", "r", "d", "slash"]
        );
        assert!(typed("Dana").is_err());
        assert!(typed("a b").is_err());
        // The zone the seek types finds is the one the review expects.
        assert!(ZONE.to_ascii_lowercase().starts_with(ZONE_SEEK));
    }

    /// The bar ends its clock in the zone's offset, as the compositor's
    /// clock writes it from the zone /etc/timezone names.
    #[test]
    fn the_bar_shows_the_chosen_zone_as_its_offset() {
        // Asia/Tokyo has kept UTC+09:00, without daylight saving, since 1951.
        assert_eq!((ZONE, ZONE_ON_BAR), ("Asia/Tokyo", " UTC+09:00"));
        let clock = include_str!("../../../../../../td-compositor/src/clock.rs");
        assert!(clock.contains("\"UTC{sign}{:02}:{:02}\","));
        assert!(clock.contains(
            "\"{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} {suffix}\""
        ));
        let bar = include_str!("../../../../../../td-compositor/src/bar.rs");
        let compact: String = bar.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(compact.contains(
            "Clock::load_snapshot(Path::new(\"/etc/timezone\"),Path::new(\"/etc/zoneinfo\"),)"
        ));
        // The lines the installed-boot oracle reads are the ones written.
        assert!(bar.contains("\"\\ntd-compositor: clock zone {name}\\n\""));
        let profile = include_str!("../../../../../../td-firstboot/src/primary_profile.rs");
        assert!(profile.contains(
            "\"td-firstboot: primary home {} {home}\\nTD-PRIMARY-PROFILE-READY {expected}\\n\""
        ));
    }
}
