//! `native-boot-services`: a generic server installs, updates, rolls back
//! and removes a fixture service bundle over the admin SSH key
//! (INTEGRATION.md). The peer guest is the operator; everything it asserts
//! is a td-admin report or the service's own answer over SSH.
use super::super::server_image::{compose, Disk, Format, DEFAULT_DISK_GIB};
use super::{
    child, error, firmware, line, output, peer, root_owned_identity, End, ImageInputs, Machine,
    RecipeCheckRunner, Source, TempDir, KEXEC, SERVER_HEALTH_STEADY_MARKER,
    SYSTEM_BOOT_SUCCESS_MARKER, SYSTEM_ROOT_RO_MARKER, SYSTEM_STATE_WRITABLE_MARKER,
    TD_FIRSTBOOT_NEW_MARKER, TD_FIRSTBOOT_STABLE_MARKER,
};
use crate::checks::provisioned_account::ProvisionedAccount;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use td_engine::allocation::{self, Alloc};
use td_engine::service_bundle as bundle;

const SERVICE: &str = "probe";
const PROGRAM: &str = "service-probe";
/// What the fixture program answers to; it fails to start as `broken`.
const VARIANTS: [&str; 3] = ["one", "two", "broken"];

const MANIFEST: &str = "\
[service]
name=probe
interface=1
state-version=1
config=operator-keys
install-timeout=60

[account td-probe]
ssh=operator-keys

[runtime-dir td-probe]
owner=td-probe
mode=0700

[state data]
owner=td-probe
mode=0700

[unit probe-serve]
type=daemon
account=td-probe
exec=bin/service-probe serve
ready=bin/service-probe ready
ready-timeout=20
after=netup,td-firstboot
requires=td-firstboot
";

/// What both boots' scripts share. `reach` waits for td-admin, which no
/// boot marker does; `submit` asks again while the previous job's thread
/// still ends; `settle` waits for the newest job's outcome, which is its
/// report's first line: a failure quotes the report before it.
const COMMON: &str = r#"
admin() { client -i /root/admin td-admin@192.0.2.2 "$@"; }
probe() { client -i /root/service td-probe@192.0.2.2 "$@"; }
one=$(/bin/td-util cat /root/one.id)
two=$(/bin/td-util cat /root/two.id)
broken=$(/bin/td-util cat /root/broken.id)
nl='
'
reach() {
    n=0
    while :; do
        rc=0
        reply=$(admin service-status 2>&1) || rc=$?
        if [ "$rc" = 0 ]; then return 0; fi
        n=$((n+1))
        if [ "$n" -ge 60 ]; then echo "$reply"; return 1; fi
        /bin/td-util sleep 1
    done
}
submit() {
    input=$1
    shift
    n=0
    while :; do
        rc=0
        reply=$(admin "$@" 2>&1 < "$input") || rc=$?
        if [ "$rc" = 0 ]; then return 0; fi
        case "$reply" in *"another admin job is running"*) ;; *) echo "$reply"; return 1 ;; esac
        n=$((n+1))
        if [ "$n" -ge 30 ]; then echo "$reply"; return 1; fi
        /bin/td-util sleep 1
    done
}
settle() {
    n=0
    while :; do
        report=$(admin status)
        case "${report%%"$nl"*}" in
            "job "*": $1") return 0 ;;
            "job "*": failed") echo "$report"; return 1 ;;
        esac
        n=$((n+1))
        if [ "$n" -ge 180 ]; then echo "$report"; return 1; fi
        /bin/td-util sleep 1
    done
}
holds() {
    case "$2" in *"$1"*) ;; *) echo "missing $1 in: $2"; return 1 ;; esac
}
"#;

/// The install, on a server that knows no service account yet: it asks for
/// no reboot, and the host cuts the power once the job has settled.
const INSTALL: &str = r#"
reach
holds "No service is installed." "$(admin service-status)"
submit /root/service.pub service-config probe operator-keys
settle configured
rc=0
reply=$(admin service-install probe "$two" 2>&1 < /root/one.nar) || rc=$?
[ "$rc" != 0 ]
holds "refused: the bytes received are $one, not $two" "$reply"
holds "No service is installed." "$(admin service-status)"
echo TD-SERVICE-DIGEST-REFUSED
submit /root/one.nar service-install probe "$one" --no-reboot
settle installed
holds "at the next boot" "$report"
echo TD-SERVICE-INSTALLED
"#;

/// Every later operation, on the boot that published the account.
const OPERATE: &str = r#"
reach
n=0
while :; do
    report=$(admin service-status probe 2>&1) || true
    case "$report" in *"unit probe-serve ready"*) break ;; esac
    n=$((n+1))
    if [ "$n" -ge 60 ]; then echo "$report"; exit 1; fi
    /bin/td-util sleep 1
