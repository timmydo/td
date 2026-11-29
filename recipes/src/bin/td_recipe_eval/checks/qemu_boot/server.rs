//! `qemu-boot-server`: the headless profile's boot proof (td-svc/DESIGN.md
//! §10, "Profiles"). The `server-x86-64` deployment boots through the same
//! selector, verified kexec, loop-mounted EROFS and persistent `@var` as the
//! desktop, with no display attached, and its health transaction
//! completes with the network, td-sshd and the confinement probes up and
//! nothing graphical started.
//!
//! Azure and EC2 boots of the same disk must reach steady health, apply their
//! respective metadata and preserve the machine identity. The EC2 boot also
//! admits the provisioned account's SSH keys. UEFI boots of the published
//! disk and live ISO exercise installation media, account provisioning and
//! SSH login. The disk receives a NoCloud seed.

use std::fs;
use std::path::{Path, PathBuf};

use super::cloud_mock::{self, CloudMock};
use super::host_login::HostLogin;
use super::nocloud;
use super::server_image::{self, Format, ImageInputs};
use super::{
    autotest_wait_token, boot_headless, boot_source, boot_timeout, build_btrfs_tools,
    build_system_stem, build_td_jail_seccomp_probe, check_persistent_volume,
    create_persistent_volume_layout, efi, find_qemu, provision_selector, require_same_identity,
    require_selected_deployment, tail, validate_primary_selection, BootDisk, BootPlan, BootResult,
    BootSource, Devices, FirmwareAttachment, RunVolume, VolumeLayout, VolumePurpose,
    AUTOTEST_CMDLINE_TOKEN, GIT_RUNTIME_MARKER, GREETER_MARKER, RIPGREP_FD_RUNTIME_MARKER,
    ROOT_SSH_REFUSED_MARKER, SSHD_JAIL_MARKER, SSHD_MARKER, SU_ABSENT_MARKER,
    SYSTEM_BOOT_SUCCESS_MARKER, SYSTEM_ETC_MUTABLE_MARKER, SYSTEM_ETC_RO_MARKER,
    SYSTEM_GUEST_MEMORY_MIB, SYSTEM_LOGIN_DIRECTORY_MARKER, SYSTEM_ROOT_RO_MARKER,
    SYSTEM_STATE_OWNER_MARKER, SYSTEM_STATE_WRITABLE_MARKER, TD_BUSD_RUNTIME_MARKER,
    TD_COMPOSITOR_KMS_MARKER, TD_FIREFOX_BOOT_MARKER, TD_FIRSTBOOT_NEW_MARKER,
    TD_FIRSTBOOT_STABLE_MARKER, TD_INIT_RUNTIME_MARKER, TD_JAIL_KILL_REAPS_MARKER,
    TD_JAIL_SECCOMP_PROBE_MARKER, TD_JAIL_TRANSITION_MARKER, TD_LOGIN_RUNTIME_MARKER,
    TD_PRINCIPALS_MARKER, TD_SANDBOX_KERNEL_MARKER, TD_TXT_RUNTIME_MARKER, TD_UTIL_RUNTIME_MARKER,
    UUTILS_RUNTIME_MARKER,
};
use crate::check_runner::RecipeCheckRunner;
use td_recipe::td_boot_protocol;

pub(crate) const STEM: &str = "server-x86-64";

const HEALTH_REBOOT_MARKER: &str = td_recipe::shared::SERVER_HEALTH_REBOOT_MARKER;
const HEALTH_STEADY_MARKER: &str = td_recipe::shared::SERVER_HEALTH_STEADY_MARKER;

/// The provisioned primary's name: not the image's default, so the boot
/// shows the saved name was taken.
const ACCOUNT: &str = "ada";
/// Each published form's own account, so its boot shows the name it
/// carries was taken rather than an earlier volume's.
const IMAGE_ACCOUNT: &str = "grace";
const ISO_ACCOUNT: &str = "hedy";
/// The hostname the disk image's seed names, not the image's default.
const SEED_HOSTNAME: &str = "td-seeded";
const METADATA_NONE_MARKER: &str = "TD-METADATA-NONE";
const CLOUD_METADATA_NONE_MARKER: &str = "TD-CLOUD-METADATA-NONE";
/// The one public key the mock Azure IMDS offers; no login uses it.
pub(super) const AZURE_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGmTjqOMdHoPzoqbE+wEE5Q4aNmEGC0tgJbQOkxqdgUi td-azure";
/// A boot with no seed and no cloud.
pub(super) const UNSEEDED: &[&str] = &[METADATA_NONE_MARKER, CLOUD_METADATA_NONE_MARKER];
/// A live boot's volume is half of RAM, as `qemu-boot-live` gives it.
const LIVE_MEMORY_MIB: &str = "4096";

