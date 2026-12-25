use crate::types::Recipe;

/// The program of td-tls-test and td-tls-suite (td-tls-peers/src). Nothing else
/// runs it, and no image holds it.
pub fn recipe() -> Recipe {
    Recipe::rust("td-tls-peers", "0.1.0")
        .local_source("td-tls-peers")
        .local_source_trees(&[
            "td-alloc",
            "td-encoding",
            "td-primitives",
            "td-std",
            "td-tls",
            "td-x509",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-tls-peers")
        .cargo_lock("td-tls-peers/Cargo.lock")
        .static_link()
        .bins(&["td-tls-peers"])
}
