//! Power-loss persistence, candidate acknowledgement and unattended rollback on KVM.
use super::{
    autotest_wait_token, build_td_jail_seccomp_probe, check_persistent_volume,
    create_persistent_volume_layout, kernel_append, provision_selector,
    release_delivery::{fixture_temp::TempDir, Delivery},
    server_image::{root_owned_identity, ImageInputs},
    RecipeCheckRunner, TestProbes, VolumeLayout, VolumePurpose, AUTOTEST_CMDLINE_TOKEN,
    BOOT_FAIL_TARGET_CMDLINE_TOKEN, DEPLOY_INSTALL_CMDLINE_TOKEN, PERSIST_READ_CMDLINE_TOKEN,
    PERSIST_WRITE_CMDLINE_TOKEN, SYSTEM_BOOT_SUCCESS_MARKER, SYSTEM_DEPLOY_INSTALL_MARKER,
    SYSTEM_DEPLOY_ROLLBACK_MARKER, SYSTEM_GUEST_MEMORY_MIB, SYSTEM_PERSIST_READ_MARKER,
    SYSTEM_PERSIST_WRITE_MARKER, SYSTEM_ROOT_RO_MARKER, SYSTEM_SHUTDOWN_MARKER,
    SYSTEM_STATE_WRITABLE_MARKER, TD_FIRSTBOOT_HOST_KEY_PREFIX, TD_FIRSTBOOT_NEW_MARKER,
    TD_FIRSTBOOT_STABLE_MARKER,
};
use td_engine::allocation::Alloc;
mod devbox;
pub(crate) use devbox::run as devbox;
mod install;
mod peer;
mod services;
pub(super) use peer::{child, keypair, output};
pub(crate) use services::run as services;
use std::io::{self, Read};
use std::os::{
    fd::OwnedFd,
    unix::net::{UnixDatagram, UnixStream},
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use td_recipe::{
    shared::{
        SERVER_HEALTH_REBOOT_MARKER, SERVER_HEALTH_STEADY_MARKER, TD_SVC_BUNDLES_REFUSED_MARKER,
    },
    td_boot_protocol as protocol,
};

use super::native_console::error;

// Only the disposable appliance has to pin itself before first boot.
pub(super) fn stage_loopback_key(
    admission: &Alloc,
    seed: &Path,
    private: &Path,
    public: &Path,
) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = child(admission, seed, "@var/lib/td/ssh")?;
    std::fs::DirBuilder::new()
        .mode(0o711)
        .create(&dir)
        .and_then(|()| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o711)))
        .map_err(|e| error(admission, "stage private host directory", e))?;
    for (source, name, mode) in [
        (private, "ssh_host_ed25519_key", 0o600),
        (public, "ssh_host_ed25519_key.pub", 0o644),
    ] {
        let dest = child(admission, &dir, name)?;
        std::fs::copy(source, &dest)
            .and_then(|_| std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode)))
            .map_err(|e| error(admission, "stage test mirror host key", e))?;
    }
    Ok(())
}

/// A bundle table that breaks one bundle rule and nothing else: its one
/// unit runs its bundle's program as root. Root-owned in the image, it is
/// refused whole at boot, so the base boot runs alone.
const REFUSED_BUNDLES: &str = "[bundle probe]\ninterface=1\n\
    digest=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n\n\
    [probe-run]\ntype=daemon\n\
    exec=/bin/td-login exec-service-as root -- /var/opt/probe/bundles/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/bin/probe\n\
    after=services-prepare\nrequires=services-prepare\nstop=leaf\nlog=/var/log/svc/probe-run.log\n";
/// The rule td-svc names refusing it: the trust walk or a parse failure
/// would name something else.
const REFUSED_BUNDLES_REASON: &str = "account 'root': not published as a service account";

pub(super) fn stage_refused_bundles(admission: &Alloc, seed: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let var = child(admission, seed, "@var")?;
    let lib = child(admission, &var, "lib")?;
    let table_dir = child(admission, &lib, "td-svc")?;
    std::fs::DirBuilder::new()
        .mode(0o755)
        .recursive(true)
        .create(&table_dir)
        .map_err(|e| error(admission, "create bundle table directory", e))?;
    for dir in [&var, &lib, &table_dir] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| error(admission, "pin bundle table directory", e))?;
    }
    let table = child(admission, &table_dir, "bundles.conf")?;
    std::fs::write(&table, REFUSED_BUNDLES)
        .and_then(|()| std::fs::set_permissions(&table, std::fs::Permissions::from_mode(0o644)))
        .map_err(|e| error(admission, "stage refused bundle table", e))
}