/// The two forms `server-image` publishes.
#[derive(Clone, Copy, PartialEq)]
enum Published {
    Disk,
    Iso,
}

/// No display: nothing on a server draws. The direct-boot PC machine keeps
/// its built-in i8042 keyboard controller, which only q35 can leave out.
const HEADLESS: Devices = Devices {
    display: false,
    keyboard: true,
};

/// Whether a boot's identity is freshly provisioned or the one an earlier
/// boot of the same volume minted.
#[derive(Clone, Copy, PartialEq)]
enum Identity {
    Fresh,
    Reused,
}

struct Boot<'a> {
    qemu: &'a str,
    bzimage: &'a Path,
    initramfs: &'a Path,
    volume: &'a Path,
    scratch: &'a Path,
}

impl Boot<'_> {
    fn run(
        &self,
        tokens: &str,
        host_login: Option<&HostLogin>,
        cloud: &CloudMock,
        label: &str,
    ) -> Result<BootResult, String> {
        let result = boot_headless(
            self.qemu,
            self.bzimage,
            self.initramfs,
            BootPlan {
                disk: Some(BootDisk::new(self.volume, false)),
                seed: None,
                cloud: Some(cloud),
                mem: SYSTEM_GUEST_MEMORY_MIB,
                target_marker: HEALTH_STEADY_MARKER,
                kill_on_marker: true,
                extra_append: tokens,
                user_net: true,
                audio: false,
                physical_input: None,
                capture_firefox_audio: false,
                audio_switch: None,
                tpm_socket: None,
                side_channel: None,
                answers: None,
                cut: false,
                keep_console: None,
                screens: None,
                devices: HEADLESS,
                screen: None,
                shell: None,
                host_login,
            },
            self.scratch,
        )?;
        println!(
            "   [qemu-boot-server] {label} elapsed: {:.2}s",
            result.elapsed.as_secs_f64()
        );
        if result.evidence.kernel_panic {
            return Err(format!(
                "the server's {label} kernel panicked. Last serial output:\n{}",
                tail(&result.console, 80)
            ));
        }
        Ok(result)
    }
}

