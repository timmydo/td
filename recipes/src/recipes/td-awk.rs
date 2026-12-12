use crate::types::Recipe;

pub fn recipe() -> Recipe {
    Recipe::rust("td-awk", "0.1.0")
        .local_source("td-awk")
        .local_source_trees(&["td-alloc", "td-regex", "td-std"])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-awk")
        .cargo_lock("td-awk/Cargo.lock")
        .static_link()
        .bins(&["td-awk"])
}
