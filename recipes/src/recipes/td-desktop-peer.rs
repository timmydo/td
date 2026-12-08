use crate::types::Recipe;

/// A guest-side test driver. The system image does not install this recipe.
pub fn recipe() -> Recipe {
    Recipe::rust("td-desktop-peer", "0.1.0")
        .local_source("td-desktop-peer")
        .local_source_trees(&["td-alloc", "td-std", "td-fs"])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-desktop-peer")
        .cargo_lock("td-desktop-peer/Cargo.lock")
        .static_link()
        .bins(&["td-desktop-peer"])
}
