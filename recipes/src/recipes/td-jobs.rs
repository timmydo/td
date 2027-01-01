use crate::types::Recipe;

pub fn recipe() -> Recipe {
    Recipe::rust("td-jobs", "0.1.0")
        .local_source("td-jobs")
        .local_source_trees(&[
            "td-alloc",
            "td-calendar",
            "td-civil",
            "td-civil-std",
            "td-fs",
            "td-std",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-jobs")
        .cargo_lock("td-jobs/Cargo.lock")
        .static_link()
        .bins(&["td-jobs"])
}
