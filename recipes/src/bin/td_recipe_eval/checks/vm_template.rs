//! Build and verify one private raw desktop template for the host manager.
use crate::check_runner::RecipeCheckRunner;
use crate::checks::native_boot::{
    build_btrfs_tools, create_release_volume, fixture_path, provision_selector, verify_deployment,
    verify_selector, RunVolume, TempDir,
};
use crate::checks::{release_source::ReleaseSource, run as interactive};
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use td_engine::allocation;

#[path = "../../../../../td-fs/src/sparse.rs"]
pub(super) mod sparse;
#[path = "../../../../../td-vm/src/template.rs"]
pub(crate) mod template;
use template::{IMAGE, INITRD, KERNEL, MANIFEST};

#[derive(Debug)]
pub(crate) struct Options {
    pub(crate) name: String,
    pub(crate) source_upstream: super::release_source::upstream::Upstream,
}

fn home(runner: &RecipeCheckRunner, name: &str) -> Result<PathBuf, String> {
    let home = match std::env::var_os("TD_VM_HOME") {
        Some(dir) if dir.is_empty() => return Err("TD_VM_HOME is empty".into()),
        Some(dir) => PathBuf::from(dir),
        None => fixture_path(
            runner.admission,
            Path::new(&std::env::var_os("HOME").ok_or("HOME unset")?),
            ".local/share/td-vm",
        )?,
    };
    if home
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return Err("use a VM home without parent components".into());
    }
    check_outside_ladder(&home, runner.ladder_work_dir())?;
    let templates = fixture_path(runner.admission, &home, "templates")?;
    check_outside_ladder(&templates, runner.ladder_work_dir())?;
    let dest = fixture_path(runner.admission, &templates, name)?;
    match fs::symlink_metadata(dest) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(home),
        Err(e) => Err(interactive::diagnostic(
            runner.admission,
            "inspect VM template destination",
            e,
        )),
        Ok(_) => Err("template already exists. Choose a new name".into()),
    }
}

fn checksums(runner: &RecipeCheckRunner, dir: &Path) -> Result<(), String> {
    let path = |name| fixture_path(runner.admission, dir, name);
    let boot = |name| {
        crate::sha256::sha256_file(&path(name)?)
            .map_err(|e| interactive::diagnostic(runner.admission, "hash VM boot file", e))
    };
    let disk = fs::File::open(path(IMAGE)?)
        .and_then(template::disk_digest)
        .map_err(|e| interactive::diagnostic(runner.admission, "fingerprint VM disk", e))?;
    let manifest = allocation::format_in(
        runner.admission,
        format_args!(
            "{}  {KERNEL}\n{}  {INITRD}\n{}  {IMAGE}\n",
            boot(KERNEL)?,
            boot(INITRD)?,
            crate::sha256::to_base16(&disk)
        ),
    )
    .map_err(|_| String::new())?;
    fs::write(path(MANIFEST)?, manifest)
        .map_err(|e| interactive::diagnostic(runner.admission, "write VM manifest", e))
}

pub(crate) fn prepare(runner: &RecipeCheckRunner, name: &str) -> Result<TempDir, String> {
    let destination = home(runner, name)?;
    // Use this checkout's manager even when another build shares the host.
    let build = interactive::private_dir(
        runner,
        &interactive::target_dir(runner)?,
        "td-template-manager",
    )?;
    let status = Command::new("cargo")
        .current_dir(runner.repo_root())
        .env_remove("CARGO_BUILD_TARGET")
        .args([
            "build",
            "--frozen",
            "--release",
            "--manifest-path",
            "td-vm/Cargo.toml",
            "--bin",
            "td-vm",
            "--target-dir",
        ])
        .arg(build.path())
        .status()
        .map_err(|e| interactive::diagnostic(runner.admission, "build td-vm", e))?;
    if !status.success() {
        return Err("could not build the VM manager".into());
    }
    // Let the manager enforce its own path, permission and socket constraints
    // before building the system or scanning the disk.
    let manager = fixture_path(runner.admission, build.path(), "release/td-vm")?;
    let status = Command::new(manager)
        .env("TD_VM_HOME", destination)
        .arg("_prepare-home")
        .status()
        .map_err(|e| interactive::diagnostic(runner.admission, "prepare VM state", e))?;
    if !status.success() {
        return Err("cannot prepare VM state".into());
    }
    home(runner, name)?;
    Ok(build)
}