pub(crate) fn forge(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    use super::server_image::{compose, Disk, FORGE};
    use crate::checks::provisioned_account::ProvisionedAccount;
    let inputs = ImageInputs::build_for(runner, FORGE)?;
    let temp = TempDir::new_in(runner.scratch_dir(), "forge")
        .map_err(|e| error(runner.admission, "forge fixture", e))?;
    let root = temp.path();
    let (code, vars) = firmware(runner, root)?;
    let identity = root_owned_identity(runner)?;
    let mut peer = peer::Peer::prepare(runner, root, "grace", None)?;
    let admission = runner.admission;
    let keygen = child(admission, &output(runner, "td-ssh")?, "bin/td-ssh-keygen")?;
    let private = child(admission, root, "host")?;
    let public = child(admission, root, "host.pub")?;
    let host = keypair(admission, &keygen, &private)?;
    // Keep the peer's single-role keys second, after a shared recovery key.
    let recovery_path = child(admission, root, "recovery")?;
    let recovery = keypair(admission, &keygen, &recovery_path)?;
    let keys = |peer: &str| {
        line(
            admission,
            format_args!("{}\n{}", recovery.trim_end(), peer.trim_end()),
        )
    };
    let mut account = ProvisionedAccount::new(FORGE, "grace", &keys(&peer.public_key)?)?;
    account.enroll_admin(&recovery, false)?;
    account.enroll_forge(
        &keys(&peer.provision_forge(runner, root)?)?,
        message(admission, "local sha1"),
        message(admission, "grace@127.0.0.1 backup.git"),
        line(admission, format_args!("127.0.0.1 {}", host.trim_end()))?,
    )?;
    // The private network contains only the SSH peer. No CA is reachable.
    account.forge_web(
        Some(message(
            runner.admission,
            "review.example.invalid ops@example.invalid https://ca.invalid/directory --defer-acme",
        )),
        Some("direct"),
    )?;
    let disk = child(runner.admission, root, "server.img")?;
    let release = released(runner, FORGE, &inputs, &account, root)?;
    let fixture = compose(
        runner.admission,
        &release.inputs,
        &identity,
        &account,
        Disk::ForgeLoopback {
            private: &private,
            public: &public,
        },
        root,
        &disk,
    )?;
    let initial = fixture.initial_id.as_str();
    release.is_deployment(initial)?;
    drop(release);
    let candidate = fixture.alternate_id.as_str();
    if initial == candidate {
        return Err(message(
            admission,
            "forge update needs a distinct candidate",
        ));
    }
    let partition = line(
        runner.admission,
        format_args!("TD-BOOT-VOLUME {} /dev/vda2", identity.uuid),
    )?;
    let replacement = child(runner.admission, root, "replacement.img")?;
    let fresh = child(runner.admission, root, "replacement.fd")?;
    let copy = |from: &Path, to: &Path| {
        crate::checks::vm_template::copy_sparse_new(from, to)
            .and_then(|()| std::fs::File::open(to)?.sync_all())
            .map_err(|e| error(runner.admission, "copy forge recovery image", e))
    };
    copy(&vars, &fresh)?;
    let boot =
        |volume: &Path, vars: &Path, peer: &peer::Peer, marker: &str, id: &str, pending: bool| {
            use td_engine::allocation::{extend_from_slice_in, push_in};
            let selected = line(
                admission,
                format_args!("{} {id}", protocol::SELECTED_CURRENT_MARKER),
            )?;
            let consumed = attempt_record(admission, id, protocol::DEFAULT_BOOT_ATTEMPTS - 1)?;
            let mut expected = Vec::new();
            extend_from_slice_in(
                admission,
                &mut expected,
                &["efi: EFI v2.7 by EDK II", &partition],
            )
            .map_err(|_| String::new())?;
            if pending {
                push_in(admission, &mut expected, consumed.as_str()).map_err(|_| String::new())?;
            }
            extend_from_slice_in(
                admission,
                &mut expected,
                &[
                    &selected,
                    KEXEC,
                    "TD-PRIMARY-PROFILE-READY grace",
                    marker,
                    SYSTEM_ROOT_RO_MARKER,
                    SYSTEM_STATE_WRITABLE_MARKER,
                    SYSTEM_BOOT_SUCCESS_MARKER,
                    SERVER_HEALTH_STEADY_MARKER,
                ],
            )
            .map_err(|_| String::new())?;
            let machine = Machine {
                runner,
                vmm,
                source: Source::Ovmf {
                    code: &code,
                    vars,
                    optical: false,
                },
                volume,
                seed: None,
                metadata: None,
                peer: Some(peer),
                devbox: None,
            };
            machine.boot("", &expected, End::Cut)
        };
    let key = boot(&disk, &vars, &peer, TD_FIRSTBOOT_NEW_MARKER, initial, false)?;
    // Fence the old disk before giving its identity to a fresh VM.
    let backup = child(admission, root, "backup.img")?;
    copy(&disk, &backup)?;
    std::fs::remove_file(&disk).map_err(|e| error(admission, "retire original forge disk", e))?;
    copy(&backup, &replacement)?;
    let stable = |peer: &peer::Peer, id: &str, pending| {
        if boot(
            &replacement,
            &fresh,
            peer,
            TD_FIRSTBOOT_STABLE_MARKER,
            id,
            pending,
        )? != key
        {
            return Err(message(admission, "forge host key changed across boots"));
        }
        Ok(())
    };
    stable(&peer, initial, false)?;

    // The isolated guest has no upstream Git or issuer. Exercise the
    // installed writer against the test-only candidate in this disk.
    let selector = provision_selector(admission, &inputs.selector, root, &identity)?;
    let script = line(admission, format_args!(
        "#!/bin/td-boot initramfs\nset -e\n/bin/td-boot install /dev/vda2 /volume /volume/{}/{}\nexec /bin/reboot -f\n",
        protocol::VOLUME_CHANNEL_DIR, protocol::CHANNEL_CANDIDATE,
    ))?;
    let archive = super::fixture_archive(
        admission,
        &[td_engine::cpio::Entry {
            name: "init",
            mode: 0o755,
            kind: td_engine::cpio::Kind::File(script.as_bytes()),
        }],
    )?;
    super::append_selector_archive(admission, &selector, &archive)?;
    Machine {
        runner,
        vmm,
        source: Source::Linux {
            kernel: &inputs.kernel,
            selector: &selector,
            btrfs: None,
        },
        volume: &replacement,
        seed: None,
        metadata: None,
        peer: None,
        devbox: None,
    }
    .run("", &[candidate], End::Reboot, DiskAccess::ReadWrite)?;
    peer.forge = Some(peer::Forge::Readback);
    stable(&peer, candidate, true)?;
    peer.forge_rollback(admission, &recovery_path, candidate, initial)?;
    stable(&peer, candidate, false)?;
    peer.forge = Some(peer::Forge::Readback);
    stable(&peer, initial, false)
}

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let inputs = ImageInputs::build(runner)?;
    let scratch = TempDir::new_in(runner.scratch_dir(), "native-server")
        .map_err(|e| error(runner.admission, "create server fixture", e))?;
    let identity = root_owned_identity(runner)?;
    published(runner, vmm, scratch.path(), &inputs, &identity)?;
    let selector = provision_selector(
        runner.admission,
        &inputs.selector,
        scratch.path(),
        &identity,
    )?;
    let volume = child(runner.admission, scratch.path(), "server.btrfs")?;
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
        None,
        None,
    )?;
    let selection = line(
        runner.admission,
        format_args!(
            "{} {}",
            protocol::SELECTED_CURRENT_MARKER,
            fixture.initial_id
        ),
    )?;
    let machine = Machine {
        runner,
        vmm,
        source: Source::Linux {
            kernel: &inputs.kernel,
            selector: &selector,
            btrfs: Some(&inputs.btrfs),
        },
        volume: &volume,
        seed: None,
        metadata: None,
        peer: None,
        devbox: None,
    };
    let mut original_key = None;
    for (token, firstboot, persist) in [
        (
            PERSIST_WRITE_CMDLINE_TOKEN,
            TD_FIRSTBOOT_NEW_MARKER,
            SYSTEM_PERSIST_WRITE_MARKER,
        ),
        (
            PERSIST_READ_CMDLINE_TOKEN,
            TD_FIRSTBOOT_STABLE_MARKER,
            SYSTEM_PERSIST_READ_MARKER,
        ),
    ] {
        let key = machine.boot(
            token,
            &[
                &selection,
                KEXEC,
                firstboot,
                SYSTEM_ROOT_RO_MARKER,
                SYSTEM_STATE_WRITABLE_MARKER,
                persist,
            ],
            End::Cut,
        )?;
        if original_key.as_ref().is_some_and(|first| first != &key) {
            return Err(message(
                runner.admission,
                "host key changed after power loss",
            ));
        }
        original_key = Some(key);
    }

    let probe = build_td_jail_seccomp_probe(runner)?;
    // A bundle table that breaks a bundle rule costs only itself (SERVICES.md,
    // "Boot"): td-svc refuses it and runs the base table, whose health is
    // recorded and acted on, and services-prepare, after healthwatch, refuses
    // it too and creates nothing.
    create_persistent_volume_layout(
        &inputs.deployment,
        &inputs.mkfs,
        &inputs.btrfs,
        &volume,
        VolumeLayout::RefusedBundles(runner.admission),
        true,
        &identity,
        TestProbes::seccomp(&probe),
        VolumePurpose::Fixture,
        None,
        None,
        None,
    )?;
    let healthy = line(
        runner.admission,
        format_args!(
            "{AUTOTEST_CMDLINE_TOKEN} {}",
            autotest_wait_token(super::boot_timeout())
        ),
    )?;
    machine.boot(
        &healthy,
        &[
            &selection,
            KEXEC,
            TD_FIRSTBOOT_NEW_MARKER,
            SYSTEM_BOOT_SUCCESS_MARKER,
            SERVER_HEALTH_STEADY_MARKER,
            TD_SVC_BUNDLES_REFUSED_MARKER,
        ],
        End::Cut,
    )?;

    let mut delivery = Delivery::new(runner, super::server::STEM)?;
    let fixture = create_persistent_volume_layout(
        &inputs.deployment,
        &inputs.mkfs,
        &inputs.btrfs,
        &volume,
        VolumeLayout::Transactional,
        true,
        &identity,
        TestProbes::seccomp(&probe),
        VolumePurpose::Fixture,
        None,
        None,
        Some(&mut delivery),
    )?;
    machine.clouds(scratch.path(), &inputs, &identity, &probe)?;
    machine.nocloud(scratch.path(), &fixture.initial_id)?;
    let trial = child(runner.admission, scratch.path(), "healthy-trial.btrfs")?;
    let key = machine.transactions(&fixture.initial_id, &fixture.alternate_id, &trial)?;
    if original_key == Some(key) {
        return Err(message(
            runner.admission,
            "independent server volumes reported the same host key",
        ));
    }
    Ok(())
}

pub(super) fn firmware(
    runner: &RecipeCheckRunner,
    root: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    let firmware = peer::output(runner, "ovmf-test-firmware")?;
    let expand = |source, destination, length| {
        let bytes =
            td_engine::bzip2::decompress_file(&peer::child(runner.admission, &firmware, source)?)?;
        if bytes.len() != length {
            return Err(error(
                runner.admission,
                "unexpected OVMF image length",
                source,
            ));
        }
        let path = peer::child(runner.admission, root, destination)?;
        std::fs::write(&path, bytes)
            .map_err(|e| error(runner.admission, "write private OVMF image", e))?;
        Ok(path)
    };
    let code = expand("code.fd.bz2", "code.fd", 3_653_632)?;
    let vars = expand("vars.fd.bz2", "vars.fd", 540_672)?;
    Ok((code, vars))
}

/// td-net's refusal of a release older than one seen (net/src/release/format.rs).
const REPLAY: &str = "release replay or version equivocation";

/// `stem`'s deployment as `./build-server-image --from-release` takes it: from
/// a file repository signed with this run's keys, by the target's own td-net.
/// Its state is keyed by the root and not the URL, so another repository
/// signed for the same root cannot offer the release before it.
fn released(
    runner: &RecipeCheckRunner,
    stem: &'static str,
    built: &ImageInputs,
    account: &crate::checks::provisioned_account::ProvisionedAccount,
    root: &Path,
) -> Result<super::server_release::Fetched, String> {
    use super::server_release::{fetch_with, Source, Tools};
    use std::os::unix::fs::PermissionsExt;
    let admission = runner.admission;
    let mut delivery = super::release_delivery::Delivery::new(runner, stem)?;
    delivery.publish("older", &built.deployment)?;
    delivery.publish("newer", &built.deployment)?;
    let home = child(admission, root, "release-home")?;
    let trust = delivery.path("root")?;
    let tools = Tools {
        builder: PathBuf::from(runner.builder_command().get_program()),
        btrfs: PathBuf::from(&built.btrfs),
        gateway: built.gateway.as_ref().map(PathBuf::from),
        net: PathBuf::from(&delivery.program),
        root: PathBuf::from(&trust),
    };
    let fetch = |repo: &str| {
        let url = line(admission, format_args!("file:{}", delivery.path(repo)?))?;
        fetch_with(
            &tools,
            &home,
            &Source {
                url: Some(url),
                root: Some(PathBuf::from(&trust)),
            },
            stem,
            account,
        )
    };
    drop(fetch("newer")?);
    match fetch("older") {
        Err(why) if why.contains(REPLAY) => {}
        Err(why) => {
            return Err(line(
                admission,
                format_args!("an older release failed for another reason: {why}"),
            )?)
        }
        Ok(_) => {
            return Err(message(
                admission,
                "another repository offered an older release",
            ))
        }
    }
    let release = fetch("newer")?;
    if release.commit != super::release_delivery::COMMIT {
        return Err(message(admission, "the release names another commit"));
    }
    for name in [
        protocol::MANIFEST_NAME,
        "bzImage",
        "initramfs.cpio",
        "root.erofs",
    ] {
        let path = child(admission, &release.inputs.deployment, name)?;
        let mode = std::fs::metadata(&path)
            .map_err(|e| error(admission, "inspect a fetched payload", e))?
            .permissions()
            .mode();
        if mode & 0o7777 != 0o444 {
            return Err(message(admission, "a fetched payload has another mode"));
        }
    }
    Ok(release)
}

