//! The builder's ENGINE sources, for the memo key a recipe check is answered
//! from: the files a build can execute. `build.rs` takes a digest over them
//! at compile time, `td-builder recipe-fingerprint` prints it less the seed
//! tables (`SEED_TABLES`), and the evaluator keys a check's verdict memo and
//! plan memo on that rather than on the binary's bytes, so an edit to the
//! host-only tooling below re-keys nothing while an edit to anything a build
//! runs re-keys everything. `td-builder engine-fingerprint` is the whole. The
//! preflight verdict journal keys an uncoupled crate's plain Cargo legs on
//! it the same way (`CHECKS.md`, "Preflight verdict journal"), so the code
//! that spawns, judges and runs those legs is engine code too, and the
//! host-only code that records them is pinned by digest.
//!
//! A host-only file is one the binary reaches only through a verb no check
//! invokes (`HOST_ONLY_VERBS`: the check spine, the isolated crypto-crate
//! build, the host commands) or an argv0 applet only that build binds — and
//! never from an engine module: `main.rs` names each only in the arm that
//! dispatches its verb or applet, and no other engine file names one at all.
//! `affected.rs` pins both directions, over the shipped half of every file,
//! in `engine_sources_never_name_a_host_only_module`, and that no evaluator,
//! engine-crate or builder engine source spells a hyphenated verb or applet
//! in `no_recipe_or_engine_source_spells_a_host_only_verb`.
//! A helper both sides need lives on the engine side and the host imports it:
//! the repo root in `repo.rs`, the shared build area in `stage0.rs`, the lock
//! checksums in `cargo_lock.rs`, the CPU count in `check_memory.rs`, the host
//! cargo build in `host_bin.rs`, the unprovisioned signal in the engine
//! crate's `exit`.
//!
//! What the rule does not cover, on purpose: the host toolchain that
//! compiles the builder, outside the key as it is for the evaluator's
//! source fingerprint (the repo's cargo config is in; a toolchain pin is
//! not read); the `net/` sources `provision-net` builds td-net from, since
//! that tool fetches hash-pinned inputs and decides no verdict; and the
//! gate's invocation of a check (`gate_bodies.rs`), since the spec and
//! index it passes are in the key, the builder it points at reports this
//! digest, and its job budget changes speed alone. An `impl` on an engine
//! type from a host-only file, or a macro a host-only file exports, would
//! let an engine caller run host code without naming it; the test forbids
//! both.
//!
//! A different question from `affected::HOST_ONLY_ENGINE_SOURCES`, which
//! exempts a file from the FROM-SOURCE tier a change to it selects and keeps
//! `affected.rs` in that tier because it decides what runs. The memo key asks
//! only what a check's own run can execute, and a check never runs the
//! dispatcher. `ready.rs` is in both.
//!
//! Included by `build.rs` through `#[path]` and declared for the tests in
//! `main.rs`, so the list the fingerprint skips and the list the test pins
//! are one.

/// Paths under `builder/src`; a trailing `/` names a directory.
pub const HOST_ONLY: &[&str] = &[
    "allocation_guard.rs",
    "affected.rs",
    "affected/",
    "check_loop.rs",
    "crate_policy.rs",
    "crypto_api.rs",
    "crypto_build.rs",
    "crypto_isolated.rs",
    "crypto_musl.rs",
    "crypto_policy.rs",
    "crypto_portable.rs",
    "forge_manifest.rs",
    "gate_bodies.rs",
    "gate_defs/",
    "gate_timing.rs",
    "gates.rs",
    "host_run.rs",
    "install_apps.rs",
    "install_fonts.rs",
    "integration.rs",
    "main_integration.rs",
    "pr_news.rs",
    "ready.rs",
    "worktree_gc.rs",
    "verdict_journal.rs",
];

/// The engine sources that decide only when a build runs and with how many
/// jobs, by the memory it is granted. They name nothing host-only, as all
/// engine code, but no verdict rests on them, so the fingerprint skips them.
pub const SCHEDULES: &[&str] = &["check_memory.rs"];

/// What the engine sources, the builder's and the engine crate's, compile
/// in from outside those two trees, relative to the repo root. The
/// fingerprint holds each; `every_builder_embed_is_fingerprinted` holds
/// this list to the sources.
pub const INCLUDED: &[&str] = &[
    "recipes/src/debian-root.lock",
    "seed/local-source-roster.txt",
    "seed/seed-digests.txt",
    "td-alloc/src/lib.rs",
    "td-calendar/src/gregorian.rs",
    "td-encoding/src/invisible.rs",
    "td-inflate/src/gzip.rs",
];

/// Those of `INCLUDED` that are tables of seeds, of which a recipe check
/// asks for the rows of its own closure's alone. The evaluator compiles both
/// in as well and keys a check on those rows, so `td-builder
/// recipe-fingerprint` is the engine's without them.
pub const SEED_TABLES: &[&str] = &["seed/local-source-roster.txt", "seed/seed-digests.txt"];

