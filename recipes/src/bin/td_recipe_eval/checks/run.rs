//! Host-side interactive deployment and checkout-built monitor tools.
use crate::check_runner::RecipeCheckRunner;
use crate::checks::native_boot::{
    build_btrfs_tools, create_persistent_volume, fixture_path, provision_selector,
    verify_deployment, verify_selector, RunVolume, TempDir, VolumePurpose, SYSTEM_GUEST_MEMORY_MIB,
};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use td_engine::allocation::{self, Alloc};

const SYSTEM: &str = "system-x86-64";
const KERNEL: &str = "linux-x86-64";

pub(crate) fn target_dir(runner: &RecipeCheckRunner) -> Result<PathBuf, String> {
    let path = fixture_path(runner.admission, runner.repo_root(), "target")?;
    std::fs::create_dir_all(&path)
        .map_err(|e| diagnostic(runner.admission, "create target directory", e))?;
    Ok(path)
}

// A concurrent clear-store may wipe the ladder once staging ends.
pub(crate) fn private_dir(
    runner: &RecipeCheckRunner,
    base: &Path,
    tag: &str,
) -> Result<TempDir, String> {
    let admission = runner.admission;
    let canonical = |p: &Path| {
        p.canonicalize()
            .map_err(|e| diagnostic(admission, "resolve staging directory", e))
    };
    if canonical(base)?.starts_with(canonical(runner.ladder_work_dir())?) {
        return Err(allocation::string_in(
            admission,
            "set TMPDIR outside the ladder so clear-store cannot delete boot images",
        )
        .unwrap_or_default());
    }
    TempDir::new_in(base, tag).map_err(|e| diagnostic(admission, "create session directory", e))
}

pub(crate) struct Tools {
    _build: TempDir,
    viewer: PathBuf,
    monitor: PathBuf,
}

impl Tools {
    pub(crate) fn build(runner: &RecipeCheckRunner) -> Result<Self, String> {
        let admission = runner.admission;
        let target = target_dir(runner)?;
        // Neither a stale binary nor another checkout's CARGO_TARGET_DIR
        // may supply one of the two programs.
        let build = private_dir(runner, &target, "td-interactive")?;
        let compile = |manifest, binary| {
            let status = Command::new("cargo")
                .current_dir(runner.repo_root())
                .env_remove("CARGO_BUILD_TARGET")
                .args([
                    "build",
                    "--release",
                    "--frozen",
                    "--manifest-path",
                    manifest,
                    "--target-dir",
                ])
                .arg(build.path())
                .stdin(Stdio::null())
                .status()
                .map_err(|e| diagnostic(admission, manifest, e))?;
            let path = fixture_path(admission, build.path(), binary)?;
            if !status.success() || !path.is_file() {
                return Err(diagnostic(
                    admission,
                    manifest,
                    "missing host tool or failed build",
                ));
            }
            Ok(path)
        };
        let monitor = compile("td-vmm/Cargo.toml", "release/td-vmm")?;
        let viewer = compile("td-vmm-viewer/Cargo.toml", "release/td-vmm-viewer")?;
        Ok(Self {
            _build: build,
            viewer,
            monitor,
        })
    }

    pub(crate) fn launch(&self, mode: &str) -> Command {
        let mut command = Command::new(&self.viewer);
        command.args(["--launch", mode]).arg(&self.monitor);
        command
    }
}

pub(super) fn diagnostic(
    admission: &Alloc,
    operation: &str,
    cause: impl std::fmt::Display,
) -> String {
    allocation::format_in(admission, format_args!("{operation}: {cause}")).unwrap_or_default()
}

pub(crate) fn run(runner: &RecipeCheckRunner, lock: File) -> Result<(), String> {
    let admission = runner.admission;
    // Build the distro image; its closure includes the kernel, so a single build
    // plan yields the complete deployment bundle.
    // Announce the build up front — an otherwise-silent wait — and the runner streams
    // the builder's per-recipe stderr live from here on (each `td-builder: build-plan
    // step ...` line is one recipe landing).
    println!(
        "   [run] building the td distro ({SYSTEM}); its closure pulls in the {KERNEL} kernel.\n         \
         An unchanged tree is reused whole (a `[reuse]` line below) and returns at once; otherwise\n         \
         only changed recipes rebuild, so a warm tree finishes in minutes. The first build (or the\n         \
         first after a `td-recipe-eval clear-store`) builds every recipe cold and\n         \
         can take many minutes. Per-recipe progress streams below.\n"
    );
    // Build (or reuse whole) the distro and stage its single deployment output
    // into tdstore; a warm memo hit skips the build entirely.
    let trees = runner.build_and_stage(SYSTEM, &[SYSTEM])?;
    let system_tree = trees
        .first()
        .ok_or_else(|| format!("distro build did not stage the {SYSTEM} output"))?;
    let deployment = fixture_path(admission, system_tree, "deployment")?;
    // Verify every selected payload before copying the direct-boot artifacts.
    let (bzimage, _, _) = verify_deployment(&deployment)?;
    let selector = verify_selector(&fixture_path(admission, system_tree, "boot")?)?;
    let (mkfs, btrfs) = build_btrfs_tools(runner)?;

    let images = private_dir(runner, &std::env::temp_dir(), "td-run")?;
    let boot_bzimage = fixture_path(admission, images.path(), "bzImage")?;
    std::fs::copy(&bzimage, &boot_bzimage).map_err(|e| diagnostic(admission, "stage kernel", e))?;
    let identity = RunVolume::generate()?;
    let boot_init = provision_selector(admission, &selector, images.path(), &identity)?;
    let boot_disk = fixture_path(admission, images.path(), "system.btrfs")?;
    create_persistent_volume(
        &deployment,
        &mkfs,
        &btrfs,
        &boot_disk,
        &identity,
        VolumePurpose::Fixture,
    )?;

    // The unbounded session reads only private copies outside the ladder.
    drop(lock);
    let tools = Tools::build(runner)?;
    println!(
        "   [run] Booting the verified deployment on td-vmm with a disposable Btrfs volume.\n\
         The guest can reach the host at 10.0.2.2 and the host's network through NAT.\n\
         Use the serial console here or the Wayland window when available.\n\
         Type exit or Ctrl-D at the serial shell to shut down. Ctrl-A X forces a quit."
    );
    let mut command = tools.launch("serial");
    direct(&mut command, &boot_bzimage, &boot_init, &boot_disk);
    let status = command
        .status()
        .map_err(|e| diagnostic(admission, "start td-vmm session", e))?;
    if !status.success() {
        return Err(diagnostic(admission, "td-vmm session failed", status));
    }
    Ok(())
}

fn direct(command: &mut Command, kernel: &Path, init: &Path, disk: &Path) {
    command
        .arg(kernel)
        .arg(init)
        .arg("console=ttyS0 rdinit=/init")
        .args([
            "--acpi",
            "--memory-mib",
            SYSTEM_GUEST_MEMORY_MIB,
            "--net",
            "user",
            "--sound",
            "silent",
            "--disk-rw",
        ])
        .arg(disk);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_boot_has_an_interactive_selector_and_a_writable_disk() {
        let mut cmd = Command::new("td-vmm");
        direct(
            &mut cmd,
            Path::new("bzImage"),
            Path::new("selector"),
            Path::new("a,b.raw"),
        );
        assert!(cmd.get_args().eq([
            "bzImage",
            "selector",
            "console=ttyS0 rdinit=/init",
            "--acpi",
            "--memory-mib",
            "2048",
            "--net",
            "user",
            "--sound",
            "silent",
            "--disk-rw",
            "a,b.raw"
        ]));
    }
}
