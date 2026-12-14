use crate::types::Recipe;

/// td-dua, the disk usage analyzer (td-dua/DESIGN.md), built as a TARGET
/// recipe from the checkout's own trees. Its closure is td-photo's with
/// td-json and td-std added: the crate depends on td-alloc, td-civil, td-json (the
/// report's writer, over td-std's heap types) and the shared UI toolkit
/// `td-ui` by path, and td-widgets mounts the compositor's font reader, its
/// pinned Unifont face and its Wayland wire codec by relative `#[path]`. The toolkit
/// embeds the licence notices under `td-compositor/assets`, so those trees
/// are staged beside td-dua, with td-font, td-pixels, td-draw, td-keyboard, td-widgets, td-encoding, td-coverage and td-math, td-ui's reader, rasterizer and
/// arithmetic. Its lock lists
/// only itself, td-alloc, td-draw, td-keyboard, td-widgets, td-encoding, td-coverage, td-pixels, td-font, td-math,
/// td-civil, td-json, td-std and td-ui, so the closure
/// is std and the vendor set is empty; the binary is linked fully
/// static. The image copies the complete output, debug companion included,
/// and links `/bin/td-dua` to it; `td-dua-test` is its realized-output
/// check.
pub fn recipe() -> Recipe {
    Recipe::rust("td-dua", "0.1.0")
        .local_source("td-dua")
        .local_source_trees(&[
            "td-calendar",
            "td-civil",
            "td-json",
            "td-std",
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
            "td-compositor",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-dua")
        .cargo_lock("td-dua/Cargo.lock")
        .static_link()
        .bins(&["td-dua"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_checkout_package_has_the_complete_toolkit_source_closure() {
        let r = recipe();
        assert_eq!(r.source_input.as_deref(), Some("td-dua-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-dua"));
        assert_eq!(
            r.local_source_trees,
            Some(vec![
                "td-calendar".into(),
                "td-civil".into(),
                "td-json".into(),
                "td-std".into(),
                "td-alloc".into(),
                "td-draw".into(),
                "td-widgets".into(),
                "td-keyboard".into(),
                "td-encoding".into(),
                "td-ui".into(),
                "td-font".into(),
                "td-coverage".into(),
                "td-pixels".into(),
                "td-math".into(),
                "td-compositor".into()
            ])
        );
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-dua"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-dua/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins, Some(vec!["td-dua".into()]));
        assert!(crate::source_pins::by_key("td-dua-source").is_none());
    }
}
