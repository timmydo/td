//! Build td-vm's template source: the boot payloads and a qcow2 persistent
//! volume for `td-vm import`.
//!
//! `td-recipe-eval run` builds the distro and boots it at once. td-vm's
//! graphical backend instead imports a directory of prebuilt files once and
//! creates private overlays over that immutable template
//! (td-vm/DESIGN.md, "Templates and isolated persistent state"). This writes
//! that directory: the kernel, the selector initramfs naming the volume, the
//! Btrfs volume holding the deployment as an uncompressed qcow2, and
//! `SHA256SUMS`, which td-vm's import verifies.
//!
//! qcow2 rather than raw: the raw volume's logical size is
//! `PUBLISHED_VOLUME_BYTES` (256 GiB, nearly all holes), and both this
//! command's `SHA256SUMS` and td-vm's import hash a file's whole logical
//! length, while td-vm's import copy keeps holes only where the filesystem
//! clones. A qcow2 stores only allocated clusters. td-vm's import already
//! needs `qemu-img`, so requiring it here adds no host tool to that flow;
//! no compression, so no qemu-img version floor beyond qcow2 itself.
//!
//! Same build and verification as `checks/run.rs`; the difference is that the
//! images are written somewhere durable instead of booted. Nothing boots
//! here, and nothing here is a redistributable: no recipe names this
//! directory, no build fetches it, and it stays a host-local input to td-vm
//! until td-vm's graphical backend runs on td-vmm.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use std::process::Command;

use crate::check_runner::RecipeCheckRunner;
use crate::checks::qemu_boot::{
    build_btrfs_tools, create_release_volume, find_host_tool, provision_selector,
    verify_deployment, verify_selector, RunVolume,
};
use crate::checks::release_source::ReleaseSource;

/// The distro image recipe the template carries; its closure pulls in the
/// kernel.
const SYSTEM: &str = "system-x86-64";

/// Where the directory goes when the operator does not say. Repo-relative and
/// gitignored: it is host-local build output, like a `target/` tree.
pub(crate) const DEFAULT_OUT: &str = "dist/td-vm-x86-64";

/// The payload names td-vm's import reads (`td-vm/src/bin/td-vm.rs`,
/// `stage_bundle`).
const KERNEL_NAME: &str = "bzImage";
const INITRD_NAME: &str = "selector-initramfs.cpio";
const DISK_NAME: &str = "td-system.qcow2";
const CHECKSUMS_NAME: &str = "SHA256SUMS";

/// The raw volume, built in the scratch and converted to `DISK_NAME`.
const RAW_NAME: &str = "td-system.img";

/// Names an older version of this command wrote beside the current ones: a
/// raw volume (its `--raw`), a launcher and a README. `--force` clears them
/// from a marked directory, because td-vm refuses a directory holding both
/// disk formats.
const RETIRED_DISK_NAME: &str = RAW_NAME;
const RETIRED_LAUNCHER_NAME: &str = "start";
const RETIRED_README_NAME: &str = "README.md";

/// Every file a finished directory consists of, in publication order.
///
/// ONE list, because it was previously three: the staging steps, the checksum
/// targets, and the publish loop each spelled the names out, and two of them
/// disagreed with what was actually on disk. `MARKER_NAME` goes FIRST so an
/// interrupted publish leaves a directory that still identifies itself as this
/// tool's and can be replaced with `--force`; `CHECKSUMS_NAME` goes last
/// because it is computed from every name before it.
const PUBLISHED_NAMES: &[&str] = &[
    MARKER_NAME,
    KERNEL_NAME,
    INITRD_NAME,
    DISK_NAME,
    CHECKSUMS_NAME,
];

/// What `SHA256SUMS` covers: the payload td-vm's import verifies. Not itself,
/// and NOT the marker, which is this tool's private claim on the directory.
const CHECKSUM_TARGETS: &[&str] = &[KERNEL_NAME, INITRD_NAME, DISK_NAME];

/// Every file this tool owns in `out`, including the retired names.
///
/// `--force` deletes exactly these, and NOTHING else: `out` is an
/// operator-supplied path, and a recursive delete of one is a way to lose a
/// home directory to a typo.
const OWNED_NAMES: &[&str] = &[
    MARKER_NAME,
    KERNEL_NAME,
    INITRD_NAME,
    DISK_NAME,
    CHECKSUMS_NAME,
    RETIRED_DISK_NAME,
    RETIRED_LAUNCHER_NAME,
    RETIRED_README_NAME,
];

/// Proof that a directory is one THIS tool wrote, and the only thing that
/// licenses `--force` to delete anything in it.
///
/// Recognising it by file names alone is not safe: `start` and `README.md`,
/// names an older version wrote, are also ordinary repository files, so
/// `--force --out .` in a checkout would have deleted the tracked copies of
/// both. A marker the operator could not have written by accident makes
/// replacement provable rather than guessed.
const MARKER_NAME: &str = ".td-bundle";
const MARKER_FORMAT: &str = "td-bundle-v1";