fn published(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    parent: &Path,
    inputs: &ImageInputs,
    identity: &super::RunVolume,
) -> Result<(), String> {
    use super::server_image::{compose, Disk, Format, DEFAULT_DISK_GIB};
    use crate::checks::provisioned_account::ProvisionedAccount;
    let scratch = TempDir::new_in(parent, "published")
        .map_err(|e| error(runner.admission, "create published image fixture", e))?;
    let root = scratch.path();
    let (code, vars) = firmware(runner, root)?;
    let disk_dir = TempDir::new_in(root, "disk")
        .map_err(|e| error(runner.admission, "create disk fixture", e))?;
    let root = disk_dir.path();
    let peer = peer::Peer::published(runner, root, "grace", None)?;
    let account =
        ProvisionedAccount::new(super::server::STEM, "grace", peer.public_key.trim_end())?;
    let disk = peer::child(runner.admission, root, "server.img")?;
    let release = released(runner, super::server::STEM, inputs, &account, root)?;
    let id = compose(
        runner.admission,
        &release.inputs,
        identity,
        &account,
        Disk::Published {
            bytes: DEFAULT_DISK_GIB << 30,
            format: Format::Raw,
        },
        root,
        &disk,
    )?
    .initial_id;
    release.is_deployment(&id)?;
    drop(release);
    let selected = line(
        runner.admission,
        format_args!("{} {id}", protocol::SELECTED_CURRENT_MARKER),
    )?;
    let partition = line(
        runner.admission,
        format_args!("TD-BOOT-VOLUME {} /dev/vda2", identity.uuid),
    )?;
    let machine = Machine {
        runner,
        vmm,
        source: Source::Ovmf {
            code: &code,
            vars: &vars,
            optical: false,
        },
        volume: &disk,
        seed: None,
        metadata: None,
        peer: Some(&peer),
        devbox: None,
    };
    let markers = [
        "efi: EFI v2.7 by EDK II",
        &partition,
        &selected,
        KEXEC,
        "TD-PRIMARY-PROFILE-READY grace",
        TD_FIRSTBOOT_NEW_MARKER,
        SYSTEM_ROOT_RO_MARKER,
        SYSTEM_STATE_WRITABLE_MARKER,
        SYSTEM_BOOT_SUCCESS_MARKER,
        SERVER_HEALTH_STEADY_MARKER,
    ];
    {
        let seeded_dir = TempDir::new_in(root, "seeded")
            .map_err(|e| error(runner.admission, "create seeded disk fixture", e))?;
        let seeded_root = seeded_dir.path();
        let baked = peer::child(runner.admission, root, "metadata")?;
        let seeded_peer = peer::Peer::published(runner, seeded_root, "grace", Some(&baked))?;
        if seeded_peer.public_key == peer.public_key {
            return Err(message(
                runner.admission,
                "NoCloud and baked SSH keys must differ",
            ));
        }
        let seed = peer::child(runner.admission, seeded_root, "seed.iso")?;
        super::server::write_server_seed(
            runner.admission,
            &seed,
            seeded_peer.public_key.trim_end(),
        )?;
        let digest = crate::sha256::sha256_file(&seed)
            .map_err(|e| error(runner.admission, "hash seed", e))?;
        let copy = peer::child(runner.admission, seeded_root, "server.img")?;
        crate::checks::vm_template::copy_sparse_new(&disk, &copy)
            .map_err(|e| error(runner.admission, "copy published disk before first boot", e))?;
        let expected = super::server::seeded_markers("/dev/vdb");
        let metadata = expected.each_ref().map(String::as_str);
        Machine {
            volume: &copy,
            seed: Some(&seed),
            metadata: Some(&metadata),
            peer: Some(&seeded_peer),
            ..machine
        }
        .boot("", &markers, End::Cut)?;
        if crate::sha256::sha256_file(&seed)
            .map_err(|e| error(runner.admission, "rehash seed", e))?
            != digest
        {
            return Err(message(
                runner.admission,
                "published disk boot modified its NoCloud seed",
            ));
        }
    }
    machine.boot("", &markers, End::Cut)?;
    let iso_dir = TempDir::new_in(scratch.path(), "optical")
        .map_err(|e| error(runner.admission, "create optical fixture", e))?;
    let root = iso_dir.path();
    let mut peer = peer::Peer::published(runner, root, "hedy", None)?;
    let mut account =
        ProvisionedAccount::new(super::server::STEM, "hedy", peer.public_key.trim_end())?;
    let (admin, grants) = peer.provision_admin(runner, root)?;
    account.enroll_admin(&admin, false)?;
    let iso = peer::child(runner.admission, root, "server.iso")?;
    let id = super::server_image::compose_iso(runner.admission, inputs, &account, root, &iso)?;
    let deployment = line(
        runner.admission,
        format_args!(
            "{}{id} volume ",
            super::encrypted_boot::LIVE_DEPLOYMENT_PREFIX
        ),
    )?;
    let digest = crate::sha256::sha256_file(&iso)
        .map_err(|e| error(runner.admission, "hash optical medium", e))?;
    let live = Machine {
        source: Source::Ovmf {
            code: &code,
            vars: &vars,
            optical: true,
        },
        volume: &iso,
        peer: Some(&peer),
        ..machine
    };
    live.boot(
        "",
        &[
            "efi: EFI v2.7 by EDK II",
            "td-boot: install medium /dev/sr0",
            &deployment,
            KEXEC,
            "td-boot: live provision for hedy (1 key(s))",
            RAM_VOLUME,
            "TD-PRIMARY-PROFILE-READY hedy",
            TD_FIRSTBOOT_NEW_MARKER,
            SYSTEM_ROOT_RO_MARKER,
            SYSTEM_STATE_WRITABLE_MARKER,
            SYSTEM_BOOT_SUCCESS_MARKER,
            SERVER_HEALTH_STEADY_MARKER,
        ],
        End::Cut,
    )?;
    let installed = child(runner.admission, root, "installed.img")?;
    install::from_iso(
        runner.admission,
        vmm,
        &code,
        &vars,
        &iso,
        &installed,
        &id,
        &grants,
    )?;
    peer.expect_installed_admin(runner.admission)?;
    let selected = line(
        runner.admission,
        format_args!("{} {id}", protocol::SELECTED_CURRENT_MARKER),
    )?;
    Machine {
        source: Source::Ovmf {
            code: &code,
            vars: &vars,
            optical: false,
        },
        volume: &installed,
        peer: Some(&peer),
        ..machine
    }
    .boot(
        "",
        &[
            &selected,
            KEXEC,
            "TD-PRIMARY-PROFILE-READY hedy",
            TD_FIRSTBOOT_NEW_MARKER,
            SYSTEM_ROOT_RO_MARKER,
            SYSTEM_STATE_WRITABLE_MARKER,
            SYSTEM_BOOT_SUCCESS_MARKER,
            SERVER_HEALTH_STEADY_MARKER,
        ],
        End::Cut,
    )?;
    if crate::sha256::sha256_file(&iso)
        .map_err(|e| error(runner.admission, "rehash optical medium", e))?
        != digest
    {
        return Err(message(
            runner.admission,
            "published optical medium changed",
        ));
    }
    Ok(())
}

const CLOUD_ACCOUNT: &str = "ada";

