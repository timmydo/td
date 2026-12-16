use crate::types::Recipe;

// Cargo resolves td-db-server for the locked tests. Both pack readers
// share the engine CRC source.
pub fn recipe() -> Recipe {
    Recipe::rust("td-forge", "0.1.0")
        .local_source("td-forge")
        .local_source_trees(&[
            "engine",
            "td-alloc",
            "td-db",
            "td-db-client",
            "td-db-plan",
            "td-db-server",
            "td-db-types",
            "td-encoding",
            "td-fs",
            "td-git",
            "td-inflate",
            "td-primitives",
            "td-std",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-forge")
        .cargo_lock("td-forge/Cargo.lock")
        .static_link()
        .bins(&["td-forge"])
}
