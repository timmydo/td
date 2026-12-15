use crate::types::Recipe;

/// Build the native installer front end with the target Rust toolchain. The
/// pure installer plan, the disk protector, whose recovery-key codec checks
/// the completion page's key, the reservation helpers and the toolkit are Cargo siblings. The
/// toolkit's font, notices and Wayland codec reach the compositor tree by
/// relative source paths. The protector's own dependencies, the TPM client,
/// td-luks and td-json, are in its lock with their td-fido. td-luks mounts
/// td-encoding by relative path, and the TPM client and td-fido include the
/// engine's SHA-256 by relative path, as the protector does with td-fido's
/// HMAC-SHA256, so those trees are staged too, with td-fat, the installer's
/// own ESP writer.
/// The system image carries it, and a live boot's session starts it
/// (td-install/INSTALLER.md "Live startup").
pub fn recipe() -> Recipe {
    Recipe::rust("td-setup", "0.1.0")
        .local_source("td-setup")
        .local_source_trees(&[
            "td-setup-model",
            "td-install",
            "td-install-plan",
            "td-fs",
            "td-alloc",
            "td-draw",
            "td-widgets",
            "td-keyboard",
            "td-ui",
            "td-font",
            "td-coverage",
            "td-pixels",
            "td-math",
            "td-compositor",
            "td-protector",
            "td-luks",
            "td-encoding",
            "td-tpm",
            "td-fido",
            "td-json",
            "td-std",
            "td-fat",
            "td-fat-format",
            "engine",
            "td-test-compositor",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-setup")
        .cargo_lock("td-setup/Cargo.lock")
        .static_link()
        .bins(&["td-setup"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_closure_matches_the_installer_and_toolkit() {
        let recipe = recipe();
        assert_eq!(recipe.source_input.as_deref(), Some("td-setup-source"));
        assert_eq!(recipe.local_source.as_deref(), Some("td-setup"));
        assert_eq!(
            recipe.local_source_trees,
            Some(vec![
                "td-setup-model".into(),
                "td-install".into(),
                "td-install-plan".into(),
                "td-fs".into(),
                "td-alloc".into(),
                "td-draw".into(),
                "td-widgets".into(),
                "td-keyboard".into(),
                "td-ui".into(),
                "td-font".into(),
                "td-coverage".into(),
                "td-pixels".into(),
                "td-math".into(),
                "td-compositor".into(),
                "td-protector".into(),
                "td-luks".into(),
                "td-encoding".into(),
                "td-tpm".into(),
                "td-fido".into(),
                "td-json".into(),
                "td-std".into(),
                "td-fat".into(),
                "td-fat-format".into(),
                "engine".into(),
                "td-test-compositor".into(),
            ])
        );
        assert_eq!(recipe.cargo_subdir.as_deref(), Some("td-setup"));
        assert_eq!(recipe.cargo_lock.as_deref(), Some("td-setup/Cargo.lock"));
        assert_eq!(recipe.bins, Some(vec!["td-setup".into()]));
        assert_eq!(recipe.static_link, Some(true));
        assert!(crate::source_pins::by_key("td-setup-source").is_none());

        let manifest = include_str!("../../../td-setup/Cargo.toml");
        let siblings: Vec<_> = manifest
            .lines()
            .filter(|line| line.contains("path ="))
            .collect();
        assert_eq!(
            siblings,
            [
                "td-alloc = { path = \"../td-alloc\" }",
                "td-install = { path = \"../td-install\" }",
                "td-protector = { path = \"../td-protector\" }",
                "td-setup-model = { path = \"../td-setup-model\" }",
                "td-ui = { path = \"../td-ui\" }",
                "td-test-compositor = { path = \"../td-test-compositor\" }",
            ]
        );
        let toolkit = include_str!("../../../td-ui/src/lib.rs");
        let mounts: Vec<_> = toolkit
            .lines()
            .filter_map(|line| line.trim().strip_prefix("#[path = \"../../"))
            .filter_map(|line| line.split('/').next())
            .collect();
        assert!(!mounts.is_empty());
        assert!(mounts.iter().all(|tree| *tree == "td-compositor"));
    }
}