/// The sources in this program that decide how a crate's Cargo step
/// is built, run and judged, and so what its verdict depends on in it
/// (`affected/step_keys.rs`): the Cargo driver, the test runner and
/// the sandbox it enters, the crypto, no_std and native drivers, the crate
/// rules the first two ask (`crate_policy.rs`) and the library cache. The
/// rest of `affected.rs`'s `CRATE_LEG_SOURCES` selects and schedules steps,
/// or refuses all of them.
pub const STEP_JUDGES: &[&str] = &[
    "builder/src/affected/crate_view.rs",
    "builder/src/affected/no_std.rs",
    "builder/src/crate_policy.rs",
    "builder/src/crypto_build.rs",
    "builder/src/crypto_isolated.rs",
    "builder/src/crypto_musl.rs",
    "builder/src/crypto_policy.rs",
    "builder/src/crypto_portable.rs",
    "builder/src/host_bin.rs",
    "builder/src/native_tests.rs",
    "builder/src/run_capped.rs",
    "builder/src/rustc_cache.rs",
    "builder/src/sandbox.rs",
    "builder/src/sys.rs",
    "builder/src/test_root.rs",
];

/// The verbs whose dispatch arms may name a host-only module: the ones no
/// check invokes. The test holds the dispatch to exactly this set in both
/// directions, so an engine verb routed into a host-only module — code a
/// build would then execute outside the key — is a failing test, and so is
/// a verb listed here that reaches none.
pub const HOST_ONLY_VERBS: &[&str] = &[
    "affected-checks",
    "check",
    "gate-body",
    "gate-crates",
    "gate-probe",
    "gate-run",
    "install-apps",
    "install-fonts",
    "main-integration",
    "no-std",
    "ready",
    "worktree-gc",
    "sync-main",
    "pr-news",
    "stage0-place-without-guix",
    // argv0 applets the isolated crypto build binds into its own sandbox.
    "td-crypto-decoy",
    "td-crypto-host-linker",
];

/// Whether `rel`, a `/`-separated path under `builder/src`, is host-only:
/// one of the files above, or anything under one of the directories.
pub fn is_host_only(rel: &str) -> bool {
    HOST_ONLY.iter().any(|entry| match entry.strip_suffix('/') {
        Some(dir) => rel
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/')),
        None => rel == *entry,
    })
}

/// Whether the fingerprint holds the file `rel` under `builder/src`.
pub fn is_fingerprinted(rel: &str) -> bool {
    !is_host_only(rel) && !SCHEDULES.contains(&rel)
}

/// Whether `rel` is one of the directories above, so a walk need not enter
/// it: the entry itself, not a file under it (`is_host_only` answers that).
pub fn is_host_only_dir(rel: &str) -> bool {
    HOST_ONLY
        .iter()
        .any(|entry| entry.strip_suffix('/') == Some(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_only_directory_is_the_entry_itself() {
        assert!(is_host_only_dir("gate_defs"));
        assert!(!is_host_only_dir("gate_defs/"));
        assert!(!is_host_only_dir("gate_defs/x"));
        assert!(!is_host_only_dir("gate_defsx"));
        assert!(
            !is_host_only_dir("affected.rs"),
            "a file is not a directory entry"
        );
    }

    #[test]
    fn the_fingerprint_holds_what_decides_a_verdict() {
        for rel in [
            "build.rs",
            "main.rs",
            "sandbox.rs",
            "check_host.rs",
            "sys.rs",
        ] {
            assert!(is_fingerprinted(rel), "{rel}");
        }
        assert!(!is_fingerprinted("check_memory.rs"));
        assert!(!is_host_only("check_memory.rs"));
        assert!(!is_fingerprinted("affected.rs"));
    }

    #[test]
    fn a_host_only_path_is_the_file_or_under_the_directory() {
        assert!(is_host_only("affected.rs"));
        assert!(is_host_only("ready.rs"));
        assert!(is_host_only("gate_defs/325-cargo-test.rs"));
        assert!(is_host_only("gate_defs/deep/x.rs"));
        assert!(
            !is_host_only("gate_defs"),
            "the directory entry itself is not a file"
        );
        assert!(!is_host_only("gate_defsx/a.rs"));
        assert!(!is_host_only("affected.rs.bak"));
        assert!(!is_host_only("main.rs"));
        assert!(!is_host_only("build.rs"));
        assert!(!is_host_only("check_host.rs"));
        assert!(!is_host_only("run_record.rs"));
        assert!(
            !is_host_only("gate_inputs.rs"),
            "the store-path helper is engine code"
        );
    }

    /// Every entry exists, so a rename cannot leave the list naming nothing
    /// and quietly fingerprint the renamed file.
    #[test]
    fn every_host_only_entry_exists() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        assert!(SEED_TABLES.iter().all(|table| INCLUDED.contains(table)));
        for entry in HOST_ONLY.iter().chain(SCHEDULES) {
            let path = src.join(entry.trim_end_matches('/'));
            match entry.strip_suffix('/') {
                Some(_) => assert!(path.is_dir(), "{entry} is not a directory"),
                None => assert!(path.is_file(), "{entry} is not a file"),
            }
        }
    }
}
