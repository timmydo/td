//! Post-landing hardware-accelerated system checks.

use crate::native_tests::{
    NATIVE_ADMIN, NATIVE_AUDIO, NATIVE_BESIDE_RAID, NATIVE_BOOTS, NATIVE_BOOT_ENCRYPTED,
    NATIVE_DEVBOX, NATIVE_DMABUF, NATIVE_FORGE, NATIVE_HOTPLUG, NATIVE_INSTALL,
    NATIVE_INSTALL_ENCRYPTED, NATIVE_INSTALL_SYSTEM, NATIVE_LIVE, NATIVE_LOGIN, NATIVE_MAIL,
    NATIVE_MEDIA, NATIVE_RAW_MEDIA, NATIVE_REMOTE, NATIVE_REVIEWER, NATIVE_ROLLBACK, NATIVE_SECRET,
    NATIVE_SECRET_SYSTEM, NATIVE_SERVER, NATIVE_SYSTEM, NATIVE_UEFI,
};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// The goal word `td-builder check` takes for this tier.
pub(crate) const GOAL: &str = "integration";

const VM_WORKSPACE: &str = "vm-workspace";
const VM_LIFECYCLE: &str = "vm-lifecycle";

/// One step: its name, command arguments, and what it proves.
struct Step {
    name: &'static str,
    argv: &'static [&'static str],
    proves: &'static str,
}

