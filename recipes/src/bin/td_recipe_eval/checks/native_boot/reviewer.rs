//! `native-boot-reviewer`: the desktop gives a review in a td-sandbox of its
//! own (td-forge/DESIGN.md, "The reviewer as a service"). The review's inner
//! sandbox runs there, a second one inside td-jail's. The forge is a script
//! behind the guest's own sshd, and the agent's CLI a foreign-shaped glibc
//! `stat`, whose reply says how long a file of the branch is, so it was made
//! on the checkout, in the inner sandbox.
use super::*;
use native_server::devbox::foreign_program;

const REPORT: &str = "TD-REVIEWER";
/// Where [`TestProbes`] puts them in the guest.
const STAGED: &str = "/var/lib/td-test/reviewer";
const SEED: &str = "@var/lib/td-test/reviewer";
const FORGE: &str = include_str!("reviewer/forge.sh");
const GUEST: &str = include_str!("reviewer/guest.sh");

/// The files of the check: the host's td-builder, the CLI and the scripts,
/// each with the place in the volume's seed that it takes.
pub(crate) struct Staged {
    files: Vec<(PathBuf, String)>,
}

impl Staged {
    fn build(runner: &RecipeCheckRunner, dir: &Path) -> Result<Self, String> {
        let mut files = Vec::new();
        let mut place = |name: &str| {
            files.push((dir.join(name), format!("{SEED}-{name}")));
            dir.join(name)
        };
        // Statically linked, so it needs no shape.
        let builder = place("builder");
        fs::copy(runner.control_builder_path(), &builder)
            .and_then(|_| fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)))
            .map_err(|e| format!("copy td-builder: {e}"))?;
        let uutils = native_server::output(runner, "uutils")?;
        foreign_program(
            runner.admission,
            &uutils.join("bin/coreutils"),
            &place("cli"),
        )?;
        for (name, text) in [("forge", FORGE), ("guest", GUEST)] {
            let path = place(name);
            fs::write(&path, text)
                .and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o755)))
                .map_err(|e| format!("write {}: {e}", path.display()))?;
        }
        Ok(Self { files })
    }

    pub(super) fn each(&self) -> impl Iterator<Item = (&Path, &str, &'static str)> {
        self.files
            .iter()
            .map(|(from, to)| (from.as_path(), to.as_str(), "reviewer fixture"))
    }
}

fn step(name: &str, report: &str, wants: &'static str) -> serial_shell::ShellStep {
    let report = format!("{REPORT}-{report}");
    serial_shell::ShellStep {
        command: format!(
            "sh {STAGED}-guest {name} >/tmp/{name}.out 2>&1; \
             printf '\\n{report} %s %s\\n' $? \"$(tr '\\n' '|' </tmp/{name}.out)\""
        ),
        report,
        accepts: Box::new(move |payload| payload == wants),
        slot: None,
    }
}

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let scratch =
        release_delivery::fixture_temp::TempDir::new_in(runner.scratch_dir(), "native-reviewer")
            .map_err(|e| native_console::error(runner.admission, "create reviewer fixture", e))?;
    let staged = Staged::build(runner, scratch.path())?;
    let (bzimage, init_cpio, disk, _btrfs) = build_persistent_system_staging(
        runner,
        TestProbes {
            reviewer: Some(&staged),
            ..TestProbes::NONE
        },
    )?;
    let steps = [
        step("setup", "SETUP", "0"),
        step(
            "check",
            "CHECK",
            "0 configuration: ok|sandbox: ok|forge: ok|\
             Not tried: the command itself, which would use the model.|",
        ),
        step("once", "ONCE", "0 approve Saw 6 bytes of topic.txt.|"),
        step(
            "service",
            "SERVICE",
            "0 reviewer: not set up|\
             on: it runs now and after each start of this machine|\
             sandbox reviewer: on|reviewer: on, running|\
             on: it runs now and after each start of this machine|\
             off: it ends after the reviews it gives now|\
             sandbox reviewer: off|reviewer: off|\
             off: it ends after the reviews it gives now|",
        ),
    ];
    let result = native_live::Monitor::Native(vmm).boot(
        runner.admission,
        BootSource::Direct {
            kernel: &bzimage,
            initramfs: &init_cpio,
        },
        BootPlan {
            disk: Some(BootDisk::new(&disk, false)),
            mem: SYSTEM_GUEST_MEMORY_MIB,
            target_marker: GREETER_MARKER,
            kill_on_marker: true,
            extra_append: "",
            user_net: false,
            audio: false,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: Some(&steps),
        },
        boot_timeout(),
    )?;
    for line in result
        .console
        .lines()
        .filter(|line| line.starts_with(REPORT))
    {
        println!("   [native-boot-reviewer] guest: {}", line.trim());
    }
    println!(
        "PASS: a review ran in the review's sandbox inside a td-sandbox ({:.2}s)",
        result.elapsed.as_secs_f64()
    );
    Ok(())
}