/// What the operator asked for.
#[derive(Debug, Clone)]
pub(crate) struct BundleOptions {
    pub(crate) out: PathBuf,
    /// Overwrite a directory this tool wrote earlier.
    pub(crate) force: bool,
    pub(crate) source_upstream: super::release_source::upstream::Upstream,
}

/// `lock` is the ladder lock, held across the build and the volume creation —
/// the mkfs.btrfs it execs lives in the ladder store, so releasing earlier
/// would let a concurrent `clear-store` delete the tool mid-run. It is dropped
/// before the qcow2 conversion, checksums and publication, which read only
/// the scratch.
pub(crate) fn run(
    runner: &RecipeCheckRunner,
    lock: std::fs::File,
    options: &BundleOptions,
    source: &ReleaseSource,
    qemu_img: &str,
) -> Result<(), String> {
    println!(
        "   [bundle] building the td distro ({SYSTEM}); its closure pulls in the kernel.\n            \
         An unchanged tree is reused whole and returns at once; a cold tree builds every\n            \
         recipe and can take a long time. Per-recipe progress streams below.\n"
    );
    let trees = runner.build_and_stage(SYSTEM, &[SYSTEM])?;
    let system_tree = trees
        .first()
        .cloned()
        .ok_or_else(|| format!("distro build did not stage the {SYSTEM} output"))?;
    let deployment = system_tree.join("deployment");

    // Same order as run.rs: verify every payload against its own manifest
    // before anything is copied out of the store.
    let (bzimage, _, _) = verify_deployment(&deployment)?;
    let selector = verify_selector(&system_tree.join("boot"))?;
    let (mkfs, btrfs) = build_btrfs_tools(runner)?;

    // The deployment id is the sha256 of the manifest bytes — the content
    // identity td-boot recomputes at every verify.
    let deployment_id = crate::sha256::sha256_file(&deployment.join("manifest"))
        .map_err(|e| format!("hash the deployment manifest: {e}"))?;

    // Everything is BUILT in a private scratch directory and only the finished
    // files are moved into `out`.
    //
    // Not tidiness: `create_persistent_volume` and `provision_selector` create
    // and unconditionally remove `persistent-volume-seed` and
    // `selector-initramfs-trusted.cpio` beside the volume they are given.
    // Pointed at `out`, they would recursively delete anything already at those
    // names — which are not tool-owned, so `--force` never even had a say.
    // A scratch directory this run owns outright cannot collide with an
    // operator's data.
    let scratch = Scratch::new(runner.ladder_work_dir())?;
    let source_directory = scratch.dir.join("release-source");
    source.stage_with_upstream(
        runner.repo_root(),
        &source_directory,
        Some(&options.source_upstream),
    )?;
    println!("   [bundle] including source commit {}", source.revision());

    println!("   [bundle] staging boot payloads");
    copy_into(&bzimage, &scratch.dir.join(KERNEL_NAME))?;

    // Each directory draws its own volume UUID, which its selector names.
    let identity = RunVolume::generate()?;
    // `provision_selector` names its output for the boot fixture that first
    // needed it. Published under the name td-vm's import reads, so rename
    // rather than teach every reader two names for one file. Same directory,
    // so this cannot cross a filesystem.
    let provisioned = provision_selector(runner.admission, &selector, &scratch.dir, &identity)?;
    let staged_initrd = scratch.dir.join(INITRD_NAME);
    fs::rename(&provisioned, &staged_initrd).map_err(|e| {
        format!(
            "name the staged selector {} -> {}: {e}",
            provisioned.display(),
            staged_initrd.display()
        )
    })?;

    println!("   [bundle] creating the persistent Btrfs volume (this writes several GiB)");
    let raw_volume = scratch.dir.join(RAW_NAME);
    create_release_volume(
        &deployment,
        &mkfs,
        &btrfs,
        &raw_volume,
        &identity,
        &source_directory,
    )?;

    // The ladder is no longer needed: everything below reads only the scratch.
    drop(lock);

    convert_volume(qemu_img, &raw_volume, &scratch.dir.join(DISK_NAME))?;

    // Before `write_checksums` because `verify_staged` requires it, NOT because
    // it is checksummed — `CHECKSUM_TARGETS` deliberately excludes it.
    fs::write(
        scratch.dir.join(MARKER_NAME),
        format!("{MARKER_FORMAT}\ndeployment={deployment_id}\n"),
    )
    .map_err(|e| format!("write the bundle marker: {e}"))?;
    verify_staged(&scratch.dir)?;
    write_checksums(&scratch.dir)?;
    source.verify_checkout(runner.repo_root())?;

    // `out` was created before the build, so that an uncreatable one failed
    // fast. Only now, with every file finished, is it CLEARED and filled —
    // and re-created first if something removed it while the build ran.
    let out = open_out_dir(&options.out, options.force, runner.ladder_work_dir())?;
    for name in PUBLISHED_NAMES {
        move_into_place(&scratch.dir.join(name), &out.join(name))?;
    }
    report(&out, &deployment_id)
}