pub(crate) fn run(
    build: TempDir,
    runner: &RecipeCheckRunner,
    lock: fs::File,
    options: &Options,
    source: &ReleaseSource,
) -> Result<(), String> {
    const SYSTEM: &str = "system-x86-64";
    let trees = runner.build_and_stage(SYSTEM, &[SYSTEM])?;
    let system = trees.first().ok_or("missing system deployment")?;
    let path = |dir: &Path, name: &str| fixture_path(runner.admission, dir, name);
    let deployment = path(system, "deployment")?;
    let (kernel, _, _) = verify_deployment(&deployment)?;
    let selector = verify_selector(&path(system, "boot")?)?;
    let (mkfs, btrfs) = build_btrfs_tools(runner)?;
    let scratch = interactive::private_dir(runner, &std::env::temp_dir(), "td-template")?;
    let dir = scratch.path();
    let checkout = path(dir, "release-source")?;
    source.stage_with_upstream(
        runner.repo_root(),
        &checkout,
        Some(&options.source_upstream),
    )?;
    println!("Preparing desktop with source commit {}", source.revision());
    fs::copy(kernel, path(dir, KERNEL)?)
        .map_err(|e| interactive::diagnostic(runner.admission, "stage template kernel", e))?;
    let identity = RunVolume::generate()?;
    let initrd = provision_selector(runner.admission, &selector, dir, &identity)?;
    fs::rename(initrd, path(dir, INITRD)?)
        .map_err(|e| interactive::diagnostic(runner.admission, "stage template selector", e))?;
    create_release_volume(
        &deployment,
        &mkfs,
        &btrfs,
        &path(dir, IMAGE)?,
        &identity,
        &checkout,
    )?;
    drop(lock);
    println!("Verifying sparse disk and boot files...");
    checksums(runner, dir)?;
    source.verify_checkout(runner.repo_root())?;
    let status = Command::new(path(build.path(), "release/td-vm")?)
        .env("TD_VM_HOME", home(runner, &options.name)?)
        .args(["import", &options.name])
        .arg(dir)
        .status()
        .map_err(|e| interactive::diagnostic(runner.admission, "start td-vm import", e))?;
    if !status.success() {
        return Err("td-vm import failed".into());
    }
    Ok(())
}

pub(crate) fn check_outside_ladder(out: &Path, ladder_work_dir: &Path) -> Result<(), String> {
    // A later clear-store may wipe the whole ladder.
    let candidate = canonical_parent(out)?;
    let ladder = match ladder_work_dir.canonicalize() {
        Ok(ladder) => Some(ladder),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "resolve the ladder work dir {}: {error}",
                ladder_work_dir.display()
            ))
        }
    };
    if let Some(ladder) = ladder {
        if candidate == ladder || candidate.starts_with(&ladder) {
            return Err(format!(
                "{} is inside the ladder work tree ({}); a `clear-store` would delete it. \
                 Choose a destination outside it.",
                out.display(),
                ladder.display()
            ));
        }
    }

    Ok(())
}

/// Scan the private staged file, leaving all-zero chunks unallocated. This
/// still reads its full logical length; it bounds writes, not read time.
pub(super) fn copy_sparse_new(from: &Path, to: &Path) -> std::io::Result<()> {
    let source = fs::File::open(from)?;
    let permissions = source.metadata()?.permissions();
    let destination = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    sparse::copy(source, &destination, &mut [0; 64 * 1024], None)?;
    destination.set_permissions(permissions)
}

