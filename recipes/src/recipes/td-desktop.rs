use crate::types::Recipe;

/// The viewer and the fixed SSH session helper are entry points in one
/// static binary. td-widgets supplies the shared wire and font sources.
pub fn recipe() -> Recipe {
    Recipe::rust("td-desktop", "0.1.0")
        .local_source("td-desktop")
        .local_source_trees(&[
            "td-alloc",
            "td-desktop-protocol",
            "td-fs",
            "td-remote",
            "td-draw",
            "td-vt",
            "td-widgets",
            "td-keyboard",
            "td-encoding",
            "td-ui",
            "td-font",
            "td-coverage",
            "td-pixels",
            "td-math",
            "td-std",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-desktop")
        .cargo_lock("td-desktop/Cargo.lock")
        .static_link()
        .bins(&["td-desktop"])
}
