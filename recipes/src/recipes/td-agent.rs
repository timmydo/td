use crate::types::Recipe;

/// td-agent, the coding agent's window (td-agent/DESIGN.md), built for the
/// image as the other toolkit consumers are: a static Cargo build of its own
/// tree with its path dependencies staged beside it, including the editor
/// file publisher used by its workspace tools. It stages td-compositor for the
/// font and wire sources td-widgets mounts, engine for the SHA-256 td-agent
/// mounts and td-png's checksums, td-inflate for its decoder and DEFLATE
/// encoder, and td-test-compositor, the native harness its tests use, which
/// cargo reads to resolve the lock. No feature is enabled: `test-key-root`,
/// which moves the key walk's top for the native fixtures, never ships. It
/// runs as td's account outside application confinement, as td-review does,
/// and launches the image's `/bin/td-jail --workspace` for its tools.
pub fn recipe() -> Recipe {
    Recipe::rust("td-agent", "0.1.0")
        .local_source("td-agent")
        .local_source_trees(&[
            "td-agent-prompt",
            "td-calendar",
            "td-civil",
            "td-civil-std",
            "td-editor",
            "td-editor-model",
            "td-encoding",
            "td-fetch-client",
            "td-fs",
            "td-html",
            "td-jpeg",
            "td-json",
            "td-markdown",
            "td-std",
            "td-png",
            "td-pty",
            "td-pulse",
            "td-pulse-protocol",
            "td-remote",
            "td-sandbox",
            "td-toml",
            "td-alloc",
            "td-alloc-std",
            "td-draw",
            "td-widgets",
            "td-keyboard",
            "td-ui",
            "td-font",
            "td-coverage",
            "td-pixels",
            "td-math",
            "td-url",
            "td-compositor",
            "engine",
            "td-inflate",
            "td-test-compositor",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-agent")
        .cargo_lock("td-agent/Cargo.lock")
        .static_link()
        .bins(&["td-agent"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_package_has_its_path_closure_and_no_feature() {
        let r = recipe();
        assert_eq!(r.source_input.as_deref(), Some("td-agent-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-agent"));
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-agent"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-agent/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins, Some(vec!["td-agent".into()]));
        assert_eq!(r.features, None);
        assert_eq!(r.no_default_features, None);
        assert!(crate::source_pins::by_key("td-agent-source").is_none());
    }
}