impl Machine<'_> {
    fn clouds(
        &self,
        parent: &Path,
        inputs: &ImageInputs,
        identity: &super::RunVolume,
        probe: &Path,
    ) -> Result<(), String> {
        let runner = self.runner;
        use crate::checks::provisioned_account::ProvisionedAccount;
        let scratch = TempDir::new_in(parent, "cloud")
            .map_err(|e| error(runner.admission, "create cloud fixture", e))?;
        let root = scratch.path();
        let provisioned = peer::child(runner.admission, root, "provisioned")?;
        let keygen = peer::child(
            runner.admission,
            &peer::output(runner, "td-ssh")?,
            "bin/td-ssh-keygen",
        )?;
        let public = peer::keypair(runner.admission, &keygen, &provisioned)?;
        let account =
            ProvisionedAccount::new(super::server::STEM, CLOUD_ACCOUNT, public.trim_end())?;
        let volume = peer::child(runner.admission, root, "cloud.btrfs")?;
        let fixture = create_persistent_volume_layout(
            &inputs.deployment,
            &inputs.mkfs,
            &inputs.btrfs,
            &volume,
            VolumeLayout::Basic,
            true,
            identity,
            TestProbes::seccomp(probe),
            VolumePurpose::Fixture,
            None,
            Some(&account),
            None,
        )?;
        let selected = line(
            runner.admission,
            format_args!(
                "{} {}",
                protocol::SELECTED_CURRENT_MARKER,
                fixture.initial_id
            ),
        )?;
        let healthy = line(
            runner.admission,
            format_args!(
                "{AUTOTEST_CMDLINE_TOKEN} {} {}",
                autotest_wait_token(super::boot_timeout()),
                td_recipe::shared::NOCLOUD_KEY_CHECK_TOKEN
            ),
        )?;
        let mut original = None;
        for (cloud, firstboot, records) in [
            (
                "azure",
                TD_FIRSTBOOT_NEW_MARKER,
                &[
                    "TD-METADATA-NONE",
                    "TD-CLOUD-METADATA-APPLIED azure hostname=td-azure-host keys=1",
                    "TD-CLOUD-METADATA-READY azure incarnation=3",
                ][..],
            ),
            (
                "ec2",
                TD_FIRSTBOOT_STABLE_MARKER,
                &[
                    "TD-METADATA-NONE",
                    "TD-CLOUD-METADATA-APPLIED ec2 hostname=td-ec2-host keys=1",
                ][..],
            ),
        ] {
            let dir = TempDir::new_in(root, cloud)
                .map_err(|e| error(runner.admission, "create peer fixture", e))?;
            let peer = peer::Peer::prepare(
                runner,
                dir.path(),
                CLOUD_ACCOUNT,
                Some((cloud, &provisioned)),
            )?;
            let readback = line(
                runner.admission,
                format_args!(
                    "{}  /run/td-metadata-authorized-keys",
                    crate::sha256::hex_digest(peer.public_key.as_bytes())
                ),
            )?;
            let machine = Machine {
                volume: &volume,
                peer: Some(&peer),
                metadata: Some(records),
                ..*self
            };
            let key = machine.boot(
                &healthy,
                &[
                    &selected,
                    KEXEC,
                    firstboot,
                    &readback,
                    SYSTEM_BOOT_SUCCESS_MARKER,
                    SERVER_HEALTH_STEADY_MARKER,
                ],
                End::Cut,
            )?;
            if original.is_some_and(|old| old != key) {
                return Err(message(
                    runner.admission,
                    "host key changed between cloud boots",
                ));
            }
            original = Some(key);
        }
        Ok(())
    }

    fn nocloud(&self, parent: &Path, initial: &str) -> Result<(), String> {
        let runner = self.runner;
        let scratch = TempDir::new_in(parent, "nocloud")
            .map_err(|e| error(runner.admission, "create NoCloud fixture", e))?;
        let volume = child(runner.admission, scratch.path(), "seeded.btrfs")?;
        let seed = child(runner.admission, scratch.path(), "seed.iso")?;
        let peer = peer::Peer::prepare(runner, scratch.path(), "tester", None)?;
        let key = peer.public_key.trim_end();
        super::server::write_server_seed(runner.admission, &seed, key)?;
        let digest = crate::sha256::sha256_file(&seed)
            .map_err(|e| error(runner.admission, "hash seed", e))?;
        crate::checks::vm_template::copy_sparse_new(self.volume, &volume)
            .map_err(|e| error(runner.admission, "copy fresh server volume", e))?;
        let expected = super::server::seeded_markers("/dev/vdb");
        let metadata = expected.each_ref().map(String::as_str);
        let seeded = Machine {
            volume: &volume,
            seed: Some(&seed),
            metadata: Some(&metadata),
            peer: Some(&peer),
            ..*self
        };
        let healthy = line(
            runner.admission,
            format_args!(
                "{AUTOTEST_CMDLINE_TOKEN} {} {} {}",
                autotest_wait_token(super::boot_timeout()),
                td_recipe::shared::NOCLOUD_KEY_CHECK_TOKEN,
                td_recipe::shared::ISOLATED_NETWORK_TOKEN
            ),
        )?;
        let contents = line(runner.admission, format_args!("{key}\n"))?;
        let readback = line(
            runner.admission,
            format_args!(
                "{}  /run/td-metadata-authorized-keys",
                crate::sha256::hex_digest(contents.as_bytes())
            ),
        )?;
        let selected = line(
            runner.admission,
            format_args!("{} {initial}", protocol::SELECTED_CURRENT_MARKER),
        )?;
        seeded.boot(
            &healthy,
            &[
                &selected,
                KEXEC,
                TD_FIRSTBOOT_NEW_MARKER,
                &readback,
                td_recipe::shared::ISOLATED_LEASE_MARKER,
                td_recipe::shared::ISOLATED_DNS_MARKER,
                SYSTEM_BOOT_SUCCESS_MARKER,
                SERVER_HEALTH_STEADY_MARKER,
            ],
            End::Cut,
        )?;
        if crate::sha256::sha256_file(&seed)
            .map_err(|e| error(runner.admission, "rehash seed", e))?
            != digest
        {
            return Err(message(
                runner.admission,
                "server modified the read-only NoCloud seed",
            ));
        }
        Ok(())
    }

    fn read_only_recovery(&self, previous: &str) -> Result<(), String> {
        let admission = self.runner.admission;
        let Source::Linux {
            kernel,
            selector,
            btrfs,
        } = self.source
        else {
            return Err(message(
                admission,
                "read-only trial requires a direct-boot fixture",
            ));
        };
        let parent = self.volume.parent().ok_or("missing trial directory")?;
        let initrd = child(admission, parent, "replay-initramfs.cpio")?;
        // A power cut can leave the install in the Btrfs tree log. Unmount
        // this private clone cleanly without selecting or starting a deployment.
        let archive = super::fixture_archive(
            admission,
            &[td_engine::cpio::Entry {
                name: "init",
                mode: 0o755,
                kind: td_engine::cpio::Kind::File(
                    b"#!/bin/td-boot initramfs
set -e
/bin/mount -t btrfs -o rw,nodev,nosuid,noexec /dev/vda /volume
/bin/umount /volume
echo TD-BTRFS-REPLAY-COMPLETE
exec /bin/reboot -f
",
                ),
            }],
        )?;
        let length = std::fs::copy(selector, &initrd)
            .map_err(|e| error(admission, "copy replay initramfs", e))?;
        super::append_initramfs(
            admission,
            &initrd,
            usize::try_from(length).map_err(|e| error(admission, "replay initramfs size", e))?,
            &archive,
        )?;
        Machine {
            source: Source::Linux {
                kernel,
                selector: &initrd,
                btrfs,
            },
            ..*self
        }
        .run(
            "",
            &["TD-BTRFS-REPLAY-COMPLETE"],
            End::Reboot,
            DiskAccess::ReadWrite,
        )?;
        let digest = crate::sha256::sha256_file(self.volume)
            .map_err(|e| error(admission, "hash pending disk", e))?;
        self.run(
            "",
            &[protocol::BOOKKEEPING_UNAVAILABLE_MARKER, previous],
            End::Cut,
            DiskAccess::ReadOnly,
        )?;
        if crate::sha256::sha256_file(self.volume)
            .map_err(|e| error(admission, "rehash pending disk", e))?
            != digest
        {
            return Err(message(
                admission,
                "read-only recovery modified the pending disk",
            ));
        }
        Ok(())
    }

    fn transactions(
        &self,
        initial: &str,
        candidate: &str,
        trial: &Path,
    ) -> Result<Fingerprint, String> {
        let admission = self.runner.admission;
        if initial == candidate {
            return Err(message(
                admission,
                "transaction fixture has identical deployments",
            ));
        }
        let current = protocol::SELECTED_CURRENT_MARKER;
        let select_initial = line(admission, format_args!("{current} {initial}"))?;
        let select_candidate = line(admission, format_args!("{current} {candidate}"))?;
        let healthy = line(
            admission,
            format_args!(
                "{AUTOTEST_CMDLINE_TOKEN} {}",
                autotest_wait_token(super::boot_timeout())
            ),
        )?;
        let install = line(
            admission,
            format_args!("{healthy} {DEPLOY_INSTALL_CMDLINE_TOKEN}"),
        )?;
        let key = self.boot(
            &install,
            &[
                &select_initial,
                KEXEC,
                TD_FIRSTBOOT_NEW_MARKER,
                SYSTEM_DEPLOY_INSTALL_MARKER,
                SYSTEM_DEPLOY_ROLLBACK_MARKER,
                SYSTEM_BOOT_SUCCESS_MARKER,
                SERVER_HEALTH_STEADY_MARKER,
            ],
            End::Cut,
        )?;
        let previous = line(
            admission,
            format_args!("{} {initial}", protocol::SELECTED_PREVIOUS_MARKER),
        )?;
        // Keep the power-cut original for the failed-boot sequence.
        crate::checks::vm_template::copy_sparse_new(self.volume, trial)
            .map_err(|e| error(admission, "copy installed candidate disk", e))?;
        let successful = Machine {
            volume: trial,
            ..*self
        };
        successful.read_only_recovery(&previous)?;
        successful.acknowledge(&healthy, candidate, &select_candidate, key)?;

        let fail = line(
            admission,
            format_args!("{healthy} {BOOT_FAIL_TARGET_CMDLINE_TOKEN}"),
        )?;
        for remaining in (0..protocol::DEFAULT_BOOT_ATTEMPTS).rev() {
            let consumed = attempt_record(admission, candidate, remaining)?;
            let seen = self.boot(
                &fail,
                &[
                    &consumed,
                    &select_candidate,
                    KEXEC,
                    TD_FIRSTBOOT_STABLE_MARKER,
                    SERVER_HEALTH_REBOOT_MARKER,
                    SYSTEM_SHUTDOWN_MARKER,
                ],
                End::Reboot,
            )?;
            if seen != key {
                return Err(message(admission, "candidate changed the machine host key"));
            }
        }
        let exhausted = line(
            admission,
            format_args!(
                "{} {candidate} -> {initial}",
                protocol::ATTEMPTS_EXHAUSTED_MARKER
            ),
        )?;
        let seen = self.boot(
            &healthy,
            &[
                &exhausted,
                &previous,
                KEXEC,
                TD_FIRSTBOOT_STABLE_MARKER,
                SYSTEM_BOOT_SUCCESS_MARKER,
                SERVER_HEALTH_STEADY_MARKER,
            ],
            End::Cut,
        )?;
        if seen != key {
            return Err(message(admission, "rollback changed the machine host key"));
        }
        Ok(key)
    }

    fn acknowledge(
        &self,
        healthy: &str,
        candidate: &str,
        selected: &str,
        key: Fingerprint,
    ) -> Result<(), String> {
        let admission = self.runner.admission;
        let consumed = attempt_record(admission, candidate, protocol::DEFAULT_BOOT_ATTEMPTS - 1)?;
        let pending = [
            consumed.as_str(),
            selected,
            KEXEC,
            TD_FIRSTBOOT_STABLE_MARKER,
            SYSTEM_BOOT_SUCCESS_MARKER,
            SERVER_HEALTH_STEADY_MARKER,
        ];
        let [_, acknowledged @ ..] = &pending;
        for markers in [pending.as_slice(), acknowledged.as_slice()] {
            if self.boot(healthy, markers, End::Cut)? != key {
                return Err(message(
                    admission,
                    "healthy candidate changed the machine host key",
                ));
            }
        }
        Ok(())
    }
}

