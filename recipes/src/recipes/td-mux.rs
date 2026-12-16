use crate::types::Recipe;

/// Native PTY owner and local attachment client. td-widgets' VT model
/// shares sources with the compositor. No graphical runtime is needed.
pub fn recipe() -> Recipe {
    Recipe::rust("td-mux", "0.1.0")
        .local_source("td-mux")
        .local_source_trees(&[
            "td-mux-core",
            "td-pty",
            "td-fs",
            "td-widgets",
            "td-compositor",
            "td-alloc",
            "td-coverage",
            "td-draw",
            "td-encoding",
            "td-font",
            "td-keyboard",
            "td-math",
            "td-pixels",
            "td-std",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-mux")
        .cargo_lock("td-mux/Cargo.lock")
        .static_link()
        .bins(&["td-mux"])
}
