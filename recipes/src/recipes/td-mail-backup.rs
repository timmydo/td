use crate::types::Recipe;

pub fn recipe() -> Recipe {
    Recipe::rust("td-mail-backup", "0.1.0")
        .local_source("td-mail-backup")
        .local_source_trees(&[
            "td-alloc",
            "td-calendar",
            "td-civil",
            "td-civil-std",
            "td-db",
            "td-db-types",
            "td-encoding",
            "td-fs",
            "td-primitives",
            "td-pty",
            "td-std",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-mail-backup")
        .cargo_lock("td-mail-backup/Cargo.lock")
        .static_link()
        .bins(&["td-mail-backup"])
}
