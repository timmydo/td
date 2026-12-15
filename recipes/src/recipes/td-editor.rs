use crate::types::Recipe;

/// td-editor, the Wayland text editor (applications/updates.md#the-mail-and-text-editor), built as
/// a TARGET recipe from the checkout's own trees. The crate depends on the shared UI toolkit
/// `td-ui` by path. Its dependency td-widgets mounts the compositor's font reader, pinned
/// Unifont face and Wayland wire codec. The toolkit embeds the licence notices under
/// `td-compositor/assets` by `include_str!`, so both sibling trees are staged beside td-editor and
/// cargo compiles exactly what the crate names: the td-taskmgr shape. Its lock lists only itself,
/// td-alloc, td-calendar, td-civil, td-editor-model, td-remote, td-ui (with its td-draw, td-keyboard, td-widgets, td-encoding, td-coverage, td-pixels, td-font, td-math and
/// td-std), td-fs (td-remote's, and the PATH lookup its tests use) and td-test-compositor, the
/// native harness its tests use (each staged too: cargo reads a dev-dependency to resolve the
/// lock), so the closure is std and the vendor set is empty; the binary is linked fully static, as
/// every td-owned program in the system tree is; td-mail and td-news compile the crate as a
/// library. The system image copies the complete output, debug companion included, and links
/// `/bin/td-editor` to it, as it does td-photo's; no application package carries it.
pub fn recipe() -> Recipe {
    Recipe::rust("td-editor", "0.1.0")
        .local_source("td-editor")
        .local_source_trees(&[
            "td-calendar",
            "td-civil",
            "td-editor-model",
            "td-remote",
            "td-alloc",
            "td-draw",
            "td-widgets",
            "td-keyboard",
            "td-encoding",
            "td-ui",
            "td-font",
            "td-coverage",
            "td-pixels",
            "td-math",
            "td-std",
            "td-compositor",
            "td-fs",
            "td-test-compositor",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-editor")
        .cargo_lock("td-editor/Cargo.lock")
        .static_link()
        .bins(&["td-editor"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn td_editor_is_built_from_the_checkout_with_its_siblings_staged() {
        let recipe = recipe();
        assert_eq!(recipe.source_input.as_deref(), Some("td-editor-source"));
        assert_eq!(recipe.local_source.as_deref(), Some("td-editor"));
        assert_eq!(
            recipe.local_source_trees,
            Some(vec![
                "td-calendar".to_string(),
                "td-civil".to_string(),
                "td-editor-model".to_string(),
                "td-remote".to_string(),
                "td-alloc".to_string(),
                "td-draw".to_string(),
                "td-widgets".to_string(),
                "td-keyboard".to_string(),
                "td-encoding".to_string(),
                "td-ui".to_string(),
                "td-font".to_string(),
                "td-coverage".to_string(),
                "td-pixels".to_string(),
                "td-math".to_string(),
                "td-std".to_string(),
                "td-compositor".to_string(),
                "td-fs".to_string(),
                "td-test-compositor".to_string()
            ])
        );
        assert_eq!(recipe.cargo_subdir.as_deref(), Some("td-editor"));
        assert_eq!(recipe.cargo_lock.as_deref(), Some("td-editor/Cargo.lock"));
        assert_eq!(recipe.bins, Some(vec!["td-editor".to_string()]));
        assert_eq!(recipe.static_link, Some(true));
        // No fetch pin: the bytes are the committed trees, pinned by the
        // compiled seed-digest table.
        assert!(crate::source_pins::by_key("td-editor-source").is_none());
    }

    /// The staged siblings are exactly the trees the crate reaches: td-civil,
    /// td-remote, td-ui, td-fs and td-test-compositor by the manifest's path
    /// dependencies, and td-compositor through td-ui's `#[path]` mounts and
    /// embedded notices.
    /// A crate that grew another reach, or td-ui a mount elsewhere, would
    /// build on the host from the whole checkout and fail only in the
    /// sandbox, so the reaches are pinned here against the sources
    /// themselves.
    #[test]
    fn the_staged_trees_are_the_ones_the_sources_reach() {
        // Every `path =` line in the manifest, whichever table it sits in:
        // cargo resolves dev- and build-dependencies for `cargo build` too,
        // so a sibling added there would also fail only in the sandbox.
        let manifest = include_str!("../../../td-editor/Cargo.toml");
        let declared: Vec<&str> = manifest
            .lines()
            .filter(|line| line.contains("path ="))
            .collect();
        assert_eq!(
            declared,
            [
                "td-alloc = { path = \"../td-alloc\" }",
                "td-civil = { path = \"../td-civil\" }",
                "td-editor-model = { path = \"../td-editor-model\" }",
                "td-remote = { path = \"../td-remote\" }",
                "td-ui = { path = \"../td-ui\" }",
                "td-fs = { path = \"../td-fs\" }",
                "td-test-compositor = { path = \"../td-test-compositor\" }"
            ]
        );
        let toolkit = include_str!("../../../td-ui/src/lib.rs");
        let mounts: Vec<&str> = toolkit
            .lines()
            .filter_map(|line| line.trim().strip_prefix("#[path = \"../../"))
            .filter_map(|rest| rest.split('/').next())
            .collect();
        assert!(!mounts.is_empty(), "td-ui mounts nothing by path");
        assert!(
            mounts.iter().all(|dir| *dir == "td-compositor"),
            "{mounts:?}"
        );
        let notices = include_str!("../../../td-ui/src/notices.rs");
        for asset in ["PROVENANCE", "unifont-COPYING", "unifont-OFL-1.1.txt"] {
            assert!(
                notices.contains(&format!(
                    "include_str!(\"../../td-compositor/assets/{asset}\")"
                )),
                "{asset} is not embedded from the staged compositor tree"
            );
        }
    }
}