/// Fetch the inputs before the image boots so a missing input fails
/// fast and named rather than inside a boot; then the cheapest boot first.
const STEPS: &[Step] = &[
    Step {
        name: VM_WORKSPACE,
        argv: &[],
        proves: "the native disk manager preserves workspace bindings and Git enrollment and revokes access before deletion",
    },
    Step {
        name: VM_LIFECYCLE,
        argv: &[],
        proves: "td-vm protects two hardware guests and their private disks through supervisor loss and independent force-stop",
    },
    Step {
        name: NATIVE_SERVER,
        argv: &[],
        proves: "OVMF cold-boots the published server disk and optical live ISO on KVM and a peer logs in with each baked key and stock OpenSSH exercises the seeded published disk; the KVM server provisions a NoCloud seed, obtains an isolated DHCP lease and DNS answer, provisions Azure, EC2 and GCE against private metadata peers and verifies provisioned and metadata keys over guest-to-guest SSH, retains Btrfs state after power loss, keeps a healthy candidate across reboot and rolls a failed candidate back",
    },
    Step {
        name: NATIVE_FORGE,
        argv: &[],
        proves: "the persistent forge accepts private Git pushes, checks by builder priority, requires approval and retains both publication receipts across power loss",
    },
    Step {
        name: NATIVE_DEVBOX,
        argv: &[],
        proves: "the server image on a devbox volume boots directly with ACPI on td-vmm's public network, keeps a NoCloud seed's key, reports its host and push keys, admits the seed key over SSH through the inbound forward with the reported host key pinned, runs a foreign-shaped glibc program from the account's ~/.local/bin by path and by a login shell's PATH with the shell, tools and trust store the coding agents' installers need, powers off in order on td-vmm's power button, and on a boot without the seed reports the same keys, still admits the kept key and runs that program again",
    },
    Step {
        name: NATIVE_MAIL,
        argv: &[],
        proves: "the mail server's image formats a blank data disk for its store, makes an account over SSH and gives verified backups to a key that can do nothing else, keeps the store over an orderly reboot and a power cut, and without the disk or with a damaged one stays reachable over SSH while it takes no mail and makes no new store",
    },
    Step {
        name: NATIVE_UEFI,
        argv: &[],
        proves: "pinned firmware boots the EFI partition written by td-install twice and selects a separate bootable disk when the first EFI partition is empty",
    },
    Step {
        name: NATIVE_MEDIA,
        argv: &[],
        proves: "the same hybrid image reaches td userspace through optical and raw disk firmware boot on KVM",
    },
    Step {
        name: NATIVE_INSTALL,
        argv: &[],
        proves: "the optical and raw-disk installer boots write 512-byte-sector and 4Kn virtio and NVMe destinations and 512-byte AHCI destinations, NVMe and AHCI destinations also from USB storage, refuses duplicate volume identities and boots the same deployment twice across disk reordering on KVM; an interrupted publication refuses to boot until reinstallation, rejected installs preserve the entire destination, and the formatter refuses the mounted writable source until unmount",
    },
    Step {
        name: NATIVE_ROLLBACK,
        argv: &[],
        proves: "an approved deploy-rollback selects the previous system, and an approved set-hostname names the system, at the next boot",
    },
    Step {
        name: NATIVE_RAW_MEDIA,
        argv: &[],
        proves: "a USB stick is read whole and, after one approval, written with the same bytes read back; the system's disk, a volume in use, a stick exchanged under the prompt and a declined write are refused",
    },
    Step {
        name: NATIVE_BESIDE_RAID,
        argv: &[],
        proves: "an installation from a USB stick beside a two-disk Btrfs RAID1 leaves both of its disks unchanged; the installed system mounts it after one approval and again at the next start, and starts without one of the disks",
    },
    Step {
        name: NATIVE_ADMIN,
        argv: &[],
        proves: "the guest acquires signed releases through restricted SSH administration, refuses expired metadata and root rollback, resumes HTTP transfers, and rolls back failed boots",
    },
    Step {
        name: NATIVE_LIVE, argv: &[],
        proves: "the firmware-booted live wizard installs and reinstalls the system; four cold boots preserve the volume, account, timezone and home file",
    },
    Step {
        name: NATIVE_AUDIO,
        argv: &[],
        proves: "the player drains all frames across a midstream output change and each virtio PCM capture contains its part of the tone",
    },
    Step {
        name: NATIVE_HOTPLUG,
        argv: &[],
        proves: "the desktop discovers a hotplugged playback device, falls back on removal and restores its selected output and volume on return",
    },
    Step {
        name: "warm",
        argv: &["warm", "system-x86-64", "--flathub"],
        proves: "the system image's pinned inputs are present, and the host's feed holds the \
                 Flathub applications the guests fetch",
    },
    Step {
        name: NATIVE_INSTALL_SYSTEM,
        argv: &[],
        proves: "the installation service installs the full deployment from optical and raw media; signed applications run on the installed disk using a private KVM feed peer",
    },
    Step {
        name: NATIVE_INSTALL_ENCRYPTED,
        argv: &[],
        proves: "the installation service chooses storage by its own probes under td's TPM: unencrypted without a TPM, a display or a keyboard, and device-bound LUKS2 with the recovery key acknowledged when all are present, with no key on the disk or console and a power cut leaving the seeded table's ranges zero",
    },
    Step {
        name: NATIVE_BOOT_ENCRYPTED,
        argv: &[],
        proves: "the installed selector releases a device-bound volume under td's TPM: the default wizard and the first-boot transition, power cuts on each transition commit, the live medium capping release, constructed header states, and changed boot chains and a fresh TPM reaching recovery with the key typed, with neither key on any disk copy or console",
    },
    Step {
        name: NATIVE_SYSTEM,
        argv: &[],
        proves: "the system image boots to its services and session, installs Firefox \
                 through root's application-cache operation, and serves td-software's \
                 install and status requests from its control socket",
    },
    Step {
        name: NATIVE_DMABUF,
        argv: &[],
        proves: "in the dmabuf test boot the compositor names vgem's root-only render node, imports, fences, composites and releases vgem dmabufs, and refuses or bounds every hostile client while a well-behaved one keeps drawing",
    },
    Step {
        name: NATIVE_REVIEWER,
        argv: &[],
        proves: "on the desktop the reviewer's service, turned on by its person, gives a review in a td-sandbox of its own: the review's inner sandbox runs a foreign glibc program there, reads the branch, and its verdict reaches a stand-in forge over ssh",
    },
    Step {
        name: NATIVE_REMOTE,
        argv: &[],
        proves: "a primary SSH viewer launches and edits behind an enrolled console lock, and pauses for physical secure attention",
    },
    Step {
        name: NATIVE_LOGIN,
        argv: &[],
        proves: "the full TPM-free system enrolls, unlocks, relocks, refuses and recovers its login keys across every phase, survives a power cut after publication, and is locked in the same generation after td-vmm wakes it from suspend to RAM",
    },
    Step {
        name: NATIVE_SECRET,
        argv: &[],
        proves: "the credential authority, login-key worker, paired login desktop, FIDO token workers, compositor and portal, and TPM-bound secret store pass in fresh guests under td's TPM: sealing survives a cold boot and refuses a changed PCR or another TPM, and the login record survives a power cut at every write stage",
    },
    Step {
        name: NATIVE_SECRET_SYSTEM,
        argv: &[],
        proves: "the full test system measures its selector into td's TPM across kexec, enrolls and writes a credential through secure attention, recovers cold with only the second token, and keeps old or new credentials and asks fresh recovery consent after power cuts around a write",
    },
];

