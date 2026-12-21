//! One last successful static build of each tool per user, plus a separate
//! worktree-local cold compile. Hits still go through placement.

use super::{control_plane_target, ProvisionEnv};
use crate::sha256::{reader_digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use td_engine::allocation::{self, Alloc};

#[derive(Clone, Copy)]
pub(super) enum Tool {
    Builder,
    Evaluator,
}

pub(super) struct Slot {
    path: PathBuf,
    key: [u8; 32],
    tool: Tool,
}

fn child(base: &Path, name: &str) -> Option<PathBuf> {
    let admission = Alloc::UNLIMITED;
    Some(
        allocation::format_in(
            &admission,
            format_args!("{}/{name}", base.to_str()?.trim_end_matches('/')),
        )
        .ok()?
        .into(),
    )
}

fn input(hash: &mut Sha256, root: &Path, file: &Path) -> Option<()> {
    if !file.symlink_metadata().ok()?.is_file() || fs::canonicalize(file).ok()? != file {
        return None;
    }
    hash.update(file.strip_prefix(root).ok()?.to_str()?.as_bytes());
    hash.update(b"\0");
    hash.update(&reader_digest(File::open(file).ok()?).ok()?);
    Some(())
}

// Use the local memo's inputs with checkout-relative names. The evaluator
// build script also enumerates roster manifests and follows shared embeds.
fn key(root: &Path, tool: Tool, env: &ProvisionEnv) -> Option<[u8; 32]> {
    // Both registries reject even empty nested directories.
    let flat = match tool {
        Tool::Builder => "builder/src/gate_defs",
        Tool::Evaluator => "recipes/src/recipes",
    };
    for entry in fs::read_dir(child(root, flat)?).ok()? {
        if !entry.ok()?.file_type().ok()?.is_file() {
            return None;
        }
    }
    let mut roots = match tool {
        Tool::Builder => super::builder_fp_roots(root),
        Tool::Evaluator => super::recipe_eval_fp_roots(root).ok()?,
    };
    let admission = Alloc::UNLIMITED;
    let add = |roots: &mut Vec<String>, path: PathBuf| {
        allocation::push_in(&admission, roots, path.into_os_string().into_string().ok()?).ok()
    };
    for name in [".cargo", "builder/Cargo.toml", "recipes/Cargo.toml"] {
        add(&mut roots, child(root, name)?)?;
    }
    if matches!(tool, Tool::Evaluator) {
        for entry in fs::read_dir(root).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if !name.as_encoded_bytes().starts_with(b"td-") {
                continue;
            }
            let kind = entry.file_type().ok()?;
            if kind.is_symlink() {
                return None;
            }
            if !kind.is_dir() {
                continue;
            }
            let dir = entry.path();
            let manifest = child(&dir, "Cargo.toml")?;
            if !manifest.try_exists().ok()? || !manifest.is_file() {
                continue;
            }
            let src = child(&dir, "src")?;
            if roots
                .iter()
                .any(|path| Path::new(path).starts_with(&dir) && Path::new(path) != manifest)
            {
                add(&mut roots, src)?;
            }
            add(&mut roots, manifest)?;
        }
    }
    let files = crate::named_file_entries_under(&roots).ok()?;
    let mut hash = Sha256::new();
    hash.update(control_plane_target(env).as_bytes());
    hash.update(&[match tool {
        Tool::Builder => 1,
        Tool::Evaluator => 2,
    }]);
    // Cargo merges ancestor configs, including an enclosing checkout.
    for parent in root.ancestors().skip(1) {
        let cargo = child(parent, ".cargo")?;
        if !cargo.try_exists().ok()? || !fs::metadata(&cargo).ok()?.is_dir() {
            continue;
        }
        for name in [".cargo/config", ".cargo/config.toml"] {
            let config = child(parent, name)?;
            if config.try_exists().ok()? {
                input(&mut hash, Path::new("/"), &config)?;
            }
        }
    }
    hash.update(b"\0");
    for file in files {
        input(&mut hash, root, &file)?;
    }
    Some(hash.finalize())
}

fn owned_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && private(&m))
}