fn attempt_record(admission: &Alloc, candidate: &str, remaining: u8) -> Result<String, String> {
    line(
        admission,
        format_args!(
            "{} {candidate} remaining={remaining}",
            protocol::ATTEMPT_CONSUMED_MARKER
        ),
    )
}

fn message(admission: &Alloc, text: &str) -> String {
    td_engine::allocation::string_in(admission, text).unwrap_or_default()
}

fn line(admission: &Alloc, args: std::fmt::Arguments<'_>) -> Result<String, String> {
    td_engine::allocation::format_in(admission, args).map_err(|_| String::new())
}

const RAM_VOLUME: &str = "TD-BOOT-VOLUME";
const KEXEC: &str = "kexec_core: Starting new kernel";
type Fingerprint = [u8; super::SHA256_FINGERPRINT_LEN];

#[derive(Clone, Copy, PartialEq)]
enum End {
    Cut,
    Reboot,
}

#[derive(Clone, Copy)]
enum DiskAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Linux {
        kernel: &'a Path,
        selector: &'a Path,
        // Only a bare filesystem can be checked directly. A forge disk is GPT.
        btrfs: Option<&'a Path>,
    },
    Ovmf {
        code: &'a Path,
        vars: &'a Path,
        optical: bool,
    },
}

struct Machine<'a> {
    runner: &'a RecipeCheckRunner<'a>,
    vmm: &'a Path,
    source: Source<'a>,
    volume: &'a Path,
    seed: Option<&'a Path>,
    metadata: Option<&'a [&'a str]>,
    peer: Option<&'a peer::Peer>,
    /// A devbox's public network, forward and controls, without a peer.
    devbox: Option<&'a devbox::Forward<'a>>,
}

impl Machine<'_> {
    fn boot(&self, token: &str, markers: &[&str], end: End) -> Result<Fingerprint, String> {
        let admission = self.runner.admission;
        self.run(token, markers, end, DiskAccess::ReadWrite)?
            .ok_or_else(|| message(admission, "boot reported no host key"))
    }

    fn run(
        &self,
        token: &str,
        markers: &[&str],
        end: End,
        access: DiskAccess,
    ) -> Result<Option<Fingerprint>, String> {
        let admission = self.runner.admission;
        let disk = match access {
            DiskAccess::ReadOnly => "--disk-ro",
            DiskAccess::ReadWrite => "--disk-rw",
        };
        let (mut serial, guest) =
            UnixStream::pair().map_err(|e| error(admission, "create serial channel", e))?;
        let mut command = Command::new(self.vmm);
        let medium = match self.source {
            Source::Linux {
                kernel, selector, ..
            } => {
                command.arg(kernel).arg(selector).arg(kernel_append(token));
                command.args(platform_args(self.devbox.is_some()));
                disk
            }
            Source::Ovmf {
                code,
                vars,
                optical,
            } => {
                command.arg("--ovmf").arg(code).arg(vars);
                if optical {
                    "--cdrom-ro"
                } else {
                    disk
                }
            }
        };
        command
            .args(["--memory-mib", SYSTEM_GUEST_MEMORY_MIB, medium])
            .arg(self.volume)
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(guest)));
        let link = if self.peer.is_some() {
            let (server, client) =
                UnixDatagram::pair().map_err(|e| error(admission, "create Ethernet link", e))?;
            command
                .args(["--net", "pair-server"])
                .stdin(Stdio::from(OwnedFd::from(server)));
            Some(client)
        } else {
            None
        };
        if let Some(path) = self.seed {
            command.arg("--seed-ro").arg(path);
        }
        if let Some(forward) = self.devbox {
            if end != End::Cut {
                return Err(message(admission, "a devbox boot ends with its login"));
            }
            if link.is_some() {
                return Err(message(admission, "a devbox has no peer"));
            }
            forward.arguments(admission, &mut command)?;
        }
        let mut service = match (
            self.peer,
            self.peer.and_then(|peer| peer.cloud),
            link.as_ref(),
        ) {
            (Some(peer), Some(cloud), Some(link)) => {
                command.args(["--cloud", cloud]);
                Some(peer.serve(admission, self.vmm, link, cloud)?)
            }
            _ => None,
        };
        let mut child = Guest(
            command
                .spawn()
                .map_err(|e| error(admission, "start td-vmm", e))?,
        );
        drop(command);
        let start = Instant::now();
        let timeout = super::boot_timeout();
        let checks = match self.source {
            Source::Ovmf { .. } => Checks::Published(self.metadata),
            // A devbox boot asks for no autotest, so its health is what a
            // published server reports.
            Source::Linux { .. } if self.devbox.is_some() => Checks::Published(self.metadata),
            Source::Linux { .. } => Checks::Fixture(self.metadata),
        };
        let (key, keys) = observe_keys(
            admission,
            &mut serial,
            markers,
            end,
            start,
            timeout,
            checks,
            self.devbox.is_some(),
        )
        .map_err(|e| super::native_console::context(admission, token, e))?;
        if let Some(forward) = self.devbox {
            forward.finish(admission, &serial, &mut child, keys)?;
        } else {
            match (end, self.peer.zip(link)) {
                (End::Cut, Some((peer, link))) => {
                    let fingerprint = key
                        .as_ref()
                        .ok_or("server did not report its SSH host key")?;
                    serial
                        .set_read_timeout(None)
                        .map_err(|e| error(admission, "server console timeout", e))?;
                    std::thread::scope(|scope| {
                        let mut reader = &serial;
                        let drain = std::thread::Builder::new()
                            .spawn_scoped(scope, move || io::copy(&mut reader, &mut io::sink()))
                            .map_err(|e| error(admission, "start server console drain", e))?;
                        let login = (|| {
                            if let Some(service) = service.as_mut() {
                                service.finish(admission)?;
                            }
                            peer.login(
                                admission,
                                self.vmm,
                                link,
                                fingerprint,
                                markers.contains(&TD_FIRSTBOOT_STABLE_MARKER),
                            )
                        })();
                        let cut = child.stop();
                        // Also release the reader if a failed power cut left the writer open.
                        let _ = serial.shutdown(std::net::Shutdown::Read);
                        let drained = std::thread::ScopedJoinHandle::join(drain)
                            .map_err(|_| message(admission, "server console drain panicked"))?;
                        login?;
                        cut.map_err(|e| error(admission, "cut power", e))?;
                        drained.map_err(|e| error(admission, "drain server console", e))?;
                        Ok::<_, String>(())
                    })?;
                }
                (End::Cut, None) => child.stop().map_err(|e| error(admission, "cut power", e))?,
                (End::Reboot, _) => child.wait_reset(admission, start, timeout)?,
            }
        }
        if let Source::Linux {
            btrfs: Some(btrfs), ..
        } = self.source
        {
            check_persistent_volume(btrfs, self.volume)?;
        }
        Ok(key)
    }
}