pub(crate) fn run(runner: &RecipeCheckRunner) -> Result<(), String> {
    let qemu = find_qemu()?;
    // Resolved first: the image boot that needs it runs last.
    let firmware = efi::firmware(&qemu)?;
    let (bzimage, selector, deployment) = build_system_stem(runner, STEM)?;
    let (mkfs, btrfs) = build_btrfs_tools(runner)?;
    let seccomp_probe = build_td_jail_seccomp_probe(runner)?;
    // The provisioned files must be guest root's, as an image's are.
    let builder = PathBuf::from(runner.builder_command().get_program());
    let identity = RunVolume::generate_root_owned(builder)?;
    let initramfs = provision_selector(&selector, runner.scratch_dir(), &identity)?;
    let volume = runner.scratch_dir().join("server-volume.btrfs");
    let client = runner.scratch_dir().join("server-ssh-client");
    match fs::remove_dir_all(&client) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("remove stale {}: {error}", client.display()));
        }
        _ => {}
    }
    let login = HostLogin::prepare(&client, STEM, ACCOUNT)?;
    let fixture = create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &volume,
        VolumeLayout::Basic,
        true,
        &identity,
        Some(&seccomp_probe),
        VolumePurpose::Fixture,
        None,
        Some(login.account()),
        None,
    )?;
    println!(
        "   [qemu-boot-server] booting Azure and EC2 metadata fixtures on deployment {}",
        fixture.initial_id
    );
    let boot = Boot {
        qemu: &qemu,
        bzimage: &bzimage,
        initramfs: &initramfs,
        volume: &volume,
        scratch: runner.scratch_dir(),
    };
    // The autotest token arms the root-login refusal fixture the volume
    // carries; the wait token bounds the health loop by this host's timeout.
    let wait_token = autotest_wait_token(boot_timeout());
    let healthy_tokens = format!("{AUTOTEST_CMDLINE_TOKEN} {wait_token}");
    // On Azure: named and keyed by its IMDS, and reported ready.
    let azure_dir = fresh_dir(&runner.scratch_dir().join("server-azure"))?;
    let azure = CloudMock::azure(&azure_dir, AZURE_KEY)?;
    let azure_boot = boot.run(&healthy_tokens, None, &azure, "Azure boot")?;
    let applied = format!(
        "TD-CLOUD-METADATA-APPLIED azure hostname={} keys=1",
        cloud_mock::AZURE_HOSTNAME
    );
    let ready = format!(
        "TD-CLOUD-METADATA-READY azure incarnation={}",
        cloud_mock::AZURE_INCARNATION
    );
    validate_healthy(
        &azure_boot,
        Identity::Fresh,
        "Azure boot",
        &[METADATA_NONE_MARKER, &applied, &ready],
    )?;
    let requests = azure.requests()?;
    if requests != cloud_mock::EXPECTED_AZURE {
        return Err(format!(
            "the Azure boot should have asked the mock Azure IMDS and \
             wireserver {:?}, but asked {requests:?}",
            cloud_mock::EXPECTED_AZURE
        ));
    }
    fs::remove_dir_all(&azure_dir)
        .map_err(|error| format!("remove {}: {error}", azure_dir.display()))?;
    require_selected_deployment(
        &azure_boot,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        &fixture.initial_id,
        "Azure boot",
    )?;
    no_attempt_state(&azure_boot, "Azure boot")?;
    check_persistent_volume(&btrfs, &volume)?;

    // The provisioned account is the primary, and the host logs in as it
    // with the provisioned key, and with the key EC2's metadata offers, and
    // is refused with any other.
    let imds = fresh_dir(&runner.scratch_dir().join("server-imds"))?;
    let mock = CloudMock::ec2(&imds, &login.seed_key()?)?;
    let ec2_boot = boot.run(&healthy_tokens, Some(&login), &mock, "EC2 boot")?;
    let applied = format!(
        "TD-CLOUD-METADATA-APPLIED ec2 hostname={} keys=1",
        cloud_mock::HOSTNAME_LABEL
    );
    validate_healthy(
        &ec2_boot,
        Identity::Reused,
        "EC2 boot",
        &[METADATA_NONE_MARKER, &applied],
    )?;
    let requests = mock.requests()?;
    if requests != cloud_mock::EXPECTED {
        return Err(format!(
            "the EC2 boot should have asked the mock IMDS for a token and then \
             {:?} with it, but asked {requests:?}",
            cloud_mock::EXPECTED
        ));
    }
    fs::remove_dir_all(&imds).map_err(|error| format!("remove {}: {error}", imds.display()))?;
    login.verdict(ec2_boot.evidence.host_key.as_deref())?;
    // The run's private keys are kept only for a failure's diagnosis.
    fs::remove_dir_all(&client).map_err(|error| format!("remove {}: {error}", client.display()))?;
    require_selected_deployment(
        &ec2_boot,
        td_boot_protocol::SELECTED_CURRENT_MARKER,
        &fixture.initial_id,
        "EC2 boot",
    )?;
    no_attempt_state(&ec2_boot, "EC2 boot")?;
    require_same_identity(&azure_boot, &ec2_boot, "Azure", "EC2")?;
    check_persistent_volume(&btrfs, &volume)?;

    let inputs = ImageInputs {
        kernel: bzimage,
        selector,
        deployment,
        mkfs,
        btrfs,
    };
    image_boot(runner, &qemu, &firmware, &inputs, Published::Disk)?;
    image_boot(runner, &qemu, &firmware, &inputs, Published::Iso)?;

    println!(
        "PASS: server-x86-64 boots headless under QEMU; Azure and EC2 metadata provision the \
         same machine, the provisioned account {ACCOUNT:?} logs in over SSH, and both the \
         published disk and live ISO cold-boot under UEFI to steady health and verified logins"
    );
    Ok(())
}