/// Settle the destination: refuse one that cannot receive the directory, and
/// create it if it does not exist yet. REMOVES NOTHING.
///
/// The split from `open_out_dir` is about deletion, not about touching the
/// filesystem at all. `bundle_cli` calls this before the warm so a bad `--out`
/// costs microseconds instead of a fetch and a full climb, and answering that
/// question honestly means attempting the creation: a path under a file, or
/// under a parent that does not exist and cannot be made, is only knowable by
/// trying. It is not a full precondition check — an `--out` whose parent is
/// writable succeeds here and can still fail later on space.
/// What must NOT happen early is the clearing — that would destroy a perfectly
/// good previous template and then spend an hour discovering the replacement
/// cannot be built, leaving the operator with neither. So: create here, clear
/// in `open_out_dir`, immediately before the finished files are moved in. The
/// cost is an empty directory left behind by a later failure.
pub(crate) fn ensure_out_dir(
    runner: &RecipeCheckRunner,
    options: &BundleOptions,
) -> Result<(), String> {
    ensure_out_dir_under(&options.out, options.force, runner.ladder_work_dir())
}

/// `ensure_out_dir` with the ladder path passed in rather than read off a
/// runner, so the guards are reachable from a test.
fn ensure_out_dir_under(out: &Path, force: bool, ladder_work_dir: &Path) -> Result<(), String> {
    check_outside_ladder(out, ladder_work_dir)?;

    if out.is_dir() {
        // `symlink_metadata`, not `exists`: a BROKEN symlink at a bundle name
        // is invisible to `exists()`, so it was never listed, never cleared,
        // and `move_into_place`'s copy fallback would then follow it and write
        // the bundle's bytes to whatever it pointed at, outside `out`.
        let existing: Vec<&str> = OWNED_NAMES
            .iter()
            .copied()
            .filter(|name| out.join(name).symlink_metadata().is_ok())
            .collect();
        if !existing.is_empty() {
            // A directory is replaceable only if THIS tool wrote it. Bundle
            // file names are ordinary names — `README.md` and `start` are both
            // repository files — so name collisions alone must never license a
            // delete: `--force --out .` in a checkout would otherwise remove
            // the tracked copies of both.
            if !is_bundle_directory(out) {
                return Err(format!(
                    "{} holds files a bundle would overwrite ({}) but no {MARKER_NAME} \
                     marker, so it was not written by `bundle` and will not be \
                     replaced — even with --force. Choose an empty --out DIR.",
                    out.display(),
                    existing.join(", ")
                ));
            }
            if !force {
                return Err(format!(
                    "{} already holds a bundle; pass --force to replace it, or \
                     --out DIR to write elsewhere",
                    out.display()
                ));
            }
        }
    } else if out.exists() {
        return Err(format!("{} exists and is not a directory", out.display()));
    } else {
        // CREATED here, not in `open_out_dir`. Only the clearing had to move
        // late; creating is not destructive, and it is what makes this check
        // worth running early. Without it, `--out /mnt/usb/td-vm` with nothing
        // mounted, or a directory the operator cannot write, returned Ok here
        // and failed at `create_dir_all` after the ladder climb and the
        // several-GiB volume build — the precise failure this ordering exists
        // to prevent. An empty directory left behind by a later failure is a
        // far smaller cost than the hours.
        fs::create_dir_all(out)
            .map_err(|e| format!("create bundle directory {}: {e}", out.display()))?;
    }
    Ok(())
}

pub(crate) fn check_outside_ladder(out: &Path, ladder_work_dir: &Path) -> Result<(), String> {
    // A bundle inside the ladder work tree is deleted by the next
    // `clear-store`, which is a surprising way to lose a finished release
    // artifact. The same guard `run.rs` puts on its private image dir, for the
    // same reason and with a longer-lived victim.
    // Both operands are spelled out rather than pattern-matched away. The
    // earlier `if let (Ok, Ok)` skipped the guard in silence whenever EITHER
    // side failed, and fixing only `canonical_parent` left the same hole on
    // the ladder side. That hole is not reachable today — `RecipeCheckRunner::
    // new` creates the ladder tree before this runs — but "unreachable" is a
    // property of a caller, not of this function, and a silent skip is the
    // wrong shape for a guard regardless. An absent ladder cannot contain
    // anything, so it is a pass, not a skip; a ladder that exists and cannot
    // be resolved is a refusal.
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
                 Choose an --out outside it.",
                out.display(),
                ladder.display()
            ));
        }
    }

    Ok(())
}