fn private(m: &fs::Metadata) -> bool {
    m.uid() == crate::sys::getuid() && m.mode() & 0o022 == 0
}

struct PublicationLock(File);

impl PublicationLock {
    fn acquire(path: &Path) -> Option<Self> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
            .mode(0o600)
            .open(path)
            .ok()?;
        let meta = lock.metadata().ok()?;
        if !meta.is_file() || !private(&meta) {
            return None;
        }
        lock.try_lock().ok()?;
        Some(Self(lock))
    }
}

impl Drop for PublicationLock {
    fn drop(&mut self) {
        // A concurrent fork can keep the open file description alive until exec.
        let _ = self.0.unlock();
    }
}

struct Unlink<'a>(&'a Path);

impl Drop for Unlink<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

/// A cold build never draws from or publishes to the cross-worktree
/// slots. The running executable is the independently built warm baseline.
pub(super) struct ColdBuild<'a> {
    root: &'a Path,
    env: &'a ProvisionEnv,
    path: &'a str,
    tools: [&'a Path; 3],
    warm: [u8; 32],
    slot: Slot,
}

impl<'a> ColdBuild<'a> {
    fn location(root: &Path) -> Option<PathBuf> {
        let dir = child(root, ".td-build-cache")?;
        if !owned_dir(root) || !owned_dir(&dir) {
            return None;
        }
        child(&dir, "stage0-cold-compile-v1")
    }

    // Under the cold placement lock, forget old bytes before a fresh
    // attempt. A failing compile must leave nothing to resume.
    pub(super) fn invalidate(root: &Path) -> Result<(), String> {
        if let Some(path) = Self::location(root) {
            match fs::remove_file(path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => return Err("could not invalidate previous cold compilation".into()),
            }
        }
        Ok(())
    }

    pub(super) fn prepare(root: &Path, resume: bool, full: bool) -> Result<bool, String> {
        if resume && !full {
            return Ok(true);
        }
        Self::invalidate(root)?;
        Ok(false)
    }