/// Compose a published form for a provisioned account of its own and
/// cold-boot it under firmware, with no command line from the host. A disk's
/// ESP kernel and selector find the volume by the identity the image bound;
/// a live medium's selector verifies the medium and its seed stages the
/// provision into the RAM volume. Either way the account logs in over
/// SSH.
fn image_boot(
    runner: &RecipeCheckRunner,
    qemu: &str,
    (code, vars_template): &(PathBuf, PathBuf),
    inputs: &ImageInputs,
    form: Published,
) -> Result<(), String> {
    let (account, name, label, attachment, mem) = match form {
        Published::Disk => (
            IMAGE_ACCOUNT,
            "server.img",
            "image firmware boot",
            // EC2 Nitro exposes EBS root volumes over NVMe. The Azure and
            // EC2 metadata boots above exercise virtio.
            FirmwareAttachment::Nvme,
            SYSTEM_GUEST_MEMORY_MIB,
        ),
        Published::Iso => (
            ISO_ACCOUNT,
            "server.iso",
            "live medium firmware boot",
            FirmwareAttachment::Optical,
            LIVE_MEMORY_MIB,
        ),
    };
    let dir = runner.scratch_dir().join("server-image");
    match fs::remove_dir_all(&dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("remove stale {}: {error}", dir.display()));
        }
        _ => {}
    }
    fs::create_dir(&dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    let client = dir.join("ssh-client");
    let login = HostLogin::prepare(&client, STEM, account)?;
    let identity = server_image::root_owned_identity(runner)?;
    let disk = dir.join(name);
    let id = match form {
        Published::Disk => server_image::compose(
            inputs,
            &identity,
            login.account(),
            server_image::DEFAULT_DISK_GIB * 1024 * 1024 * 1024,
            Format::Raw,
            &dir,
            &disk,
        )?,
        Published::Iso => server_image::compose_iso(inputs, login.account(), &dir, &disk)?,
    };
    // As `cloud-localds` writes one: the hostname in meta-data, keys in
    // user-data under a user whose name the baked account overrides, and
    // a key of a type the server does not admit, which is skipped.
    let seed = match form {
        Published::Disk => {
            let path = dir.join("seed.iso");
            write_server_seed(&path, &login.seed_key()?)?;
            Some(path)
        }
        Published::Iso => None,
    };
    let vars = dir.join("vars.fd");
    efi::copy_input(vars_template, &vars)?;
    println!(
        "   [qemu-boot-server] firmware cold-boots the composed {} {} (deployment {id})",
        if form == Published::Iso {
            "live medium"
        } else {
            "image"
        },
        disk.display()
    );
    let result = boot_source(
        qemu,
        BootSource::Firmware {
            code,
            vars: &vars,
            attachment,
            installation_target: None,
        },
        BootPlan {
            // The live medium is read-only optical media and its boot writes
            // to RAM; the disk image takes its own boot's writes.
            disk: Some(BootDisk::new(&disk, form == Published::Iso)),
            seed: seed.as_deref(),
            cloud: None,
            mem,
            target_marker: HEALTH_STEADY_MARKER,
            kill_on_marker: true,
            extra_append: "",
            user_net: true,
            audio: false,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: None,
            side_channel: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: HEADLESS,
            screen: None,
            shell: None,
            host_login: Some(&login),
        },
        &dir,
        boot_timeout(),
    )?;
    println!(
        "   [qemu-boot-server] {label} elapsed: {:.2}s",
        result.elapsed.as_secs_f64()
    );
    match form {
        Published::Disk => {
            // The volume partition of the NVMe namespace, not a virtio disk.
            let on_nvme = result.console.lines().any(|line| {
                line.starts_with("TD-BOOT-VOLUME ") && line.trim_end().ends_with(" /dev/nvme0n1p2")
            });
            if !on_nvme {
                return Err(format!(
                    "the {label} did not find its volume on the NVMe disk. Last serial \
                     output:\n{}",
                    tail(&result.console, 80)
                ));
            }
            validate_primary_selection(&result, label)?;
            require_selected_deployment(
                &result,
                td_boot_protocol::SELECTED_CURRENT_MARKER,
                &id,
                label,
            )?;
        }
        // A live selector selects no slot: it boots the medium's deployment
        // onto a volume it formats in RAM, which the boot then finds.
        Published::Iso => {
            let on_ram = result.console.lines().any(|line| {
                line.starts_with("TD-BOOT-VOLUME ") && line.trim_end().ends_with(" /dev/ram0")
            });
            let named = format!("{}{id} ", super::encrypted_boot::LIVE_DEPLOYMENT_PREFIX);
            let booted = result.console.lines().any(|line| line.starts_with(&named));
            if !on_ram || !booted {
                return Err(format!(
                    "the {label} did not boot deployment {id} from its RAM volume. Last \
                     serial output:\n{}",
                    tail(&result.console, 80)
                ));
            }
        }
    }
    let evidence = &result.evidence;
    let rebooted = result
        .console
        .lines()
        .any(|line| super::reports_marker(line, HEALTH_REBOOT_MARKER));
    if evidence.kernel_panic
        || !evidence.boot_success
        || !evidence.target
        || !evidence.initramfs_freed
        || !result.marker_killed
        || rebooted
        || !evidence.firstboot_new
        || !evidence.sshd
        || evidence.host_key.is_none()
    {
        return Err(format!(
            "the {label} did not free its initramfs, mint a new identity, start td-sshd, record \
             health \
             {SYSTEM_BOOT_SUCCESS_MARKER:?} and reach {HEALTH_STEADY_MARKER:?} - {}. \
             Last serial output:\n{}",
            result.reason,
            tail(&result.console, 80)
        ));
    }
    no_attempt_state(&result, label)?;
    no_desktop(&result, label)?;
    match form {
        Published::Disk => validate_seeded(&result, label)?,
        Published::Iso => validate_metadata(&result, label, UNSEEDED)?,
    }
    login.verdict(evidence.host_key.as_deref())?;
    fs::remove_dir_all(&dir).map_err(|error| format!("remove {}: {error}", dir.display()))
}