fn canonical_parent(path: &Path) -> Result<PathBuf, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("current dir: {e}"))?
            .join(path)
    };
    let mut at = absolute.as_path();
    loop {
        if let Ok(resolved) = at.canonicalize() {
            return Ok(resolved);
        }
        at = at
            .parent()
            .ok_or_else(|| format!("no existing ancestor of {}", path.display()))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(tag: &str) -> crate::test_temp::TempDir {
        crate::test_temp::TempDir::new(tag).unwrap()
    }
    #[test]
    fn sparse_publication_preserves_bytes_length_and_executable_mode() {
        use std::os::unix::fs::MetadataExt;

        let base = scratch("sparse-copy");
        let from = base.join("staged");
        let to = base.join("published");
        let mut bytes = vec![0u8; 4 * 1024 * 1024 + 173];
        bytes[1024 * 1024 + 17..1024 * 1024 + 20].copy_from_slice(b"td!");
        bytes[2 * 1024 * 1024 - 100..2 * 1024 * 1024 + 100].fill(0x8f);
        fs::write(&from, &bytes).unwrap();
        fs::set_permissions(&from, fs::Permissions::from_mode(0o751)).unwrap();

        copy_sparse_new(&from, &to).unwrap();
        fs::File::open(&to).unwrap().sync_all().unwrap();
        let metadata = fs::metadata(&to).unwrap();
        assert_eq!(metadata.len(), bytes.len() as u64);
        assert_eq!(fs::read(&to).unwrap(), bytes);
        assert_eq!(metadata.permissions().mode() & 0o777, 0o751);
        assert!(metadata.blocks() * 512 < 512 * 1024);
    }

    #[test]
    fn sparse_publication_preserves_empty_and_all_hole_files() {
        use std::os::unix::fs::MetadataExt;

        let base = scratch("sparse-empty");
        for length in [0, 1024 * 1024 + 7] {
            let from = base.join(format!("staged-{length}"));
            let to = base.join(format!("published-{length}"));
            fs::File::create(&from).unwrap().set_len(length).unwrap();
            copy_sparse_new(&from, &to).unwrap();
            let metadata = fs::metadata(&to).unwrap();
            assert_eq!(metadata.len(), length);
            assert!(metadata.blocks() * 512 < 128 * 1024);
            assert!(fs::read(&to).unwrap().iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn sparse_publication_refuses_existing_files_and_symlinks() {
        let base = scratch("sparse-existing");
        let from = base.join("staged");
        let existing = base.join("existing");
        let link = base.join("link");
        fs::write(&from, b"new image").unwrap();
        fs::write(&existing, b"keep this").unwrap();
        std::os::unix::fs::symlink(&existing, &link).unwrap();
        for to in [&existing, &link] {
            let error = copy_sparse_new(&from, to).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&existing).unwrap(), b"keep this");
        }
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read(&from).unwrap(), b"new image");
    }
    #[test]
    fn a_nested_destination_is_rejected() {
        let root = scratch("vm-template");
        let inside = root.join("missing");
        assert!(check_outside_ladder(&inside, root.path()).is_err());
        assert!(!inside.exists());
    }
    #[test]
    fn the_nearest_existing_ancestor_is_what_gets_compared() {
        let existing = std::env::temp_dir();
        let missing = existing.join("td-template-does-not-exist/nor/does/this");
        let resolved = canonical_parent(&missing).unwrap();
        assert_eq!(
            resolved,
            existing.canonicalize().unwrap(),
            "a missing --out must still resolve to something the ladder check can compare"
        );
    }

    #[test]
    fn a_relative_out_still_resolves_so_the_guard_runs() {
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        for relative in [
            "td-template-nonexistent",
            "td-template-nonexistent/deeper/still",
        ] {
            let resolved =
                canonical_parent(Path::new(relative)).unwrap_or_else(|e| panic!("{relative}: {e}"));
            assert!(
                resolved.starts_with(&here) || resolved == here,
                "{relative} resolved to {}, outside {}",
                resolved.display(),
                here.display()
            );
        }
    }

    /// An absolute path whose every component is missing must walk to `/`
    /// rather than erroring: the guard has to have something to compare.
    #[test]
    fn an_entirely_missing_absolute_path_walks_to_the_root() {
        let resolved = canonical_parent(Path::new("/td-template-nonexistent/a/b/c")).unwrap();
        assert_eq!(resolved, Path::new("/"));
    }
}