done
answer=$(probe hello)
[ "$answer" = "service-probe one: hello; served one" ]
echo TD-SERVICE-ENTRY-SHELL
submit /root/two.nar service-update probe "$two"
settle updated
holds "previous $one" "$report"
answer=$(probe hello)
[ "$answer" = "service-probe two: hello; served one two" ]
holds "service-probe: serving two" "$(admin service-logs probe probe-serve)"
echo TD-SERVICE-UPDATED
submit /root/broken.nar service-update probe "$broken"
settle failed
holds "restored $two" "$report"
holds "unit probe-serve ready" "$(admin service-status probe)"
answer=$(probe hello)
[ "$answer" = "service-probe two: hello; served one two two" ]
echo TD-SERVICE-RESTORED
submit /dev/null service-rollback probe
settle "rolled back"
answer=$(probe hello)
[ "$answer" = "service-probe one: hello; served one two two one" ]
echo TD-SERVICE-ROLLED-BACK
submit /dev/null service-remove probe
settle removed
case "$report" in *"td-svc did not reload"*) echo "$report"; exit 1 ;; esac
holds "No service is installed." "$(admin service-status)"
refused /root/service td-probe
echo TD-SERVICE-REMOVED
"#;

/// A bundle of the fixture program that calls itself `variant`, written to
/// `root/VARIANT.nar`; returns its digest.
fn pack(
    admission: &Alloc,
    root: &Path,
    program: &Path,
    output: &str,
    variant: &str,
) -> Result<String, String> {
    let failed = |e: std::io::Error| error(admission, "pack fixture bundle", e);
    let tree = child(admission, root, variant)?;
    let at = |path: &str| child(admission, &tree, path);
    for directory in [bundle::PROGRAMS, bundle::COMPANIONS, bundle::SHARE] {
        fs::create_dir_all(at(directory)?).map_err(failed)?;
    }
    let runtime = line(admission, format_args!("{}/{PROGRAM}", bundle::PROGRAMS))?;
    let companion = line(
        admission,
        format_args!(
            "{}/{PROGRAM}{}",
            bundle::COMPANIONS,
            bundle::COMPANION_SUFFIX
        ),
    )?;
    let marker = line(
        admission,
        format_args!("lib/debug/{}", bundle::ASSEMBLY_MARKER),
    )?;
    for (path, mode) in [(&runtime, 0o755), (&companion, 0o644), (&marker, 0o644)] {
        let to = at(path)?;
        fs::copy(child(admission, program, path)?, &to).map_err(failed)?;
        fs::set_permissions(&to, fs::Permissions::from_mode(mode)).map_err(failed)?;
    }
    let provenance = line(
        admission,
        format_args!(
            "{}",
            bundle::Provenance {
                service: SERVICE,
                recipe: "probe-bundle",
                version: "0.1",
                output,
                commit: "ffffffffffffffffffffffffffffffffffffffff",
                clean: true,
                claims: "",
            }
        ),
    )?;
    let named = line(admission, format_args!("{}/variant", bundle::SHARE))?;
    for (path, text) in [
        (bundle::MANIFEST, MANIFEST),
        (bundle::PROVENANCE, provenance.as_str()),
        (named.as_str(), variant),
    ] {
        fs::write(at(path)?, text).map_err(failed)?;
    }
    // What td-admin will hold it to, before any boot; the recipe's own step
    // split the pair.
    td_engine::bundle_tree::check(
        admission,
        &tree,
        td_engine::bundle_tree::Expect {
            service: SERVICE,
            state_schema: None,
        },
        td_engine::bundle_tree::Stage::Export,
        |_, _| Ok(()),
    )?;
    let name = line(admission, format_args!("{variant}.nar"))?;
    let nar = child(admission, root, &name)?;
    fs::File::create_new(&nar)
        .and_then(|mut file| td_engine::nar::write_nar_in(admission, &mut file, &tree))
        .map_err(failed)?;
    crate::sha256::sha256_file(&nar).map_err(failed)
}

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let admission = runner.admission;
    let inputs = ImageInputs::build(runner)?;
    let scratch = TempDir::new_in(runner.scratch_dir(), "services")
        .map_err(|e| error(admission, "create service fixture", e))?;
    let root = scratch.path();
    let (code, vars) = firmware(runner, root)?;
    let identity = root_owned_identity(runner)?;
    let program = output(runner, "service-fixture")?;
    let built = crate::sha256::sha256_file(&child(admission, &program, "bin/service-probe")?)
        .map_err(|e| error(admission, "hash fixture program", e))?;
    let mut digests: [String; 3] = Default::default();
    for (digest, variant) in digests.iter_mut().zip(VARIANTS) {
        *digest = pack(admission, root, &program, &built, variant)?;
    }

    let mut peer = peer::Peer::prepare(runner, root, "grace", None)?;
    let (admin, _) = peer.provision_admin(runner, root)?;
    let mut account =
        ProvisionedAccount::new(super::super::server::STEM, "grace", &peer.public_key)?;
    account.enroll_admin(&admin, false)?;
    peer.provision_services(
        runner,
        root,
        VARIANTS.iter().copied().zip(digests.iter()),
        &script(admission, INSTALL)?,
        &["TD-SERVICE-DIGEST-REFUSED", "TD-SERVICE-INSTALLED"],
    )?;
    let disk = child(admission, root, "server.img")?;
    let id = compose(
        admission,
        &inputs,
        &identity,
        &account,
        Disk::Published {
            bytes: DEFAULT_DISK_GIB << 30,
            format: Format::Raw,
        },
        root,
        &disk,
    )?
    .initial_id;
    let selected = line(
        admission,
        format_args!("{} {id}", super::protocol::SELECTED_CURRENT_MARKER),
    )?;
    let boot = |peer: &peer::Peer, identity: &str| {
        Machine {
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
            peer: Some(peer),
            devbox: None,
        }
        .boot(
            "",
            &[
                &selected,
                KEXEC,
                "TD-PRIMARY-PROFILE-READY grace",
                identity,
                SYSTEM_ROOT_RO_MARKER,
                SYSTEM_STATE_WRITABLE_MARKER,
                SYSTEM_BOOT_SUCCESS_MARKER,
                SERVER_HEALTH_STEADY_MARKER,
            ],
            End::Cut,
        )
    };
    let key = boot(&peer, TD_FIRSTBOOT_NEW_MARKER)?;
    peer.expect_services(
        admission,
        &script(admission, OPERATE)?,
        &[
            "TD-SERVICE-ENTRY-SHELL",
            "TD-SERVICE-UPDATED",
            "TD-SERVICE-RESTORED",
            "TD-SERVICE-ROLLED-BACK",
            "TD-SERVICE-REMOVED",
        ],
    )?;
    if boot(&peer, TD_FIRSTBOOT_STABLE_MARKER)? != key {
        return Err(super::message(admission, "host key changed across boots"));
    }
    Ok(())
}