pub(super) fn write_server_seed(path: &Path, key: &str) -> Result<(), String> {
    let user = format!(
        "#cloud-config\n\
                 users:\n  \
                 - name: someone-else\n    \
                 ssh_authorized_keys:\n      \
                 - {}\n      \
                 - ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQ== not-ed25519\n",
        key
    );
    nocloud::write_seed(
        path,
        &format!("instance-id: td-qemu-boot-server\nlocal-hostname: {SEED_HOSTNAME}\n"),
        &user,
    )
}

pub(super) fn seeded_markers(device: &str) -> [String; 4] {
    [
        "TD-METADATA-SKIPPED 1 key(s) other than plain ssh-ed25519".to_string(),
        format!("TD-METADATA-APPLIED nocloud {device} hostname={SEED_HOSTNAME} keys=1"),
        format!("TD-HOSTNAME-READY {SEED_HOSTNAME}"),
        "TD-CLOUD-METADATA-SKIPPED nocloud".to_string(),
    ]
}

/// The seed, /dev/sr0 on q35's AHCI, was read once, its hostname
/// taken and applied, one key written and the RSA key skipped, and the
/// cloud sources stood aside.
fn validate_seeded(result: &BootResult, label: &str) -> Result<(), String> {
    let expected = seeded_markers("/dev/sr0");
    let metadata: Vec<&str> = result
        .console
        .lines()
        .map(str::trim_end)
        .filter(|line| {
            line.starts_with("TD-METADATA-")
                || line.starts_with("TD-CLOUD-METADATA-")
                || line.starts_with("TD-HOSTNAME-READY ")
        })
        .collect();
    if !super::reports_markers(&metadata, &expected) {
        return Err(format!(
            "the {label} should have reported {expected:?} for its NoCloud seed, but \
             reported {metadata:?}. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

/// `path`, with no stale tree from an earlier run under it.
fn fresh_dir(path: &Path) -> Result<PathBuf, String> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("remove stale {}: {error}", path.display()))
        }
        _ => Ok(path.to_owned()),
    }
}

