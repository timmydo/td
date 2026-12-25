use crate::types::Recipe;

/// td-x509-test's program (td-x509-limbo/src/main.rs). Nothing else runs it,
/// and no image holds it.
pub fn recipe() -> Recipe {
    Recipe::rust("td-x509-limbo", "0.1.0")
        .local_source("td-x509-limbo")
        .local_source_trees(&[
            "td-alloc",
            "td-calendar",
            "td-civil",
            "td-encoding",
            "td-json",
            "td-primitives",
            "td-std",
            "td-x509",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-x509-limbo")
        .cargo_lock("td-x509-limbo/Cargo.lock")
        .static_link()
        .bins(&["td-x509-limbo"])
}