    pub(super) fn new(
        root: &'a Path,
        env: &'a ProvisionEnv,
        path: &'a str,
        tools: [&'a Path; 3],
    ) -> Option<Self> {
        Self::from_baseline(root, env, path, tools, Path::new("/proc/self/exe"))
    }

    fn from_baseline(
        root: &'a Path,
        env: &'a ProvisionEnv,
        path: &'a str,
        tools: [&'a Path; 3],
        baseline: &Path,
    ) -> Option<Self> {
        let warm = reader_digest(File::open(baseline).ok()?).ok()?;
        let slot = Slot {
            path: Self::location(root).or_else(|| {
                eprintln!("td-builder: cold compile reuse requires a user-owned checkout and cache without group or world write access");
                None
            })?,
            key: Self::digest(root, env, path, tools, &warm)?,
            tool: Tool::Builder,
        };
        Some(Self {
            root,
            env,
            path,
            tools,
            warm,
            slot,
        })
    }

    fn digest(
        root: &Path,
        env: &ProvisionEnv,
        path: &str,
        tools: [&Path; 3],
        warm: &[u8; 32],
    ) -> Option<[u8; 32]> {
        let mut hash = Sha256::new();
        hash.update(b"cold-compile-v1\0");
        hash.update(&key(root, Tool::Builder, env)?);
        hash.update(warm);
        hash.update(root.as_os_str().as_encoded_bytes());
        hash.update(b"\0");
        hash.update(path.as_bytes());
        for tool in tools {
            hash.update(b"\0");
            hash.update(tool.as_os_str().as_encoded_bytes());
            hash.update(b"\0");
            hash.update(fs::canonicalize(tool).ok()?.as_os_str().as_encoded_bytes());
            hash.update(b"\0");
            hash.update(&reader_digest(File::open(tool).ok()?).ok()?);
        }
        Some(hash.finalize())
    }

    fn valid(&self, binary: &Path) -> bool {
        Self::digest(self.root, self.env, self.path, self.tools, &self.warm) == Some(self.slot.key)
            && File::open(binary).and_then(reader_digest).ok() == Some(self.warm)
    }

    pub(super) fn restore(&self, base: &Path, lineage: &Path) -> Option<PathBuf> {
        let binary = self.slot.restore_from(base, Some(lineage))?;
        if self.valid(&binary) {
            return Some(binary);
        }
        let _ = fs::remove_file(binary);
        None
    }

    pub(super) fn publish(&self, binary: &Path) {
        if self.valid(binary) {
            let _ = self.slot.write(binary);
        }
    }
}

/// Whether a check may restore a tool from the host-wide slots: not under
/// TD_CHECK_FULL, and never in forge mode, where code the run executed
/// could have written the slot (`CHECKS.md`, "Forge mode").
pub(super) fn shared_tools_allowed() -> bool {
    std::env::var_os("TD_CHECK_FULL").is_none() && !super::forge_mode()
}

impl Slot {
    pub(super) fn for_check(root: &Path, env: &ProvisionEnv, tool: Tool) -> Option<Self> {
        if !shared_tools_allowed() || super::refuse_runtime_host(env).is_err() {
            return None;
        }
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let td = child(&home, ".td")?;
        if !home.is_absolute() || !owned_dir(&home) {
            eprintln!("td-builder: check tool sharing disabled by HOME ownership, location or permissions");
            return None;
        }
        let _ = fs::DirBuilder::new().mode(0o700).create(&td);
        if !owned_dir(&td) {
            eprintln!("td-builder: check tool sharing needs a user-owned ~/.td without group or world write access");
            return None;
        }
        let dir = child(&td, "check-tools-v1")?;
        let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
        if !owned_dir(&dir) {
            eprintln!("td-builder: check tool sharing disabled by cache directory ownership or permissions");
            return None;
        }
        let path = child(
            &dir,
            match tool {
                Tool::Builder => "stage0",
                Tool::Evaluator => "evaluator",
            },
        )?;
        Some(Self {
            path,
            key: key(root, tool, env)?,
            tool,
        })
    }

    pub(super) fn matches(&self, root: &Path, env: &ProvisionEnv) -> bool {
        key(root, self.tool, env) == Some(self.key)
    }

    // Atomic publication with a fixed scratch name under a try-lock.
    // A crash leaves at most one scratch file. Only the writer removes it.
    pub(super) fn publish(&self, root: &Path, env: &ProvisionEnv, binary: &Path) -> Option<()> {
        if key(root, self.tool, env)? != self.key {
            return None;
        }
        self.write(binary)
    }

    fn write(&self, binary: &Path) -> Option<()> {
        let _lock = PublicationLock::acquire(&self.path.with_extension("lock"))?;
        let tmp = self.path.with_extension("next");
        let _ = fs::remove_file(&tmp);
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .ok()?;
        let _guard = Unlink(&tmp);
        let mut source = File::open(binary).ok()?;
        let digest = reader_digest(&mut source).ok()?;
        source.rewind().ok()?;
        output.write_all(&self.key).ok()?;
        output.write_all(&digest).ok()?;
        std::io::copy(&mut source, &mut output).ok()?;
        drop(output);
        fs::rename(&tmp, &self.path).ok()
    }

    pub(super) fn restore(&self, base: &Path) -> Option<PathBuf> {
        let lineage = match self.tool {
            Tool::Builder => Some(super::builder_lineage_dir().ok()?),
            Tool::Evaluator => None,
        };
        self.restore_from(base, lineage.as_deref())
    }

    fn restore_from(&self, base: &Path, lineage: Option<&Path>) -> Option<PathBuf> {
        let mut input = OpenOptions::new()
            .read(true)
            .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
            .open(&self.path)
            .ok()?;
        let meta = input.metadata().ok()?;
        if !meta.is_file() || !private(&meta) || meta.len() > 256 << 20 {
            return None;
        }
        let mut key = [0; 32];
        input.read_exact(&mut key).ok()?;
        if key != self.key {
            return None;
        }
        let mut digest = [0; 32];
        input.read_exact(&mut digest).ok()?;
        let dest = match self.tool {
            Tool::Builder => {
                let dir = child(base, "bin")?;
                fs::create_dir_all(&dir).ok()?;
                child(&dir, "td-builder")?
            }
            Tool::Evaluator => child(&fs::canonicalize(base).ok()?, "shared-td-recipe-eval")?,
        };
        let tmp = dest.with_extension("next");
        let _ = fs::remove_file(&tmp);
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&tmp)
            .ok()?;
        let _guard = Unlink(&tmp);
        std::io::copy(&mut input.take(256 << 20), &mut out).ok()?;
        drop(out);
        if reader_digest(File::open(&tmp).ok()?).ok()? != digest
            || crate::elf::assert_static(&tmp).is_err()
        {
            return None;
        }
        fs::rename(&tmp, &dest).ok()?;
        if matches!(self.tool, Tool::Builder) {
            let recorded = crate::nar_hash_path(base).ok().is_some_and(|nar| {
                lineage.is_some_and(|dir| super::builder_lineage_recorded_in(dir, &nar) == Ok(true))
            });
            if !recorded {
                let _ = fs::remove_file(&dest);
                return None;
            }
        }
        Some(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_temp::TempDir;
    #[test]
    fn portable_inputs_bind_names_and_contents_and_reject_links() {
        let a = TempDir::new("portable-source").unwrap();
        let b = TempDir::new("portable-copy").unwrap();
        let digest = |root: &Path, name: &str| {
            let mut hash = Sha256::new();
            input(&mut hash, root, &root.join(name))?;
            Some(hash.finalize())
        };
        for root in [&a, &b] {
            fs::write(root.join("a"), "one").unwrap();
        }
        let original = digest(&a, "a").unwrap();
        assert_eq!(digest(&b, "a"), Some(original));
        fs::write(b.join("b"), "one").unwrap();
        assert_ne!(digest(&b, "b"), Some(original));
        fs::write(b.join("a"), "two").unwrap();
        assert_ne!(digest(&b, "a"), Some(original));
        std::os::unix::fs::symlink("a", b.join("c")).unwrap();
        assert_eq!(digest(&b, "c"), None);
    }

    fn checkout() -> TempDir {
        let root = super::super::tests::builder_fp_fixture("shared-slot");
        fs::create_dir_all(root.join("builder/src/gate_defs")).unwrap();
        for path in [".cargo/config.toml", "recipes/Cargo.toml"] {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        root
    }

    #[test]
    fn cold_compile_binds_checkout_baseline_and_toolchain() {
        let a = checkout();
        let b = checkout();
        let env = ProvisionEnv::from_env(&a);
        let d = TempDir::new("cold-inputs").unwrap();
        let files = ["cargo", "rustc", "cc"].map(|name| d.join(name));
        for file in &files {
            fs::write(file, "tool").unwrap();
        }
        let tools = files.each_ref().map(PathBuf::as_path);
        let digest =
            |root: &Path, path, tools, warm| ColdBuild::digest(root, &env, path, tools, &warm);
        let current = || digest(&a, "path", tools, [1; 32]);
        let initial = current().unwrap();
        assert_ne!(digest(&b, "path", tools, [1; 32]), Some(initial));
        assert_ne!(digest(&a, "other", tools, [1; 32]), Some(initial));
        assert_ne!(digest(&a, "path", tools, [2; 32]), Some(initial));
        let mut swapped = tools;
        swapped.swap(0, 1);
        assert_ne!(digest(&a, "path", swapped, [1; 32]), Some(initial));
        for file in tools {
            fs::write(file, "changed").unwrap();
            assert_ne!(current(), Some(initial));
            fs::write(file, "tool").unwrap();
        }
        assert_eq!(current(), Some(initial));
        let link = d.join("alias");
        let mut linked = tools;
        linked[0] = &link;
        std::os::unix::fs::symlink(tools[0], &link).unwrap();
        let first = digest(&a, "path", linked, [1; 32]).unwrap();
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(tools[1], &link).unwrap();
        assert_ne!(digest(&a, "path", linked, [1; 32]), Some(first));
        fs::write(a.join(".cargo/config.toml"), "changed").unwrap();
        assert_ne!(current(), Some(initial));
        fs::remove_file(&files[0]).unwrap();
        assert_eq!(current(), None);
    }

    #[test]
    fn finished_publication_releases_the_lock_even_with_an_inherited_descriptor() {
        let dir = TempDir::new("stage0-publish").unwrap();
        let path = dir.join("tool.lock");
        let writer = PublicationLock::acquire(&path).unwrap();
        let _inherited = writer.0.try_clone().unwrap();
        assert!(PublicationLock::acquire(&path).is_none());
        drop(writer);
        assert!(PublicationLock::acquire(&path).is_some());
    }

    #[test]
    fn cold_compile_requires_identical_bytes_and_drops_old_results_before_retry() {
        use std::os::unix::fs::PermissionsExt;
        let root = checkout();
        let cache = root.join(".td-build-cache");
        fs::DirBuilder::new().mode(0o700).create(&cache).unwrap();
        let env = ProvisionEnv::from_env(&root);
        let d = TempDir::new("cold-place").unwrap();
        let binary = d.join("builder");
        let bytes = crate::elf_synth::synth_static_elf(true);
        fs::write(&binary, &bytes).unwrap();
        let open = || ColdBuild::from_baseline(&root, &env, "path", [&binary; 3], &binary);
        let cold = open().unwrap();
        let scratch = d.join("placement");
        let registry = d.join("registry");
        let placed = scratch.join("bin/td-builder");
        fs::create_dir_all(placed.parent().unwrap()).unwrap();
        let record = |contents: &[u8]| {
            fs::write(&placed, contents).unwrap();
            fs::set_permissions(&placed, fs::Permissions::from_mode(0o700)).unwrap();
            let nar = crate::nar_hash_path(&scratch).unwrap();
            super::super::record_builder_lineage_in(&registry, &nar, "test", "test").unwrap();
            fs::remove_file(&placed).unwrap();
        };
        let mut other = bytes.clone();
        other.push(0);
        record(&other);
        let different = d.join("other");
        fs::write(&different, other).unwrap();
        cold.publish(&different);
        assert!(!cold.slot.path.exists());
        cold.slot.write(&different).unwrap();
        assert!(cold.slot.restore_from(&scratch, Some(&registry)).is_some());
        assert!(cold.restore(&scratch, &registry).is_none());
        assert!(!placed.exists());
        record(&bytes);
        for (resume, full) in [(false, false), (true, true)] {
            cold.publish(&binary);
            assert!(ColdBuild::prepare(&root, true, false).unwrap());
            assert_eq!(cold.restore(&scratch, &registry).unwrap(), placed);
            assert_eq!(fs::read(&placed).unwrap(), bytes);
            assert!(!ColdBuild::prepare(&root, resume, full).unwrap());
            assert!(!cold.slot.path.exists());
        }
        cold.publish(&binary);
        fs::write(root.join(".cargo/config.toml"), "changed").unwrap();
        assert!(cold.restore(&scratch, &registry).is_none());
        assert!(!placed.exists());
        ColdBuild::invalidate(&root).unwrap();
        cold.publish(&binary);
        assert!(!cold.slot.path.exists());
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(open().is_none());
    }

    #[test]
    fn shared_builder_needs_the_matching_inputs_and_prior_lineage() {
        let a = checkout();
        let b = checkout();
        let env = ProvisionEnv::from_env(&a);
        let d = TempDir::new("shared-place").unwrap();
        let slot = Slot {
            path: d.join("builder"),
            key: key(&a, Tool::Builder, &env).unwrap(),
            tool: Tool::Builder,
        };
        assert_eq!(key(&b, Tool::Builder, &env), Some(slot.key));
        let binary = d.join("binary");
        let bytes = crate::elf_synth::synth_static_elf(true);
        fs::write(&binary, &bytes).unwrap();
        slot.publish(&a, &env, &binary).unwrap();
        let scratch = d.join("placement");
        let registry = d.join("lineage");
        assert!(slot.restore_from(&scratch, Some(&registry)).is_none());
        let placed = scratch.join("bin/td-builder");
        assert!(!placed.exists());
        fs::copy(&binary, &placed).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&placed, fs::Permissions::from_mode(0o700)).unwrap();
        let nar = crate::nar_hash_path(&scratch).unwrap();
        super::super::record_builder_lineage_in(&registry, &nar, "test", "test").unwrap();
        let restored = slot.restore_from(&scratch, Some(&registry)).unwrap();
        assert_eq!(fs::read(restored).unwrap(), bytes);
        let lock = File::open(slot.path.with_extension("lock")).unwrap();
        lock.lock().unwrap();
        assert!(slot.publish(&a, &env, &binary).is_none());
        drop(lock);
        fs::write(b.join(".cargo/config.toml"), "changed").unwrap();
        assert!(!slot.matches(&b, &env));
        fs::write(b.join(".cargo/config.toml"), "").unwrap();
        let nested = b.join("builder/src/gate_defs/nested");
        fs::create_dir(&nested).unwrap();
        assert!(key(&b, Tool::Builder, &env).is_none());
        fs::remove_dir(nested).unwrap();
        fs::write(b.join("engine/src/lib.rs"), "changed").unwrap();
        assert_ne!(key(&b, Tool::Builder, &env), Some(slot.key));
        assert!(slot.publish(&b, &env, &binary).is_none());
    }

    #[test]
    fn evaluator_roster_ignores_ordinary_files_and_binds_real_crates() {
        let d = TempDir::new("shared-eval").unwrap();
        fs::create_dir_all(d.join("recipes/src/recipes")).unwrap();
        fs::create_dir_all(d.join("engine/src")).unwrap();
        for path in [
            ".cargo/config.toml",
            "builder/Cargo.toml",
            "recipes/build.rs",
            "recipes/Cargo.toml",
            "engine/Cargo.toml",
            "Cargo.toml",
            "Cargo.lock",
            "seed/seed-digests.txt",
            "seed/local-source-roster.txt",
            "tests/recipe-eval-tool.sh",
            "builder/src/stage0.rs",
        ] {
            let file = d.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        let env = ProvisionEnv::from_env(&d);
        let fingerprint = || key(&d, Tool::Evaluator, &env).unwrap();
        let before = fingerprint();
        fs::write(d.join("td-example"), "").unwrap();
        assert_eq!(fingerprint(), before);
        fs::create_dir(d.join("td-crate")).unwrap();
        fs::write(d.join("td-crate/Cargo.toml"), "").unwrap();
        assert_ne!(fingerprint(), before);
        let slot = Slot {
            path: d.join("evaluator"),
            key: fingerprint(),
            tool: Tool::Evaluator,
        };
        let binary = d.join("binary");
        let bytes = crate::elf_synth::synth_static_elf(true);
        fs::write(&binary, &bytes).unwrap();
        slot.publish(&d, &env, &binary).unwrap();
        assert_eq!(fs::read(slot.restore(&d).unwrap()).unwrap(), bytes);
    }

    #[test]
    fn forge_mode_restores_no_shared_check_tool() {
        crate::forge_manifest::in_both_modes(
            "stage0::shared::tests::forge_mode_restores_no_shared_check_tool",
            |forge| assert_eq!(shared_tools_allowed(), !forge),
        );
    }

    #[test]
    fn a_bad_slot_never_replaces_the_local_evaluator() {
        let d = TempDir::new("bad-slot").unwrap();
        let slot = Slot {
            path: d.join("slot"),
            key: [1; 32],
            tool: Tool::Evaluator,
        };
        let dest = d.join("shared-td-recipe-eval");
        fs::write(&dest, b"previous").unwrap();
        for header in [[2; 64], [1; 64]] {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&slot.path, header).unwrap();
            fs::set_permissions(&slot.path, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(slot.restore(&d).is_none());
            assert_eq!(fs::read(&dest).unwrap(), b"previous");
            assert!(!dest.with_extension("next").exists());
        }
        fs::remove_file(&slot.path).unwrap();
        std::os::unix::fs::symlink(&dest, &slot.path).unwrap();
        assert!(slot.restore(&d).is_none());
        assert_eq!(fs::read(&dest).unwrap(), b"previous");
    }
}