/// What the two metadata units reported, in order: `expected`.
fn validate_metadata(result: &BootResult, label: &str, expected: &[&str]) -> Result<(), String> {
    let metadata: Vec<&str> = result
        .console
        .lines()
        .map(str::trim_end)
        .filter(|line| line.starts_with("TD-METADATA-") || line.starts_with("TD-CLOUD-METADATA-"))
        .collect();
    if !super::reports_markers(&metadata, expected) {
        return Err(format!(
            "the {label} should have reported {expected:?} from its metadata units, but \
             reported {metadata:?}. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

fn no_attempt_state(result: &BootResult, label: &str) -> Result<(), String> {
    if result.evidence.attempt_consumed || result.evidence.attempts_exhausted {
        return Err(format!(
            "the {label} consumed or exhausted a boot-attempt budget. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

/// `validate_health` for a boot that selected current unambiguously, and
/// reported `metadata`.
fn validate_healthy(
    result: &BootResult,
    identity: Identity,
    label: &str,
    metadata: &[&str],
) -> Result<(), String> {
    validate_primary_selection(result, label)?;
    validate_health(result, identity, label)?;
    validate_metadata(result, label, metadata)
}

/// What a healthy server boot printed, and what it must not have.
fn validate_health(result: &BootResult, identity: Identity, label: &str) -> Result<(), String> {
    let console = || tail(&result.console, 80);
    let rebooted = result
        .console
        .lines()
        .any(|line| super::reports_marker(line, HEALTH_REBOOT_MARKER));
    if !result.evidence.boot_success || !result.evidence.target || !result.marker_killed || rebooted
    {
        return Err(format!(
            "the server's {label} did not record deployment health \
             {SYSTEM_BOOT_SUCCESS_MARKER:?} and then reach healthwatch's steady state \
             {HEALTH_STEADY_MARKER:?} without {HEALTH_REBOOT_MARKER:?} - {}. \
             Last serial output:\n{}",
            result.reason,
            console()
        ));
    }
    let evidence = &result.evidence;
    let (firstboot, firstboot_marker) = match identity {
        Identity::Fresh => (evidence.firstboot_new, TD_FIRSTBOOT_NEW_MARKER),
        Identity::Reused => (evidence.firstboot_stable, TD_FIRSTBOOT_STABLE_MARKER),
    };
    if let Some(missing) = (!firstboot)
        .then_some(firstboot_marker)
        .or_else(|| missing_runtime_marker(evidence))
    {
        return Err(format!(
            "the server's {label} recorded health without {missing}. Last serial output:\n{}",
            console()
        ));
    }
    if evidence.host_key.is_none() {
        return Err(format!(
            "the server's {label} reported no per-machine host key. Last serial output:\n{}",
            console()
        ));
    }
    no_desktop(result, label)
}

pub(super) fn missing_runtime_marker(evidence: &super::ConsoleEvidence) -> Option<&'static str> {
    let required = [
        (evidence.root_read_only, SYSTEM_ROOT_RO_MARKER),
        (evidence.etc_read_only, SYSTEM_ETC_RO_MARKER),
        (evidence.etc_mutable, SYSTEM_ETC_MUTABLE_MARKER),
        (evidence.state_writable, SYSTEM_STATE_WRITABLE_MARKER),
        (evidence.state_owner, SYSTEM_STATE_OWNER_MARKER),
        (evidence.login_directory, SYSTEM_LOGIN_DIRECTORY_MARKER),
        (evidence.uutils_runtime, UUTILS_RUNTIME_MARKER),
        (evidence.ripgrep_fd_runtime, RIPGREP_FD_RUNTIME_MARKER),
        (evidence.git_runtime, GIT_RUNTIME_MARKER),
        (evidence.sshd, SSHD_MARKER),
        (evidence.root_ssh_refused, ROOT_SSH_REFUSED_MARKER),
        (evidence.sshd_jail, SSHD_JAIL_MARKER),
        (evidence.su_absent, SU_ABSENT_MARKER),
        (evidence.td_util_runtime, TD_UTIL_RUNTIME_MARKER),
        (evidence.td_txt_runtime, TD_TXT_RUNTIME_MARKER),
        (evidence.td_init_runtime, TD_INIT_RUNTIME_MARKER),
        (evidence.td_login_runtime, TD_LOGIN_RUNTIME_MARKER),
        (evidence.td_sandbox_kernel, TD_SANDBOX_KERNEL_MARKER),
        (evidence.td_jail_transition, TD_JAIL_TRANSITION_MARKER),
        (evidence.td_jail_seccomp, TD_JAIL_SECCOMP_PROBE_MARKER),
        (evidence.td_jail_kill_reaps, TD_JAIL_KILL_REAPS_MARKER),
    ];
    required
        .into_iter()
        .find_map(|(seen, marker)| (!seen).then_some(marker))
}

fn no_desktop(result: &BootResult, label: &str) -> Result<(), String> {
    if let Some(marker) = desktop_marker(&result.evidence) {
        return Err(format!(
            "the server's {label} printed desktop evidence {marker}. Last serial output:\n{}",
            tail(&result.console, 80)
        ));
    }
    Ok(())
}

pub(super) fn desktop_marker(evidence: &super::ConsoleEvidence) -> Option<&'static str> {
    let desktop = [
        (evidence.greeter, GREETER_MARKER),
        (
            evidence.td_compositor_kms_anywhere,
            TD_COMPOSITOR_KMS_MARKER,
        ),
        (evidence.td_busd_runtime, TD_BUSD_RUNTIME_MARKER),
        (evidence.td_firefox, TD_FIREFOX_BOOT_MARKER),
        (evidence.principals_enrolled, TD_PRINCIPALS_MARKER),
    ];
    desktop
        .into_iter()
        .find_map(|(seen, marker)| seen.then_some(marker))
}
