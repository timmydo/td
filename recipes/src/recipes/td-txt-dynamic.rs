use crate::types::Recipe;

/// Test-only glibc executable for the toolchain, devbox and reviewer probes.
/// The image's td-txt is built separately and stays static for early boot.
pub fn recipe() -> Recipe {
    Recipe::rust("td-txt-dynamic", "0.1.0")
        .local_source("td-txt")
        .local_source_trees(&["td-alloc", "td-regex", "td-std", "td-txt-model"])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-txt")
        .cargo_lock("td-txt/Cargo.lock")
        .bins(&["td-txt"])
}