fn script(admission: &Alloc, steps: &str) -> Result<String, String> {
    allocation::format_in(admission, format_args!("{COMMON}{steps}")).map_err(|_| String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A static PIE of one dynamic segment.
    #[allow(clippy::indexing_slicing)]
    fn static_pie() -> Vec<u8> {
        let mut elf = vec![0u8; 64 + 56];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[0x10] = 3;
        elf[0x12] = 62;
        elf[0x14] = 1;
        elf[0x20] = 64;
        elf[0x36] = 56;
        elf[0x38] = 1;
        elf[64] = 2;
        elf[64 + 8] = 120;
        elf[64 + 32] = 32;
        elf.extend_from_slice(&0x6fff_fffbu64.to_le_bytes());
        elf.extend_from_slice(&0x0800_0000u64.to_le_bytes());
        elf.extend_from_slice(&[0; 16]);
        elf
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_fixture_s_manifest_and_provenance_are_a_bundle_s() {
        let mut storage = bundle::Storage::new();
        let manifest = bundle::parse(MANIFEST.as_bytes(), &mut storage).unwrap();
        assert_eq!(manifest.service().name, SERVICE);
        let root = TempDir::new("service-fixture").unwrap();
        let program = root.path().join("output");
        for file in [
            "bin/service-probe",
            "lib/debug/bin/service-probe.debug",
            "lib/debug/.td-assembly-exception",
        ] {
            let file = program.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "x").unwrap();
        }
        // What td-admin would refuse is refused here, before any boot.
        let digest = "a".repeat(64);
        let error = pack(&Alloc::UNLIMITED, root.path(), &program, &digest, "one").unwrap_err();
        assert!(error.contains("bin/service-probe is not"), "{error}");
        fs::remove_dir_all(root.path().join("one")).unwrap();
        fs::write(program.join("bin/service-probe"), static_pie()).unwrap();
        let held: Vec<&str> = include_str!("../../../../../../../td-update/src/image-runtime.txt")
            .lines()
            .collect();
        manifest
            .admit(&bundle::Machine {
                interface: 1,
                image_accounts: &[],
                held_accounts: &[],
                held_units: &[],
                held_ports: &[],
                held_runtime_dirs: &held,
            })
            .unwrap();
        let ids =
            VARIANTS.map(|v| pack(&Alloc::UNLIMITED, root.path(), &program, &digest, v).unwrap());
        assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
        let written = fs::read(root.path().join("two/provenance")).unwrap();
        assert_eq!(bundle::parse_provenance(&written).unwrap().service, SERVICE);
        // The program the manifest names is the one packed, and the fixture
        // reads the directories the manifest declares.
        let source = include_str!("../../../../../fixtures/service_probe.rs");
        for held in ["/run/td-probe/", "/var/opt/probe/state/data/", "\"broken\""] {
            assert!(source.contains(held), "{held}");
        }
    }

    #[test]
    fn the_peer_s_scripts_wait_for_what_td_admin_says() {
        let services = include_str!("../../../../../../../td-update/src/services.rs");
        for text in [
            "another admin job is running",
            "No service is installed.",
            "at the next boot",
            "\"configured\"",
            "\"installed\"",
            "\"updated\"",
            "\"rolled back\"",
            "\"removed\"",
            "restored {old}",
            "refused: the bytes received are {digest}, not {expected}",
            "  unit {unit} {state}\\n",
            "td-svc did not reload",
            "\"previous {}\\n",
        ] {
            assert!(services.contains(text), "{text}");
        }
    }
}