/// Without the tables Linux ticks from the PIT and can stop
/// (td-vmm/DESIGN.md, "UEFI boot"). A devbox's own arguments ask for them.
fn platform_args(devbox: bool) -> &'static [&'static str] {
    if devbox {
        &[]
    } else {
        &["--acpi"]
    }
}

pub(super) struct Guest(pub(super) Child);

impl Guest {
    fn wait_reset(
        &mut self,
        admission: &Alloc,
        start: Instant,
        timeout: Duration,
    ) -> Result<(), String> {
        loop {
            if let Some(status) = self
                .0
                .try_wait()
                .map_err(|e| error(admission, "wait for guest reset", e))?
            {
                if !status.success() {
                    return Err(error(admission, "guest reset", status));
                }
                return Ok(());
            }
            if start.elapsed() >= timeout {
                return Err(message(admission, "td-vmm did not exit on guest reset"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    pub(super) fn stop(&mut self) -> io::Result<()> {
        if self.stop_or_reset()? {
            return Err(io::Error::other(
                "guest stopped before the oracle cut power",
            ));
        }
        Ok(())
    }

    /// Reap the guest and report whether it reset before the power cut.
    pub(super) fn stop_or_reset(&mut self) -> io::Result<bool> {
        use std::os::unix::process::ExitStatusExt;
        self.0.kill()?;
        let status = self.0.wait()?;
        if status.signal() == Some(9) {
            Ok(false)
        } else if status.success() {
            Ok(true)
        } else {
            Err(io::Error::other("guest failed before the oracle cut power"))
        }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

enum Checks<'a> {
    Published(Option<&'a [&'a str]>),
    Fixture(Option<&'a [&'a str]>),
}

fn observe(
    admission: &Alloc,
    serial: &mut UnixStream,
    markers: &[&str],
    end: End,
    start: Instant,
    timeout: Duration,
    checks: Checks<'_>,
) -> Result<Option<Fingerprint>, String> {
    observe_keys(
        admission, serial, markers, end, start, timeout, checks, false,
    )
    .map(|(key, _)| key)
}

// Only complete serial lines count. Retain at most one marker-sized prefix
// and discard the rest of an oversized line through its newline. A devbox's
// key records come in any order with the markers, and are awaited too.
fn observe_keys(
    admission: &Alloc,
    serial: &mut UnixStream,
    markers: &[&str],
    end: End,
    start: Instant,
    timeout: Duration,
    checks: Checks<'_>,
    devbox: bool,
) -> Result<(Option<Fingerprint>, devbox::Keys), String> {
    let mut records = Records {
        seeded: match checks {
            Checks::Published(metadata) | Checks::Fixture(metadata) => metadata,
        },
        ..Records::default()
    };
    let mut expected = markers.iter().copied();
    let mut next = expected.next();
    let mut chunk = [0; 4096];
    let mut overlap = 0;
    let mut line = [0; 256 + super::KERNEL_RECORD_MAX];
    let mut length = 0usize;
    while next.is_some() || end == End::Reboot || (devbox && !records.devbox.complete()) {
        let waiting = next.unwrap_or(if devbox && !records.devbox.complete() {
            "devbox keys"
        } else {
            "guest reset"
        });
        let remaining = timeout
            .checked_sub(start.elapsed())
            .filter(|t| !t.is_zero())
            .ok_or_else(|| error(admission, "guest timed out waiting for", waiting))?;
        serial
            .set_read_timeout(Some(remaining))
            .map_err(|e| error(admission, "serial timeout", e))?;
        let available = chunk.get_mut(overlap..).ok_or("invalid serial overlap")?;
        let count = match serial.read(available) {
            Ok(0) if next.is_none() && end == End::Reboot => break,
            Ok(0) => return Err(error(admission, "serial closed while waiting for", waiting)),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(error(admission, waiting, e)),
        };
        // A panic also resets this machine. Detect it even across reads or in an unfinished line.
        let total = overlap + count;
        let received = chunk.get(..total).ok_or("invalid serial read size")?;
        let panic_at = received
            .windows(super::KERNEL_PANIC.len())
            .position(|window| window == super::KERNEL_PANIC);
        for &byte in received
            .iter()
            .take(panic_at.unwrap_or(total))
            .skip(overlap)
        {
            if byte == b'\n' {
                if let Some(slot) = line.get_mut(length) {
                    *slot = b'\n';
                    let terminated = line.get(..=length).ok_or("invalid serial line")?;
                    if records.accept(admission, terminated, next)? {
                        next = expected.next();
                    }
                }
                length = 0;
            } else if let Some(slot) = line.get_mut(length) {
                *slot = byte;
                length += 1;
            } else {
                length = line.len() + 1;
            }
        }
        if panic_at.is_some() {
            return Err(error(
                admission,
                "guest kernel panicked while waiting for",
                next.unwrap_or(if devbox && !records.devbox.complete() {
                    "devbox keys"
                } else {
                    "guest reset"
                }),
            ));
        }
        overlap = total.min(super::KERNEL_PANIC.len() - 1);
        chunk.copy_within(total - overlap..total, 0);
    }
    if let Some(marker) = super::server::desktop_marker(&records.evidence) {
        return Err(error(admission, "server started a desktop service", marker));
    }
    if markers.last() == Some(&SERVER_HEALTH_STEADY_MARKER) {
        if let Some(missing) = records.expected_metadata().get(records.metadata) {
            return Err(error(
                admission,
                "server did not report metadata record",
                missing,
            ));
        }
        match checks {
            Checks::Published(_)
                if !(records.evidence.initramfs_freed && records.evidence.sshd) =>
            {
                return Err(message(
                    admission,
                    "published server did not free its initramfs and start sshd",
                ));
            }
            Checks::Fixture(_) => {
                if let Some(marker) = super::server::missing_runtime_marker(&records.evidence) {
                    return Err(error(admission, "healthy server did not report", marker));
                }
            }
            Checks::Published(_) => {}
        }
    }
    Ok((records.key, records.devbox))
}

#[derive(Default)]
struct Records<'a> {
    live_uuid: Option<[u8; 36]>,
    seeded: Option<&'a [&'a str]>,
    metadata: usize,
    key: Option<Fingerprint>,
    evidence: super::ConsoleEvidence,
    /// td-svc refused the boot's bundle table, for the rule the refused
    /// fixture breaks, and ran the base table alone.
    bundles_refused: bool,
    /// A devbox's reported host and push keys (td-forge/DEVBOXES.md,
    /// "Provisioning").
    devbox: devbox::Keys,
}

const DECISIONS: &[&str] = &[
    "TD-CLOUD-PEER-FAILED",
    protocol::ATTEMPT_CONSUMED_MARKER,
    protocol::ATTEMPTS_EXHAUSTED_MARKER,
    protocol::BOOKKEEPING_UNAVAILABLE_MARKER,
    protocol::CURRENT_REJECTED_MARKER,
    protocol::SELECTED_CURRENT_MARKER,
    protocol::SELECTED_PREVIOUS_MARKER,
    SERVER_HEALTH_REBOOT_MARKER,
    SERVER_HEALTH_STEADY_MARKER,
    SYSTEM_BOOT_SUCCESS_MARKER,
    SYSTEM_SHUTDOWN_MARKER,
    TD_FIRSTBOOT_NEW_MARKER,
    TD_FIRSTBOOT_STABLE_MARKER,
];

impl Records<'_> {
    fn expected_metadata(&self) -> &[&str] {
        self.seeded.unwrap_or(super::server::UNSEEDED)
    }

    fn accept(
        &mut self,
        admission: &Alloc,
        terminated: &[u8],
        expected: Option<&str>,
    ) -> Result<bool, String> {
        let record = terminated
            .strip_suffix(b"\n")
            .ok_or("unterminated boot record")?;
        let record = record.strip_suffix(b"\r").unwrap_or(record);
        if record.starts_with(b"forge-probe: ") && record.iter().all(|b| matches!(b, b' '..=b'~')) {
            if let Ok(line) = std::str::from_utf8(record) {
                eprintln!("{line}");
            }
        }
        super::latch_console_evidence_from(
            &mut self.evidence,
            terminated,
            SERVER_HEALTH_STEADY_MARKER.as_bytes(),
            true,
        );
        if let Some(rest) = terminated.strip_prefix(TD_FIRSTBOOT_HOST_KEY_PREFIX.as_bytes()) {
            if self.key.is_some() {
                return Err(message(admission, "duplicate host key"));
            }
            let key = super::sha256_fingerprint(rest)
                .filter(|s| {
                    record
                        .get(TD_FIRSTBOOT_HOST_KEY_PREFIX.len() + s.len()..)
                        .is_some_and(|tail| tail.is_empty() || super::is_kernel_record(tail))
                })
                .and_then(|s| s.as_bytes().try_into().ok())
                .ok_or_else(|| message(admission, "invalid host key fingerprint"))?;
            self.key = Some(key);
        }
        // A devbox's keys are evidence, awaited apart from the markers.
        if self.devbox.accept(admission, record)? {
            return Ok(false);
        }
        let text = std::str::from_utf8(record).unwrap_or_default();
        if record.starts_with(b"TD-METADATA-")
            || record.starts_with(b"TD-CLOUD-METADATA-")
            || (self
                .expected_metadata()
                .iter()
                .any(|s| s.starts_with("TD-HOSTNAME-READY "))
                && record.starts_with(b"TD-HOSTNAME-READY "))
        {
            if !self
                .expected_metadata()
                .get(self.metadata)
                .is_some_and(|marker| super::reports_marker(text, marker))
            {
                return Err(error(admission, "unexpected server metadata", text));
            }
            self.metadata += 1;
        }
        if text.starts_with(super::encrypted_boot::LIVE_DEPLOYMENT_PREFIX) {
            let fields = expected
                .and_then(|prefix| text.strip_prefix(prefix))
                .and_then(|tail| tail.trim_end().split_once(" ram-disk-kib "));
            let (uuid, size) = fields.ok_or("unexpected live deployment record")?;
            let digits = size.bytes().take_while(u8::is_ascii_digit).count();
            let (size, tail) = size.split_at(digits);
            if !(tail.is_empty() || super::is_kernel_record(tail.as_bytes()))
                || !size.parse::<u64>().is_ok_and(|kib| kib > 0)
                || !td_recipe::td_install_vm_protocol::is_v4_volume_uuid(uuid)
            {
                return Err(message(admission, "invalid live RAM volume record"));
            }
            self.live_uuid = Some(
                uuid.as_bytes()
                    .try_into()
                    .map_err(|_| message(admission, "invalid live UUID"))?,
            );
            println!("native-boot-server: {text}");
            return Ok(true);
        }
        if let Some(uuid) = &self.live_uuid {
            if let Some(volume) = text.strip_prefix("TD-BOOT-VOLUME ") {
                let uuid = std::str::from_utf8(uuid)
                    .map_err(|_| message(admission, "invalid live UUID"))?;
                if !volume
                    .strip_prefix(uuid)
                    .is_some_and(|path| super::reports_marker(path, " /dev/ram0"))
                {
                    return Err(message(admission, "unexpected live boot volume"));
                }
                println!("native-boot-server: {text}");
                return Ok(expected == Some(RAM_VOLUME));
            }
        }
        if expected == Some(protocol::BOOKKEEPING_UNAVAILABLE_MARKER)
            && text.starts_with(protocol::BOOKKEEPING_UNAVAILABLE_MARKER)
        {
            let diagnostic = text
                .strip_prefix(protocol::BOOKKEEPING_UNAVAILABLE_MARKER)
                .and_then(|tail| tail.strip_prefix(": "))
                .filter(|detail| !detail.trim().is_empty())
                .ok_or("missing bookkeeping diagnostic")?;
            println!(
                "native-boot-server: {}: {diagnostic}",
                protocol::BOOKKEEPING_UNAVAILABLE_MARKER
            );
            return Ok(true);
        }
        // td-svc's own refusal comes at its start, while units already
        // write to the console, so it is evidence, not an ordered marker;
        // services-prepare's, after healthwatch, is the ordered one.
        if let Some(refusal) = text
            .strip_prefix("td-svc: ")
            .and_then(|rest| rest.strip_prefix(TD_SVC_BUNDLES_REFUSED_MARKER))
        {
            if !(refusal.contains(REFUSED_BUNDLES_REASON)
                && refusal.contains("running the base table alone"))
            {
                return Err(error(admission, "unexpected bundle table refusal", text));
            }
            self.bundles_refused = true;
            println!("native-boot-server: {text}");
            return Ok(false);
        }
        if let Some(refusal) = text
            .strip_prefix("services-prepare: td-svc: ")
            .and_then(|rest| rest.strip_prefix(TD_SVC_BUNDLES_REFUSED_MARKER))
        {
            if expected != Some(TD_SVC_BUNDLES_REFUSED_MARKER)
                || !self.bundles_refused
                || !(refusal.contains(REFUSED_BUNDLES_REASON)
                    && refusal.contains("created nothing"))
            {
                return Err(error(
                    admission,
                    "unexpected bundle preparation refusal",
                    text,
                ));
            }
            println!("native-boot-server: {text}");
            return Ok(true);
        }
        if let Some(marker) =
            expected.filter(|s| *s != RAM_VOLUME && super::reports_marker(text, s))
        {
            println!("native-boot-server: {marker}");
            return Ok(true);
        }
        let verb = record
            .split(|b| matches!(b, b' ' | b':'))
            .next()
            .unwrap_or_default();
        if DECISIONS
            .iter()
            .any(|marker| marker.as_bytes() == verb || super::reports_marker(text, marker))
        {
            return Err(error(
                admission,
                "unexpected boot record",
                std::str::from_utf8(record).unwrap_or("non-UTF-8"),
            ));
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_direct_boot_has_acpi_once() {
        assert_eq!(platform_args(false), ["--acpi"]);
        assert!(platform_args(true).is_empty());
        // The devbox names it itself.
        assert_eq!(
            include_str!("native_server/devbox.rs")
                .matches("\"--acpi\"")
                .count(),
            1
        );
    }

    #[test]
    fn the_replay_refusal_is_td_nets() {
        let format = include_str!("../../../../../../net/src/release/format.rs");
        assert!(format.contains(&format!("return Err(\"{REPLAY}\".into());")));
    }

    #[test]
    fn read_only_fallback_requires_a_diagnostic_then_the_exact_previous_deployment(
    ) -> io::Result<()> {
        let diagnostic = "TD-BOOT-BOOKKEEPING-UNAVAILABLE: read-only file system";
        let previous = "TD-BOOT-SELECTED-PREVIOUS retained";
        for (console, valid) in [
            (format!("{diagnostic}\n{previous}\n"), true),
            (format!("{previous}\n{diagnostic}\n"), false),
            (
                format!("{}\n{previous}\n", protocol::BOOKKEEPING_UNAVAILABLE_MARKER),
                false,
            ),
            (
                format!("{diagnostic}\nTD-BOOT-SELECTED-PREVIOUS other\n"),
                false,
            ),
            (
                format!(
                    "{diagnostic}\nTD-BOOT-ATTEMPT-CONSUMED candidate remaining=2\n{previous}\n"
                ),
                false,
            ),
        ] {
            let (mut reader, mut writer) = UnixStream::pair()?;
            writer.write_all(console.as_bytes())?;
            drop(writer);
            let result = observe(
                &Alloc::UNLIMITED,
                &mut reader,
                &[protocol::BOOKKEEPING_UNAVAILABLE_MARKER, previous],
                End::Cut,
                Instant::now(),
                Duration::from_secs(1),
                Checks::Fixture(None),
            );
            assert_eq!(result.is_ok(), valid, "{console}: {result:?}");
        }
        Ok(())
    }

    #[test]
    fn live_handoff_requires_composed_deployment_and_matching_ram_volume() {
        let mut records = Records::default();
        let uuid = "05f9e92f-89d5-4a77-81c2-7ae9ddff71d2";
        let expected = "td-boot: live deployment abc volume ";
        let live = format!("{expected}{uuid} ram-disk-kib 1005122\r\n");
        assert!(records
            .accept(
                &Alloc::UNLIMITED,
                live.as_bytes(),
                Some("td-boot: live deployment other volume ")
            )
            .is_err());
        let malformed = live.replace("1005122", "1005122junk");
        assert!(records
            .accept(&Alloc::UNLIMITED, malformed.as_bytes(), Some(expected))
            .is_err());
        let interleaved = live.replace("1005122", "1005122Btrfs: mounted");
        assert!(records
            .accept(&Alloc::UNLIMITED, interleaved.as_bytes(), Some(expected))
            .unwrap());
        for wrong in [
            format!("{RAM_VOLUME} {uuid} /dev/sr0\n"),
            format!("{RAM_VOLUME} 15f9e92f-89d5-4a77-81c2-7ae9ddff71d2 /dev/ram0\n"),
        ] {
            assert!(records
                .accept(&Alloc::UNLIMITED, wrong.as_bytes(), Some(RAM_VOLUME))
                .is_err());
        }
        let bound = format!("{RAM_VOLUME} {uuid} /dev/ram0\n");
        assert!(records
            .accept(&Alloc::UNLIMITED, bound.as_bytes(), Some(RAM_VOLUME))
            .unwrap());
        assert!(!records
            .accept(&Alloc::UNLIMITED, bound.as_bytes(), Some("later"))
            .unwrap());
    }

    #[test]
    fn acknowledged_boot_must_skip_attempt_consumption_and_report_unseeded_metadata_in_order() {
        let mut records = Records::default();
        let selected = "TD-BOOT-SELECTED-CURRENT candidate";
        let consumed = "TD-BOOT-ATTEMPT-CONSUMED candidate remaining=2\n";
        assert!(records
            .accept(&Alloc::UNLIMITED, consumed.as_bytes(), Some(selected))
            .is_err());
        assert!(records
            .accept(&Alloc::UNLIMITED, b"TD-CLOUD-METADATA-NONE\n", None)
            .is_err());
        for marker in super::super::server::UNSEEDED {
            assert!(!records
                .accept(&Alloc::UNLIMITED, format!("{marker}\r\n").as_bytes(), None)
                .unwrap());
        }
        assert_eq!(records.metadata, super::super::server::UNSEEDED.len());
        assert!(records
            .accept(&Alloc::UNLIMITED, b"TD-METADATA-NONE\n", None)
            .is_err());
    }

    #[test]
    fn kernel_output_between_record_and_newline_preserves_the_guest_verdict() {
        let mut records = Records::default();
        let fingerprint = "SHA256:4lqaECIkRUNj0elPdI5ADeldChXHFOGuogerW1L1iAU";
        let key = format!("{TD_FIRSTBOOT_HOST_KEY_PREFIX}{fingerprint}btrfs: mounted\r\n");
        assert!(!records
            .accept(&Alloc::UNLIMITED, key.as_bytes(), None)
            .unwrap());
        assert_eq!(records.key.unwrap().as_slice(), fingerprint.as_bytes());
        let selected = "TD-BOOT-ATTEMPT-CONSUMED candidate remaining=2";
        assert!(records
            .accept(
                &Alloc::UNLIMITED,
                format!("{selected}btrfs: mounted\n").as_bytes(),
                Some(selected)
            )
            .unwrap());
        assert!(records
            .accept(
                &Alloc::UNLIMITED,
                format!("{selected}0\n").as_bytes(),
                Some(selected)
            )
            .is_err());
        assert!(records
            .accept(
                &Alloc::UNLIMITED,
                b"TD-BOOT-SUCCESS-OKbtrfs: mounted\n",
                None
            )
            .is_err());
        assert!(Records::default()
            .accept(
                &Alloc::UNLIMITED,
                format!("{TD_FIRSTBOOT_HOST_KEY_PREFIX}{fingerprint}x\n").as_bytes(),
                None
            )
            .is_err());
    }

    #[test]
    fn reboot_rejects_a_panic_in_an_oversize_or_unterminated_final_line() -> io::Result<()> {
        for ending in [&b""[..], &b"\n"[..]] {
            let (mut reader, mut writer) = UnixStream::pair()?;
            writer.write_all(b"done\n")?;
            writer.write_all(&[b'x'; 4086])?;
            writer.write_all(b"Kernel panic - not syncing")?;
            writer.write_all(ending)?;
            drop(writer);
            let result = observe(
                &Alloc::UNLIMITED,
                &mut reader,
                &["done"],
                End::Reboot,
                Instant::now(),
                Duration::from_secs(1),
                Checks::Fixture(None),
            );
            assert_eq!(
                result.unwrap_err(),
                "guest kernel panicked while waiting for: guest reset"
            );
        }
        Ok(())
    }

    #[test]
    fn peer_panic_identifies_the_first_unfinished_session_check() -> io::Result<()> {
        let (mut reader, mut writer) = UnixStream::pair()?;
        writer.write_all(b"TD-PEER-PTY-OK\nKernel panic - not syncing\nTD-PEER-REKEY-COPY-OK\n")?;
        drop(writer);
        let result = observe(
            &Alloc::UNLIMITED,
            &mut reader,
            &["TD-PEER-PTY-OK", "TD-PEER-REKEY-COPY-OK"],
            End::Reboot,
            Instant::now(),
            Duration::from_secs(1),
            Checks::Fixture(None),
        );
        assert_eq!(
            result.unwrap_err(),
            "guest kernel panicked while waiting for: TD-PEER-REKEY-COPY-OK"
        );
        Ok(())
    }

    #[test]
    fn retry_drains_through_reset_and_rejects_contradictory_health() -> io::Result<()> {
        for (after_shutdown, ok) in [("", true), (SYSTEM_BOOT_SUCCESS_MARKER, false)] {
            let (mut reader, mut writer) = UnixStream::pair()?;
            writeln!(
                writer,
                "{SERVER_HEALTH_REBOOT_MARKER}\n{SYSTEM_SHUTDOWN_MARKER}\n{after_shutdown}"
            )?;
            drop(writer);
            let result = observe(
                &Alloc::UNLIMITED,
                &mut reader,
                &[SERVER_HEALTH_REBOOT_MARKER, SYSTEM_SHUTDOWN_MARKER],
                End::Reboot,
                Instant::now(),
                Duration::from_secs(1),
                Checks::Fixture(None),
            );
            assert_eq!(result.is_ok(), ok);
        }
        let mut records = Records::default();
        assert!(records
            .accept(
                &Alloc::UNLIMITED,
                b"TD-BOOT-ATTEMPT-CONSUMED a remaining=2\n",
                Some("TD-BOOT-ATTEMPT-CONSUMED a remaining=1")
            )
            .is_err());
        assert!(records
            .accept(
                &Alloc::UNLIMITED,
                b"TD-FIRSTBOOT-HOSTKEY SHA256:bad\n",
                None
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn serial_requires_complete_ordered_lines_within_the_deadline() -> io::Result<()> {
        let (mut reader, mut writer) = UnixStream::pair()?;
        writer.write_all(b"second\nfirstish\n")?;
        writer.write_all(&[b'x'; 300])?;
        writer.write_all(b"first\nfir")?;
        writer.write_all(b"st\r\nsecond")?;
        drop(writer);
        assert!(observe(
            &Alloc::UNLIMITED,
            &mut reader,
            &["first", "second"],
            End::Cut,
            Instant::now(),
            Duration::from_secs(1),
            Checks::Fixture(None)
        )
        .is_err());
        let (mut reader, mut writer) = UnixStream::pair()?;
        writer.write_all(b"first\r\nsecond\n")?;
        assert!(observe(
            &Alloc::UNLIMITED,
            &mut reader,
            &["first", "second"],
            End::Cut,
            Instant::now(),
            Duration::from_secs(1),
            Checks::Fixture(None)
        )
        .is_ok());
        assert!(observe(
            &Alloc::UNLIMITED,
            &mut writer,
            &["absent"],
            End::Cut,
            Instant::now(),
            Duration::ZERO,
            Checks::Fixture(None)
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn a_devbox_boot_awaits_both_keys_past_its_last_marker() -> io::Result<()> {
        use td_recipe::shared::{
            SSHD_MARKER, TD_DEVBOX_HOST_KEY_PREFIX, TD_DEVBOX_PUSH_KEY_PREFIX,
        };
        let freed = super::super::INITRAMFS_FREED_MARKER;
        let blob = "AAAAC3NzaC1lZDI1NTE5AAAAIAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g";
        let run = |text: &str, keep_open: bool| -> io::Result<Result<devbox::Keys, String>> {
            let (mut reader, mut writer) = UnixStream::pair()?;
            writer.write_all(text.as_bytes())?;
            let open = keep_open.then_some(writer);
            let result = observe_keys(
                &Alloc::UNLIMITED,
                &mut reader,
                &["first", SERVER_HEALTH_STEADY_MARKER],
                End::Cut,
                Instant::now(),
                Duration::from_millis(300),
                Checks::Published(Some(&[])),
                true,
            );
            drop(open);
            Ok(result.map(|(_, keys)| keys))
        };
        // The keys may come before, among or after the markers.
        let late = format!(
            "{TD_DEVBOX_PUSH_KEY_PREFIX}ssh-ed25519 {blob}\nfirst\n{freed}\n{SSHD_MARKER}\n\
             {SERVER_HEALTH_STEADY_MARKER}\n{TD_DEVBOX_HOST_KEY_PREFIX}ssh-ed25519 {blob}\n"
        );
        let keys = run(&late, false)?;
        assert!(
            keys.as_ref().is_ok_and(|keys| keys.complete()),
            "{:?}",
            keys.err()
        );
        // A console that ends, or stays silent, before both is a failure.
        let short = format!("first\n{SERVER_HEALTH_STEADY_MARKER}\n");
        for keep_open in [false, true] {
            let error = run(&short, keep_open)?.err().unwrap_or_default();
            assert!(error.contains("devbox keys"), "{error}");
        }
        Ok(())
    }
}
