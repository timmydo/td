use crate::types::Recipe;

/// td-review, the integrator's branch review and landing window, built for
/// the image as the other toolkit consumers are: a static Cargo build of its
/// own tree with td-ui and td-compositor, whose font and wire sources
/// td-widgets and td-ui mount, staged beside it. It runs the image's `/bin/git`.
pub fn recipe() -> Recipe {
    Recipe::rust("td-review", "0.1.0")
        .local_source("td-review")
        .local_source_trees(&[
            "td-fs",
            "td-alloc",
            "td-alloc-std",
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
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-review")
        .cargo_lock("td-review/Cargo.lock")
        .static_link()
        .bins(&["td-review"])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn static_checkout_package_has_the_complete_toolkit_source_closure() {
        let r = recipe();
        assert_eq!(r.source_input.as_deref(), Some("td-review-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-review"));
        assert_eq!(
            r.local_source_trees,
            Some(vec![
                "td-fs".into(),
                "td-alloc".into(),
                "td-alloc-std".into(),
                "td-draw".into(),
                "td-widgets".into(),
                "td-keyboard".into(),
                "td-encoding".into(),
                "td-ui".into(),
                "td-font".into(),
                "td-coverage".into(),
                "td-pixels".into(),
                "td-math".into(),
                "td-std".into(),
                "td-compositor".into()
            ])
        );
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-review"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-review/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins, Some(vec!["td-review".into()]));
        assert!(crate::source_pins::by_key("td-review-source").is_none());
    }
}
