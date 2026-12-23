//! Post-landing PostgreSQL and hardware-accelerated system checks.

use crate::native_tests::{
    NATIVE_ADMIN, NATIVE_AUDIO, NATIVE_BOOTS, NATIVE_BOOT_ENCRYPTED, NATIVE_DEVBOX, NATIVE_DMABUF,
    NATIVE_FORGE, NATIVE_HOTPLUG, NATIVE_INSTALL, NATIVE_INSTALL_ENCRYPTED, NATIVE_INSTALL_SYSTEM,
    NATIVE_LIVE, NATIVE_LOGIN, NATIVE_MEDIA, NATIVE_REMOTE, NATIVE_ROLLBACK, NATIVE_SECRET,
    NATIVE_SECRET_SYSTEM, NATIVE_SERVER, NATIVE_SERVICES, NATIVE_SYSTEM, NATIVE_UEFI,
};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// The goal word `td-builder check` takes for this tier.
pub(crate) const GOAL: &str = "integration";

pub(crate) const POSTGRES: &str = "postgres-integration";
pub(crate) const POSTGRES_PACKAGE: &str = "postgresql-x86-64-test";
pub(crate) const PG2DB: &str = "pg2db-integration";
const VM_WORKSPACE: &str = "vm-workspace";
const VM_LIFECYCLE: &str = "vm-lifecycle";

/// One step: its name, command arguments, and what it proves.
struct Step {
    name: &'static str,
    argv: &'static [&'static str],
    proves: &'static str,
}

