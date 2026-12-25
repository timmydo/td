use crate::types::Recipe;

// The standalone server and its offline store tools share one binary.
pub fn recipe() -> Recipe {
    Recipe::rust("td-db-server", "0.1.0")
        .local_source("td-db-server")
        .local_source_trees(&[
            "td-alloc",
            "td-db",
            "td-db-client",
            "td-db-plan",
            "td-db-types",
            "td-fs",
            "td-primitives",
            "td-std",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-db-server")
        .cargo_lock("td-db-server/Cargo.lock")
        .static_link()
        .bins(&["td-db-server"])
}
