use crate::types::Recipe;

/// td-photo, the photo tool (td-photo/DESIGN.md), built as a TARGET recipe from
/// the checkout's own trees. The crate depends on the shared UI toolkit `td-ui`
/// by path, and the toolkit mounts the compositor's font reader, its pinned Unifont
/// face and its Wayland wire codec by relative `#[path]` and embeds the licence
/// notices under `td-compositor/assets`, so those trees are staged beside
/// td-photo and cargo compiles exactly what the crate names: the td-editor and
/// td-taskmgr shape. Its lock lists only itself, td-photo-core, td-alloc, td-av1, td-calendar, td-civil,
/// td-jpeg, td-std, td-ui, td-font, td-pixels, td-draw, td-keyboard, td-widgets, td-encoding, td-coverage and td-math (td-ui's) and
/// the dev-only td-fs and
/// td-test-compositor, each
/// staged too, so the closure is td's own and the vendor set is empty; the
/// binary is linked fully static, as every td-owned program in the system tree
/// is. The image copies the complete output, debug companion included, and
/// links `/bin/td-photo` to it; `td-photo-test` is its realized-output check.
pub fn recipe() -> Recipe {
    Recipe::rust("td-photo", "0.1.0")
        .local_source("td-photo")
        .local_source_trees(&[
            "td-photo-core",
            "td-av1",
            "td-calendar",
            "td-civil",
            "td-fs",
            "td-jpeg",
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
            "td-test-compositor",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-photo")
        .cargo_lock("td-photo/Cargo.lock")
        .static_link()
        .bins(&["td-photo"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_checkout_package_has_the_complete_toolkit_source_closure() {
        let r = recipe();
        assert_eq!(r.source_input.as_deref(), Some("td-photo-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-photo"));
        assert_eq!(
            r.local_source_trees,
            Some(vec![
                "td-photo-core".into(),
                "td-av1".into(),
                "td-calendar".into(),
                "td-civil".into(),
                "td-fs".into(),
                "td-jpeg".into(),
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
                "td-compositor".into(),
                "td-test-compositor".into()
            ])
        );
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-photo"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-photo/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins, Some(vec!["td-photo".into()]));
        assert!(crate::source_pins::by_key("td-photo-source").is_none());
    }
}