/// Re-check the destination, then create it and clear the bundle files it
/// already holds, returning its canonical path.
///
/// Called once, at publication time, so the window between "the old bundle is
/// gone" and "the new one is complete" is the move loop rather than the whole
/// build. Re-checks rather than trusting the earlier `ensure_out_dir`, because
/// the destination is operator-supplied and an hour has passed.
fn open_out_dir(out: &Path, force: bool, ladder_work_dir: &Path) -> Result<PathBuf, String> {
    // Re-settles rather than trusting the earlier call: the destination is
    // operator-supplied and the build took hours, so it may have become a
    // file, filled with somebody else's data, or been removed — the last of
    // which this re-creates. NOT because the ladder guard needed `setup()`
    // first: `RecipeCheckRunner::new` creates the ladder tree before the
    // earlier call, so that guard was already live.
    ensure_out_dir_under(out, force, ladder_work_dir)?;
    for name in OWNED_NAMES {
        let path = out.join(name);
        // `remove_file` unlinks the link itself rather than its target, which
        // is what a symlink planted at a bundle name deserves.
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("replace {}: {error}", path.display())),
        }
    }
    out.canonicalize()
        .map_err(|e| format!("resolve bundle directory {}: {e}", out.display()))
}

/// Whether `directory` carries this tool's marker, and so may be replaced.
///
/// Read rather than merely stat'd: an empty or foreign file at that name is not
/// this tool's marker, and the whole point is that an operator cannot produce
/// one by accident.
fn is_bundle_directory(directory: &Path) -> bool {
    fs::read_to_string(directory.join(MARKER_NAME))
        .is_ok_and(|text| text.lines().next() == Some(MARKER_FORMAT))
}

/// A private directory this run owns outright, removed when it drops.
///
/// Modelled on `run.rs`'s `TempImages`, and created the same way and for the
/// same reasons: `DirBuilder::mode(0o700).create` establishes owner-only
/// permissions in the `mkdir` syscall itself, so no umask can widen it and no
/// create-then-chmod window exists; `create` fails rather than reusing an
/// existing path, so a local attacker cannot pre-plant a directory or symlink
/// and have image bytes copied through it.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(ladder_work_dir: &Path) -> Result<Self, String> {
        let base = std::env::temp_dir();
        // The same fail-closed guard `run.rs` puts on its staging directory: a
        // TMPDIR inside the ladder tree would be wiped by a concurrent
        // `clear-store` mid-build.
        //
        // Spelled out rather than pattern-matched for the reason given in
        // `ensure_out_dir_under`: an `if let (Ok, Ok)` skips the guard in
        // silence when either side fails, and one such skip in this file was
        // already a finding.
        let canonical_base = base
            .canonicalize()
            .map_err(|e| format!("resolve the system temp dir {}: {e}", base.display()))?;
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
            if canonical_base == ladder || canonical_base.starts_with(&ladder) {
                return Err(format!(
                    "the system temp dir ({}) is inside the ladder work tree ({}); a \
                     concurrent ladder wipe could delete the bundle mid-build. Set TMPDIR \
                     to a directory outside the ladder and retry.",
                    base.display(),
                    ladder.display()
                ));
            }
        }
        let pid = std::process::id();
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0..1024u32 {
            let dir = base.join(format!("td-bundle-{pid}-{seed}-{attempt}"));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self { dir }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create bundle scratch {}: {e}", dir.display())),
            }
        }
        Err("could not create a private bundle scratch directory after 1024 attempts".to_string())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Move a finished file from the scratch into the bundle.
///
/// `rename` first, then copy-and-remove: the scratch is under `TMPDIR` and the
/// destination is wherever the operator asked for, and those are routinely
/// different filesystems, where `rename` is `EXDEV` rather than an error worth
/// reporting.
fn move_into_place(from: &Path, to: &Path) -> Result<(), String> {
    /// The rename-across-filesystems refusal — the same number on Linux and
    /// macOS, and the reason this function has a copy fallback at all: the
    /// scratch lives under `TMPDIR` and `--out` can be anywhere.
    const EXDEV: i32 = 18;

    match fs::rename(from, to) {
        Ok(()) => return Ok(()),
        Err(error) if error.raw_os_error() == Some(EXDEV) => {}
        Err(error) => {
            return Err(format!(
                "move {} -> {}: {error}",
                from.display(),
                to.display()
            ))
        }
    }
    // open_out_dir cleared the owned names; refuse a replacement at `to`.
    // The copy keeps zero runs as holes, so no file grows past its data.
    copy_sparse_new(from, to)
        .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
    fs::remove_file(from).map_err(|e| format!("remove staged {}: {e}", from.display()))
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
    copy_sparse_data(source, &destination, None)?;
    destination.set_permissions(permissions)
}