/// What `ready` prints when a branch leaves this tier to main.
pub(crate) fn deferred_note() -> String {
    let names: Vec<&str> = STEPS
        .iter()
        .filter(|s| s.name != "warm")
        .map(|s| s.name)
        .collect();
    format!(
        "deferred to main: the system-level KVM oracles ({}), which main \
         runs after a landing; `td-builder check {GOAL}` runs them by hand",
        names.join(", ")
    )
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Outcome {
    Pass,
    HostGap,
    Fail,
}

impl Outcome {
    fn of(code: Option<i32>) -> Self {
        match code {
            Some(0) => Outcome::Pass,
            Some(td_engine::exit::EXIT_UNPROVISIONED) => Outcome::HostGap,
            _ => Outcome::Fail,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::HostGap => "host-gap",
            Outcome::Fail => "fail",
        }
    }
}

/// Run each step and record the observed result. Later application boots need a successful warm.
pub(crate) fn run(root: &Path, eval: &str) -> i32 {
    println!(">> {GOAL}: {} step(s) on the host", STEPS.len());
    let mut results: Vec<(&str, Outcome, Duration)> = Vec::new();
    let admission = td_engine::allocation::Alloc::UNLIMITED;
    for step in STEPS {
        println!(
            "================ {GOAL} {}: {} ================",
            step.name, step.proves
        );
        let started = Instant::now();
        let outcome = run_step(&admission, root, eval, step);
        let took = started.elapsed();
        println!(
            "================ {GOAL} {}: {} ({:.1}s) ================",
            step.name,
            outcome.word().to_uppercase(),
            took.as_secs_f64()
        );
        record(root, eval, step.name, outcome, took);
        results.push((step.name, outcome, took));
        if step.name == "warm" && outcome != Outcome::Pass {
            println!(
                ">> {GOAL}: warm {}; the oracles would fail on its account, not run",
                outcome.word()
            );
            break;
        }
    }
    let (line, code) = verdict(&results);
    println!("{line}");
    if code == td_engine::exit::EXIT_UNPROVISIONED {
        println!(">> {GOAL}: UNPROVISIONED — a required integration prerequisite is unavailable");
        // A caller reads a host gap by the code and the sentinel together.
        eprintln!("{}", td_engine::exit::UNPROVISIONED_SENTINEL);
    }
    code
}

fn run_step(
    admission: &td_engine::allocation::Alloc,
    root: &Path,
    eval: &str,
    step: &Step,
) -> Outcome {
    let mut cmd = if NATIVE_BOOTS.contains(&step.name) {
        return Outcome::of(Some(crate::native_tests::run_boot(
            admission, root, eval, step.name,
        )));
    } else if step.name == VM_LIFECYCLE {
        return match crate::native_tests::kvm_tool(admission, root, step.name) {
            Ok((_scratch, binary)) => run_vm_cases(root, Some(&binary)),
            Err(code) => Outcome::of(Some(code)),
        };
    } else if step.name == VM_WORKSPACE {
        return run_vm_cases(root, None);
    } else {
        Command::new(eval)
    };
    cmd.args(step.argv);
    run_command(root, step.name, cmd)
}

fn run_vm_cases(root: &Path, vmm: Option<&Path>) -> Outcome {
    let cases: &[(&str, &str, &str)] = if vmm.is_some() {
        &[(
            "--test",
            "native_lifecycle",
            "vm_integration_supervisor_loss_and_independent_stop",
        )]
    } else {
        &[
            (
                "--test",
                "vm_workspace",
                "vm_integration_workspace_snapshots_survive_recreation",
            ),
            (
                "--test",
                "vm_registrar",
                "vm_integration_enrollment_retries_and_revokes_before_deletion",
            ),
        ]
    };
    // Each exact selector must produce its own nonzero libtest summary.
    for &(kind, target, case) in cases {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(root)
            .args([
                "test",
                "--frozen",
                "--manifest-path",
                "td-vm/Cargo.toml",
                kind,
                target,
                "--",
                "--exact",
                case,
                "--ignored",
            ])
            .stdout(std::process::Stdio::piped());
        if let Some(binary) = vmm {
            cmd.env(crate::test_root::ENV, "kvm")
                .env("TD_TEST_VMM", binary);
        } else {
            cmd.env(crate::test_root::ENV, "1")
                .env("TD_VM_GIT_TEST_INNER", "1");
        }
        crate::host_bin::arm_check_child(&mut cmd);
        if let Err(error) = crate::native_tests::run_cases(cmd) {
            eprintln!("{GOAL}: {case}: {error}");
            return Outcome::Fail;
        }
    }
    Outcome::Pass
}

fn run_command(root: &Path, name: &str, cmd: Command) -> Outcome {
    Outcome::of(Some(crate::native_tests::command_code(root, name, cmd)))
}

/// The summary line and exit code for `results`: the oracles counted, every
/// step timed; an oracle the run never reached counts as not run.
fn verdict(results: &[(&str, Outcome, Duration)]) -> (String, i32) {
    let oracles: Vec<&(&str, Outcome, Duration)> =
        results.iter().filter(|r| r.0 != "warm").collect();
    let count = |o: Outcome| oracles.iter().filter(|r| r.1 == o).count();
    let total = STEPS.iter().filter(|s| s.name != "warm").count();
    let timed: Vec<String> = results
        .iter()
        .map(|(n, o, t)| format!("{n} {} {:.1}s", o.word(), t.as_secs_f64()))
        .collect();
    let line = format!(
        ">> {GOAL}: of {total} oracle(s), {} passed, {} unprovisioned, \
         {} failed, {} not run: {}",
        count(Outcome::Pass),
        count(Outcome::HostGap),
        count(Outcome::Fail),
        total.saturating_sub(oracles.len()),
        timed.join(", ")
    );
    let failed = results.iter().any(|r| r.1 == Outcome::Fail);
    let code = if failed {
        1
    } else if results.iter().any(|r| r.1 == Outcome::HostGap) {
        td_engine::exit::EXIT_UNPROVISIONED
    } else if STEPS.iter().all(|step| {
        results
            .iter()
            .any(|r| r.0 == step.name && r.1 == Outcome::Pass)
    }) {
        0
    } else {
        1
    };
    (line, code)
}

/// Append the step to the check history through the evaluator, which owns
/// its format and place. Best-effort, like the history itself.
fn record(root: &Path, eval: &str, name: &str, outcome: Outcome, took: Duration) {
    let check = format!("{GOAL}:{name}");
    let secs = format!("{:.1}", took.as_secs_f64());
    let mut cmd = Command::new(eval);
    cmd.args(["check-history", "--record", &check, outcome.word(), &secs])
        .current_dir(root);
    crate::host_bin::arm_check_child(&mut cmd);
    let recorded = cmd.status();
    if !recorded.is_ok_and(|s| s.success()) {
        eprintln!("{GOAL}: {check} not recorded in the check history (non-fatal)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tier_requires_an_observed_pass_for_every_step() {
        let passed: Vec<_> = STEPS
            .iter()
            .map(|step| (step.name, Outcome::Pass, Duration::ZERO))
            .collect();
        assert_eq!(verdict(&passed).1, 0);
        for i in 0..passed.len() {
            let mut results = passed.clone();
            results[i].1 = Outcome::HostGap;
            assert_eq!(verdict(&results).1, td_engine::exit::EXIT_UNPROVISIONED);
            results[i].1 = Outcome::Fail;
            assert_eq!(verdict(&results).1, 1);
            results.remove(i);
            assert_eq!(verdict(&results).1, 1);
        }
        assert_eq!(Outcome::of(None), Outcome::Fail);
        assert_eq!(Outcome::of(Some(0)), Outcome::Pass);
        assert_eq!(
            Outcome::of(Some(td_engine::exit::EXIT_UNPROVISIONED)),
            Outcome::HostGap
        );
    }

    #[test]
    fn the_deferred_note_names_the_oracles_and_the_command() {
        let note = deferred_note();
        for name in [
            VM_LIFECYCLE,
            VM_WORKSPACE,
            NATIVE_SYSTEM,
            NATIVE_AUDIO,
            NATIVE_DMABUF,
            NATIVE_REVIEWER,
            NATIVE_HOTPLUG,
            NATIVE_ROLLBACK,
            NATIVE_RAW_MEDIA,
            NATIVE_BESIDE_RAID,
            NATIVE_ADMIN,
            NATIVE_REMOTE,
            NATIVE_LIVE,
            NATIVE_INSTALL_SYSTEM,
            NATIVE_INSTALL_ENCRYPTED,
            NATIVE_BOOT_ENCRYPTED,
            NATIVE_LOGIN,
            NATIVE_SECRET,
            NATIVE_SECRET_SYSTEM,
            NATIVE_DEVBOX,
            NATIVE_MAIL,
        ] {
            assert!(note.contains(name), "{note}");
        }
        assert!(note.contains("td-builder check integration"), "{note}");
        assert!(!note.contains("warm"), "{note}");
    }
}
