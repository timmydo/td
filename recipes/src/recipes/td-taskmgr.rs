use crate::types::Recipe;

pub fn recipe() -> Recipe {
    Recipe::rust("td-taskmgr", "0.1.0")
        .local_source("td-taskmgr")
        .local_source_trees(&[
            "td-alloc",
            "td-taskmgr-model",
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
        .cargo_subdir("td-taskmgr")
        .cargo_lock("td-taskmgr/Cargo.lock")
        .static_link()
        .bins(&["td-taskmgr"])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn static_checkout_package_has_the_complete_toolkit_source_closure() {
        let r = recipe();
        assert_eq!(r.source_input.as_deref(), Some("td-taskmgr-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-taskmgr"));
        assert_eq!(
            r.local_source_trees,
            Some(vec![
                "td-alloc".into(),
                "td-taskmgr-model".into(),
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
                "td-compositor".into(),
                "td-fs".into(),
                "td-test-compositor".into()
            ])
        );
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-taskmgr"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-taskmgr/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins, Some(vec!["td-taskmgr".into()]));
        assert!(crate::source_pins::by_key("td-taskmgr-source").is_none());
    }
}