/// Run PostgreSQL independently of image warming, then fetch the inputs so a missing input fails
/// fast and named rather than inside a boot; then the cheapest boot first.
const STEPS: &[Step] = &[
    Step {
        name: POSTGRES,
        argv: &["gate-crates", "crypto-cargo", POSTGRES, "--manifest-path", "td-mta/Cargo.toml"],
        proves: "the client, mail service, deployment, the deployment's td-db rehearsal and restore drill work against disposable PostgreSQL 17 clusters",
    },
    Step {
        name: PG2DB,
        argv: &["gate-crates", PG2DB],
        proves: "td-mta-pg2db converts a td-mta store made by td-mta's migrations on PostgreSQL 17 to the same export bytes twice, td-db-server imports it, compare finds every value and counter the same and names a counter difference, and a corrupted body chunk stops the conversion",
    },
    Step {
        name: POSTGRES_PACKAGE,
        argv: &["check-run", POSTGRES_PACKAGE, "1"],
        proves: "the recipe-built PostgreSQL package starts a SCRAM cluster, uses pg_trgm and restores its dump",
    },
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
        proves: "OVMF cold-boots the published server disk and optical live ISO on KVM and a peer logs in with each baked key and stock OpenSSH exercises the seeded published disk; the KVM server provisions a NoCloud seed, obtains an isolated DHCP lease and DNS answer, provisions Azure and EC2 against private metadata peers and verifies provisioned and metadata keys over guest-to-guest SSH, retains Btrfs state after power loss, keeps a healthy candidate across reboot and rolls a failed candidate back",
    },
    Step {
        name: NATIVE_FORGE,
        argv: &[],
        proves: "the persistent forge accepts private Git pushes, checks by builder priority, requires approval and retains both publication receipts across power loss",
    },
    Step {
        name: NATIVE_SERVICES,
        argv: &[],
        proves: "a generic server refuses a bundle whose digest is not the named one, installs a fixture bundle over the admin SSH key, starts it at the boot that publishes its account and admits its SSH entry account with the bundle's program as forced shell, updates it, puts the working bundle back when a new one fails to start, rolls back, and removes it",
    },
    Step {
        name: NATIVE_DEVBOX,
        argv: &[],
        proves: "the server image on a devbox volume boots directly with ACPI on td-vmm's public network, keeps a NoCloud seed's key, reports its host and push keys, admits the seed key over SSH through the inbound forward with the reported host key pinned, runs a foreign-shaped glibc program from the account's ~/.local/bin by path and by a login shell's PATH with the shell, tools and trust store the coding agents' installers need, powers off in order on td-vmm's power button, and on a boot without the seed reports the same keys, still admits the kept key and runs that program again",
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
        "deferred to main: the PostgreSQL and system-level KVM oracles ({}), which main \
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
    let mut cmd = if step.name == POSTGRES || step.name == PG2DB {
        match std::env::current_exe() {
            Ok(builder) => Command::new(builder),
            Err(error) => {
                eprintln!("{GOAL}: cannot locate td-builder: {error}");
                return Outcome::Fail;
            }
        }
    } else if NATIVE_BOOTS.contains(&step.name) {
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
    if step.name == POSTGRES_PACKAGE {
        let mut warm = Command::new(eval);
        warm.args(["warm", POSTGRES_PACKAGE]);
        let warmed = run_command(root, POSTGRES_PACKAGE, warm);
        if warmed != Outcome::Pass {
            return warmed;
        }
        // This host stage records its own observed result, never a recipe memo.
        cmd.env("TD_CHECK_FULL", "1")
            .env_remove(td_engine::exit::CHECK_DEFER_ENV);
    }
    cmd.args(step.argv);
    run_command(root, step.name, cmd)
}

/// td-mta-pg2db's real-PostgreSQL case, with the provisioned Rust
/// toolchain and the PostgreSQL 17 the first `initdb` on PATH names, as
/// postgres-integration finds it.
pub(crate) fn pg2db(admission: &td_engine::allocation::Alloc, root: &Path) -> Result<(), String> {
    let text = |args: std::fmt::Arguments<'_>| {
        td_engine::allocation::format_in(admission, args).unwrap_or_default()
    };
    let penv = crate::stage0::ProvisionEnv::from_env(root);
    let rustpath = crate::stage0::provision_rust(&penv).map_err(|e| text(format_args!("{e}")))?;
    let ccpath = crate::stage0::provision_cc(&penv).map_err(|e| text(format_args!("{e}")))?;
    let find = |binary: &str| {
        crate::stage0::find_in_path(&rustpath, binary).ok_or_else(|| {
            text(format_args!(
                "{PG2DB} requires {binary} in the provisioned toolchain"
            ))
        })
    };
    let (cargo, rustc) = (find("cargo")?, find("rustc")?);
    let cc = crate::stage0::host_cc(&ccpath)
        .ok_or_else(|| text(format_args!("{PG2DB} requires a cc or gcc linker driver")))?;
    let host = crate::stage0::rustc_host_triple(&rustc)?;
    // A refused reservation is the run's error, not an empty PATH.
    let path = td_engine::allocation::format_in(
        admission,
        format_args!(
            "{rustpath}:{ccpath}:{}",
            std::env::var("PATH").unwrap_or_default()
        ),
    )
    .map_err(|_| String::new())?;
    crate::crypto_build::postgres_tools(
        &path,
        "pg2db-integration requires the PostgreSQL 17 server (initdb, postgres, pg_ctl)",
        &["postgres", "pg_ctl"],
        &[],
    )?;
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root)
        .args([
            "test",
            "--frozen",
            "--release",
            "--manifest-path",
            "td-mta-pg2db/Cargo.toml",
            "--target",
            &host,
            "--test",
            "postgres",
            "--",
            "--ignored",
            "--exact",
            "real_postgres_converts_imports_and_compares",
            "--nocapture",
        ])
        .env("PATH", &path)
        .env("RUSTC", &rustc)
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CARGO_ENCODED_RUSTFLAGS", "")
        .env(crate::stage0::target_linker_var(&host), &cc)
        .env(crate::test_root::ENV, "private")
        // The test reads td-mta's migrations and MAILBOXES from here,
        // relative to its crate; the crate's sources do not name td-mta's
        // directory.
        .env("TD_MTA_PG2DB_SOURCES", "../td-mta/src")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped());
    crate::host_bin::arm_check_child(&mut cmd);
    crate::native_tests::run_cases(cmd)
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
            POSTGRES,
            PG2DB,
            POSTGRES_PACKAGE,
            VM_LIFECYCLE,
            VM_WORKSPACE,
            NATIVE_SYSTEM,
            NATIVE_AUDIO,
            NATIVE_DMABUF,
            NATIVE_HOTPLUG,
            NATIVE_ROLLBACK,
            NATIVE_ADMIN,
            NATIVE_REMOTE,
            NATIVE_LIVE,
            NATIVE_INSTALL_SYSTEM,
            NATIVE_INSTALL_ENCRYPTED,
            NATIVE_BOOT_ENCRYPTED,
            NATIVE_LOGIN,
            NATIVE_SECRET,
            NATIVE_SECRET_SYSTEM,
            NATIVE_SERVICES,
            NATIVE_DEVBOX,
        ] {
            assert!(note.contains(name), "{note}");
        }
        assert!(note.contains("td-builder check integration"), "{note}");
        assert!(!note.contains("warm"), "{note}");
    }
}
