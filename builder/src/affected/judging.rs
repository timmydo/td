//! Also `build.rs`'s, whose fingerprint of what judges a step holds it.

/// What `STEP_JUDGES` call of the engine, and what that calls of it, in path
/// order: with them it runs and judges every crate step. `engine/src/lib.rs`
/// only declares modules. `the_engine_that_judges_a_step_is_every_step_s`
/// (`affected/reads.rs`) holds the list to the sources.
pub const JUDGING_ENGINE: &[&str] = &[
    "engine/Cargo.toml",
    "engine/src/bzip2.rs",
    "engine/src/crc32.rs",
    "engine/src/elf.rs",
    "engine/src/embed_scan.rs",
    "engine/src/exit.rs",
    "engine/src/flathub_app.rs",
    "engine/src/gzip_file.rs",
    "engine/src/ipc_namespace.rs",
    "engine/src/json.rs",
    "engine/src/nar.rs",
    "engine/src/sha256.rs",
    "engine/src/tar.rs",
    "engine/src/target_profile.rs",
    "engine/src/xz.rs",
    "td-alloc/src/lib.rs",
    "td-inflate/src/gzip.rs",
];
