use crate::types::Recipe;

/// td-pdf-view, td's PDF viewer (td-pdf/DESIGN.md §8.4) and the program the
/// `pdf` application packages. Built as the other toolkit consumers are: a
/// static Cargo build of its own tree with its path dependencies staged
/// beside it (td-pdf, which reads and interprets the document, and
/// td-pdf-paint, which paints its tiles), td-compositor for the font and
/// wire sources td-widgets and td-ui mount, engine for the SHA-256 td-widgets' vt_spec mounts,
/// td-busd for the portal intake it mounts, the
/// dev-only td-fs its tests' scratch comes from and td-test-compositor its
/// native case drives the compositor with, the `td-pdf-view-source` seed
/// pinned by the compiled local-source roster, and the crate's committed
/// lock naming itself and those crates.
pub fn recipe() -> Recipe {
    Recipe::rust("td-pdf-view", "0.1.0")
        .local_source("td-pdf-view")
        .local_source_trees(&[
            "td-alloc",
            "td-busd",
            "td-compositor",
            "td-coverage",
            "td-draw",
            "td-widgets",
            "td-keyboard",
            "td-encoding",
            "td-font",
            "td-fs",
            "td-inflate",
            "td-jpeg",
            "td-math",
            "td-pdf",
            "td-pdf-paint",
            "td-pixels",
            "td-std",
            "td-test-compositor",
            "td-ui",
            "engine",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-pdf-view")
        .cargo_lock("td-pdf-view/Cargo.lock")
        .static_link()
        .bins(&["td-pdf-view"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn td_pdf_view_is_a_static_toolkit_program_built_from_the_checkout() {
        let r = recipe();
        assert_eq!(r.name, "td-pdf-view");
        assert_eq!(r.source_input.as_deref(), Some("td-pdf-view-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-pdf-view"));
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-pdf-view"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-pdf-view/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins, Some(vec!["td-pdf-view".into()]));
        assert_eq!(r.features, None);
        assert_eq!(r.no_default_features, None);
        // No fetch pin: the bytes are the committed tree.
        assert!(crate::source_pins::by_key("td-pdf-view-source").is_none());
    }

    /// The lock the recipe names is the crate's own, and it closes over
    /// exactly the crate and its td siblings: a registry or git entry would
    /// be a dependency the gate refuses.
    #[test]
    fn td_pdf_view_lock_names_the_crate_and_its_td_siblings() {
        let lock = include_str!("../../../td-pdf-view/Cargo.lock");
        let names: Vec<&str> = lock
            .lines()
            .filter_map(|line| line.strip_prefix("name = \""))
            .filter_map(|rest| rest.strip_suffix('"'))
            .collect();
        assert_eq!(
            names,
            [
                "td-alloc",
                "td-coverage",
                "td-draw",
                "td-encoding",
                "td-font",
                "td-inflate",
                "td-jpeg",
                "td-keyboard",
                "td-math",
                "td-pdf",
                "td-pdf-paint",
                "td-pdf-view",
                "td-pixels",
                "td-std",
                "td-test-compositor",
                "td-ui",
                "td-widgets",
            ]
        );
        assert!(!lock.contains("source = "));
    }

    /// The staged trees are exactly what the build reads: the manifest's
    /// path dependencies, and every tree their files and td-pdf-view's name
    /// by a literal `#[path]` or `include` macro, transitively.
    #[test]
    fn the_staged_trees_are_the_closure_its_manifest_and_files_name() {
        let (mut trees, mounts) = crate::source_closure::cargo_trees_named(&["td-pdf-view"]);
        assert!(mounts > 0, "{mounts}");
        trees.remove("td-pdf-view");
        let staged: std::collections::BTreeSet<String> = recipe()
            .local_source_trees
            .unwrap_or_default()
            .into_iter()
            .collect();
        assert_eq!(trees, staged);
    }
}