/// The caller owns both open files and the fresh destination's permissions.
pub(super) fn copy_sparse_data(
    mut source: impl Read,
    mut destination: &fs::File,
    deadline: Option<std::time::Instant>,
) -> std::io::Result<u64> {
    let mut buffer = [0u8; 64 * 1024];
    let mut length = 0u64;
    let mut written_position = 0u64;
    loop {
        if deadline.is_some_and(|end| std::time::Instant::now() >= end) {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let count = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = buffer
            .get(..count)
            .ok_or_else(|| std::io::Error::other("sparse copy read exceeded its buffer"))?;
        let end = length
            .checked_add(count as u64)
            .ok_or_else(|| std::io::Error::other("sparse copy length overflow"))?;
        if chunk.iter().any(|byte| *byte != 0) {
            if written_position != length {
                destination.seek(SeekFrom::Start(length))?;
            }
            destination.write_all(chunk)?;
            written_position = end;
        }
        length = end;
    }
    // Seeking over the last hole alone does not extend the file.
    destination.set_len(length)?;
    Ok(length)
}

/// The nearest existing ancestor of `path`, canonicalised.
///
/// `path` itself usually does not exist yet, and `canonicalize` on a missing
/// path fails — which would silently skip the containment check above.
///
/// Made ABSOLUTE first, and that is the whole correctness of it. A relative
/// path walks to a bare first component whose `parent()` is `Some("")` rather
/// than `None`, so the loop used to bottom out on the empty path and return an
/// error. `ensure_out_dir_under` reads that error as "cannot compare" and proceeds,
/// so the ladder guard was skipped for every relative `--out` whose leading
/// component did not exist yet — including `DEFAULT_OUT` on the very first run,
/// which is the common case rather than a corner. Joining onto the working
/// directory makes the walk terminate at `/`, which always canonicalises.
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

/// Copy a verified store payload into the staging directory.
///
/// Store outputs are mode 0444 and `fs::copy` carries that across, which would
/// leave a directory nobody can delete without chmod first. Widen to 0644 — these
/// are ordinary files, not store contents.
fn copy_into(source: &Path, destination: &Path) -> Result<(), String> {
    fs::copy(source, destination).map_err(|e| {
        format!(
            "copy {} -> {}: {e}",
            source.display(),
            destination.display()
        )
    })?;
    fs::set_permissions(destination, fs::Permissions::from_mode(0o644))
        .map_err(|e| format!("set mode on {}: {e}", destination.display()))
}

/// Find the `qemu-img` the conversion runs.
///
/// Required, not optional: td-vm's import runs it on the same host, and a raw
/// fallback would hand td-vm a 256 GiB logical file to hash and copy.
/// `bundle_cli` resolves it before anything is fetched or built, so a host
/// without one learns it in microseconds.
pub(crate) fn qemu_img() -> Result<String, &'static str> {
    find_host_tool("qemu-img").ok_or(
        "qemu-img is required: td-vm's import reads the qcow2 volume `bundle` writes, \
         and runs qemu-img itself",
    )
}

/// Convert the raw volume to an uncompressed qcow2 beside it in the scratch,
/// then unlink the raw one so its blocks are free before the checksums and a
/// cross-filesystem publication copy; it is never published.
///
/// The source format is named rather than probed. The destination is removed
/// on failure so a partial image never reaches `out`.
fn convert_volume(qemu_img: &str, raw: &Path, qcow2: &Path) -> Result<(), String> {
    println!("   [bundle] converting the volume to qcow2 with {qemu_img}");
    let status = Command::new(qemu_img)
        .args(["convert", "-f", "raw", "-O", "qcow2"])
        .arg(raw)
        .arg(qcow2)
        .status()
        .map_err(|e| format!("spawn {qemu_img}: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(qcow2);
        return Err(format!("{qemu_img} convert exited {status}"));
    }
    // Best-effort: the scratch removes it on drop if this fails.
    let _ = fs::remove_file(raw);
    Ok(())
}

/// Prove every published file exists in the scratch before checksums are taken.
///
/// The staging steps name their own outputs — `provision_selector` picks its
/// own file name — so a name that drifts from `PUBLISHED_NAMES` used to
/// surface as an ENOENT from sha256 after the entire build, or not at all.
/// This turns that into one error that names the missing file, at the moment
/// the set is supposed to be complete.
fn verify_staged(dir: &Path) -> Result<(), String> {
    let missing: Vec<&str> = PUBLISHED_NAMES
        .iter()
        .copied()
        // Written by `write_checksums` itself, immediately after this.
        .filter(|name| *name != CHECKSUMS_NAME && !dir.join(name).is_file())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the directory staged in {} is missing {}; a staging step and \
         `PUBLISHED_NAMES` disagree about the file name",
        dir.display(),
        missing.join(", ")
    ))
}

/// Write `SHA256SUMS` in the exact format `sha256sum -c` and td-vm's import
/// read: the lowercase digest, two spaces, and the file name.
fn write_checksums(out: &Path) -> Result<(), String> {
    let mut text = String::new();
    for name in CHECKSUM_TARGETS {
        let path = out.join(name);
        let digest = crate::sha256::sha256_file(&path)
            .map_err(|e| format!("hash {}: {e}", path.display()))?;
        text.push_str(&digest);
        text.push_str("  ");
        text.push_str(name);
        text.push('\n');
    }
    fs::write(out.join(CHECKSUMS_NAME), text).map_err(|e| format!("write {CHECKSUMS_NAME}: {e}"))
}

/// Bytes as a short human figure for the summary. Nothing branches on it.
///
/// Three units, because the directory spans several orders of magnitude: a
/// checksum file of a few hundred bytes beside a multi-GiB disk. Rounding the
/// small files up to `1 MiB` — as a MiB-only version of this did — overstates
/// them by orders of magnitude, right where an operator checks the output.
fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{} MiB", bytes.div_euclid(MIB))
    } else {
        // Never `0 KiB` for a file that exists: a zero beside a name reads as a
        // failure to write it.
        format!("{} KiB", bytes.div_euclid(KIB).max(1))
    }
}

/// The closing summary: what was written, how big it is, and the td-vm
/// command that imports it.
fn report(out: &Path, deployment_id: &str) -> Result<(), String> {
    let mut total = 0u64;
    println!("\n   [bundle] wrote {}", out.display());
    for name in CHECKSUM_TARGETS.iter().chain(&[CHECKSUMS_NAME]) {
        let path = out.join(name);
        let size = fs::metadata(&path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?
            .len();
        total = total.saturating_add(size);
        println!("            {:>10}  {name}", human_bytes(size));
    }
    println!("            {:>10}  total", human_bytes(total));
    println!(
        "\n   [bundle] deployment id {deployment_id}\n   \
         [bundle] import it:  td-vm import NAME {}",
        out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "td-bundle-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&base).expect("scratch");
        base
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
        fs::remove_dir_all(base).unwrap();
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
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn sparse_publication_refuses_existing_files_and_symlinks() {
        let base = scratch("sparse-existing");
        let from = base.join("staged");
        let existing = base.join("existing");
        let link = base.join("link");
        fs::write(&from, b"new bundle").unwrap();
        fs::write(&existing, b"keep this").unwrap();
        std::os::unix::fs::symlink(&existing, &link).unwrap();
        for to in [&existing, &link] {
            let error = copy_sparse_new(&from, to).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&existing).unwrap(), b"keep this");
        }
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read(&from).unwrap(), b"new bundle");
        fs::remove_dir_all(base).unwrap();
    }

    /// Checking a destination may CREATE it, but must never remove anything.
    ///
    /// The two halves are not the same act, and the difference is the whole
    /// point of the split. `bundle_cli` asks before the warm so a bad `--out`
    /// costs microseconds rather than a whole climb — which requires actually
    /// attempting the creation, or `--out` on an unmounted path returns Ok here
    /// and fails hours later. But if that early call also CLEARED, `--force`
    /// would delete a good template in the first milliseconds and then spend
    /// the build discovering the replacement cannot be made, leaving the
    /// operator with neither. Create early, clear late.
    #[test]
    fn checking_a_destination_creates_it_but_removes_nothing() {
        let temp = crate::test_temp::TempDir::new("td-bundle-check-pure").expect("temp");
        let base = temp.path();
        let ladder = base.join("ladder");
        fs::create_dir_all(&ladder).expect("ladder");

        // A destination that does not exist yet is created, so that a path
        // which CANNOT be created is diagnosed now rather than after the build.
        let fresh = base.join("fresh");
        ensure_out_dir_under(&fresh, false, &ladder).expect("fresh");
        assert!(fresh.is_dir(), "checking did not create the destination");

        // And an uncreatable destination is refused at once.
        let blocked = base.join("a-file").join("under-a-file");
        fs::write(base.join("a-file"), b"not a directory\n").expect("file");
        let error = ensure_out_dir_under(&blocked, false, &ladder)
            .expect_err("a destination that cannot be created must be refused early");
        // Named, so the refusal has to come from the creation attempt.
        assert!(error.contains("create bundle directory"), "{error}");

        // A previous directory survives every check, including the --force
        // one that later authorises its replacement.
        let out = base.join("bundle");
        fs::create_dir_all(&out).expect("out");
        fs::write(
            out.join(MARKER_NAME),
            format!("{MARKER_FORMAT}\ndeployment=abc\n"),
        )
        .expect("marker");
        fs::write(out.join(KERNEL_NAME), b"old kernel\n").expect("kernel");

        assert!(
            ensure_out_dir_under(&out, false, &ladder).is_err(),
            "an existing directory must need --force"
        );
        ensure_out_dir_under(&out, true, &ladder).expect("forced check");
        assert!(
            out.join(KERNEL_NAME).is_file(),
            "checking with --force destroyed the previous directory"
        );

        // Only opening it clears, and only then.
        let opened = open_out_dir(&out, true, &ladder).expect("open");
        assert_eq!(opened, out.canonicalize().expect("canonical"));
        assert!(!out.join(KERNEL_NAME).exists(), "opening did not clear");
        assert!(open_out_dir(&fresh, false, &ladder).is_ok());
        assert!(fresh.is_dir());
    }

    /// A directory is one set of names, spelled once.
    ///
    /// Scope, stated honestly: this pins the LIST's shape and proves
    /// `verify_staged` names what is missing. It does NOT prove `run()` stages
    /// under these names; the runtime `verify_staged(&scratch.dir)` call does,
    /// during a real run.
    #[test]
    fn the_published_set_is_one_list_and_the_scratch_must_match_it() {
        assert_eq!(
            PUBLISHED_NAMES.first().copied(),
            Some(MARKER_NAME),
            "the marker must be published first, so an interrupted publish \
             leaves a directory --force can still replace"
        );
        assert_eq!(
            PUBLISHED_NAMES.last().copied(),
            Some(CHECKSUMS_NAME),
            "SHA256SUMS is computed from the names before it"
        );
        for name in PUBLISHED_NAMES {
            assert!(
                OWNED_NAMES.contains(name),
                "{name} is published but --force cannot clear it"
            );
        }

        let temp = crate::test_temp::TempDir::new("td-bundle-staged").expect("temp");
        let base = temp.path();
        let error = verify_staged(base).expect_err("empty scratch");
        for name in PUBLISHED_NAMES {
            if *name == CHECKSUMS_NAME {
                continue;
            }
            assert!(error.contains(name), "{error} does not name {name}");
            fs::write(base.join(name), b"x").expect("stage");
        }
        verify_staged(base).expect("fully staged");
    }

    /// td-vm's import verifies exactly the kernel, the selector initramfs and
    /// the disk against `SHA256SUMS`: every published file but the marker and
    /// the checksum file itself.
    #[test]
    fn the_checksums_cover_what_td_vm_imports() {
        let expected: Vec<&str> = PUBLISHED_NAMES
            .iter()
            .copied()
            .filter(|name| *name != MARKER_NAME && *name != CHECKSUMS_NAME)
            .collect();
        assert_eq!(CHECKSUM_TARGETS, expected.as_slice());
        assert_eq!(CHECKSUM_TARGETS, [KERNEL_NAME, INITRD_NAME, DISK_NAME]);
    }

    /// The marker is what makes a replacement provable rather than guessed.
    /// Without it, `--force --out .` in this very repository would delete the
    /// tracked `README.md` and `start`, which an older version also wrote.
    #[test]
    fn a_directory_is_replaceable_only_with_this_tools_marker() {
        let temp = crate::test_temp::TempDir::new("td-bundle-marker").expect("temp");
        let base = temp.path();

        // A directory that merely looks like one — the exact shape of a
        // repository checkout, which carries both of these names.
        fs::write(base.join(RETIRED_README_NAME), b"# some other project\n").expect("readme");
        fs::write(base.join(RETIRED_LAUNCHER_NAME), b"#!/bin/sh\n").expect("start");
        assert!(
            !is_bundle_directory(base),
            "file names alone must never license a delete"
        );

        // A marker with the wrong content is not this tool's marker — nor is
        // the private-installation marker an older version wrote.
        for foreign in ["something else\n", "td-installation-v1\ndeployment=abc\n"] {
            fs::write(base.join(MARKER_NAME), foreign).expect("marker");
            assert!(!is_bundle_directory(base), "{foreign:?}");
        }

        fs::write(
            base.join(MARKER_NAME),
            format!("{MARKER_FORMAT}\ndeployment=abc\n"),
        )
        .expect("marker");
        assert!(is_bundle_directory(base));
    }

    /// `--force` may delete only files this tool owns or once wrote. `out` is
    /// whatever the operator typed, and this list is the whole of what stands
    /// between a mistyped `--out` and someone's home directory.
    #[test]
    fn force_only_ever_removes_files_this_tool_wrote() {
        assert_eq!(
            OWNED_NAMES,
            [
                MARKER_NAME,
                KERNEL_NAME,
                INITRD_NAME,
                DISK_NAME,
                CHECKSUMS_NAME,
                "td-system.img",
                "start",
                "README.md",
            ],
            "a name was added without a decision about --force"
        );
    }

    /// Replacing an older directory clears what it wrote beside today's names:
    /// the raw disk a `--raw` run left, the launcher and the README. td-vm's
    /// import refuses a directory holding both disk formats, so a leftover raw
    /// disk beside the new qcow2 would make the directory unimportable. A
    /// directory under the old private-installation marker is refused even
    /// with `--force`, and an unowned file survives.
    #[test]
    fn force_clears_an_older_directory_but_nothing_unowned() {
        let temp = crate::test_temp::TempDir::new("td-bundle-retired").expect("temp");
        let ladder = temp.path().join("ladder");
        fs::create_dir_all(&ladder).expect("ladder");

        let out = temp.path().join("old");
        fs::create_dir_all(&out).expect("out");
        fs::write(
            out.join(MARKER_NAME),
            format!("{MARKER_FORMAT}\ndeployment=abc\n"),
        )
        .expect("marker");
        for name in [
            KERNEL_NAME,
            INITRD_NAME,
            RETIRED_DISK_NAME,
            RETIRED_LAUNCHER_NAME,
            RETIRED_README_NAME,
            CHECKSUMS_NAME,
        ] {
            fs::write(out.join(name), b"old\n").expect("old file");
        }
        fs::write(out.join("notes.txt"), b"operator's own\n").expect("unowned");
        open_out_dir(&out, true, &ladder).expect("replace");
        for name in OWNED_NAMES {
            assert!(
                out.join(name).symlink_metadata().is_err(),
                "{name} survived --force"
            );
        }
        assert_eq!(
            fs::read(out.join("notes.txt")).expect("unowned"),
            b"operator's own\n"
        );

        let installation = temp.path().join("installation");
        fs::create_dir_all(&installation).expect("installation");
        fs::write(
            installation.join(MARKER_NAME),
            "td-installation-v1\ndeployment=abc\n",
        )
        .expect("marker");
        fs::write(installation.join(RETIRED_DISK_NAME), b"private disk\n").expect("disk");
        assert!(open_out_dir(&installation, true, &ladder).is_err());
        assert_eq!(
            fs::read(installation.join(RETIRED_DISK_NAME)).expect("kept"),
            b"private disk\n"
        );
    }

    #[test]
    fn sizes_read_as_whole_units() {
        assert_eq!(human_bytes(5 * 1024 * 1024 * 1024), "5.0 GiB");
        assert_eq!(human_bytes(250 * 1024 * 1024), "250 MiB");
        // The checksum file lives down here. Reporting it in MiB rounded it
        // up to `1 MiB`, overstating a tiny file by orders of magnitude.
        assert_eq!(human_bytes(5445), "5 KiB");
        assert_eq!(human_bytes(394), "1 KiB");
        // A `0` beside a name reads as a file that failed to write.
        assert_eq!(human_bytes(1), "1 KiB");
        // The unit boundaries themselves, where an off-by-one shows up.
        assert_eq!(human_bytes(1024 * 1024 - 1), "1023 KiB");
        assert_eq!(human_bytes(1024 * 1024), "1 MiB");
    }

    /// The destination checks are cheap and knowable before anything is
    /// fetched or built. These are the two that used to surface only after the
    /// climb: `--out` naming a file, and `--out` sitting inside the ladder work
    /// tree, where the next `clear-store` would delete the finished bundle.
    #[test]
    fn a_destination_that_can_never_work_is_rejected_and_never_created() {
        let temp = crate::test_temp::TempDir::new("td-bundle-early").expect("temp");
        let base = temp.path();
        let ladder = base.join("ladder");
        fs::create_dir_all(&ladder).expect("ladder");

        let file = base.join("not-a-directory");
        fs::write(&file, b"not a directory\n").expect("file");
        let error = ensure_out_dir_under(&file, true, &ladder).expect_err("file");
        assert!(error.contains("exists and is not a directory"), "{error}");

        let inside = ladder.join("dist");
        let error = ensure_out_dir_under(&inside, false, &ladder).expect_err("inside");
        assert!(error.contains("ladder work tree"), "{error}");
        assert!(
            !inside.exists(),
            "a rejected destination must not have been created"
        );

        // A ladder directory that does not exist yet is a PASS, not a silent
        // skip. No production caller reaches this — `RecipeCheckRunner::new`
        // creates the ladder tree first — but a guard that skips itself in
        // silence is the wrong shape whether or not it fires, and an absent
        // ladder genuinely cannot contain anything.
        let absent = base.join("no-ladder-here");
        ensure_out_dir_under(&base.join("elsewhere"), false, &absent).expect("absent ladder");
    }

    #[test]
    fn the_nearest_existing_ancestor_is_what_gets_compared() {
        let existing = std::env::temp_dir();
        let missing = existing.join("td-bundle-does-not-exist/nor/does/this");
        let resolved = canonical_parent(&missing).unwrap();
        assert_eq!(
            resolved,
            existing.canonicalize().unwrap(),
            "a missing --out must still resolve to something the ladder check can compare"
        );
    }

    /// A RELATIVE `--out` has to resolve too, and this is the case that was
    /// wrong: `Path::parent()` of a bare component is `Some("")`, not `None`,
    /// so the walk bottomed out on the empty path and returned an error.
    /// `ensure_out_dir_under` treats that error as "cannot compare" and carries on,
    /// so the ladder-containment guard was silently skipped — for `DEFAULT_OUT`
    /// itself on any run where `dist/` did not exist yet, which is the first
    /// run every operator makes.
    #[test]
    fn a_relative_out_still_resolves_so_the_guard_runs() {
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        for relative in [
            "td-bundle-nonexistent",
            DEFAULT_OUT,
            "td-bundle-nonexistent/deeper/still",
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
        let resolved = canonical_parent(Path::new("/td-bundle-nonexistent/a/b/c")).unwrap();
        assert_eq!(resolved, Path::new("/"));
    }
}
