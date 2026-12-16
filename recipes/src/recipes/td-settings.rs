use crate::types::Recipe;

/// The desktop control panel. td-ui and td-widgets share assets with the compositor.
pub fn recipe() -> Recipe {
    Recipe::rust("td-settings", "0.1.0")
        .local_source("td-settings")
        .local_source_trees(&[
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
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-settings")
        .cargo_lock("td-settings/Cargo.lock")
        .static_link()
        .bins(&["td-settings"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_is_a_static_desktop_package_with_the_toolkit_sources() {
        let r = recipe();
        assert_eq!(r.source_input.as_deref(), Some("td-settings-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-settings"));
        assert_eq!(
            r.local_source_trees.unwrap(),
            [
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
                "td-compositor"
            ]
        );
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-settings"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-settings/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins.unwrap(), ["td-settings"]);
        assert!(crate::source_pins::by_key("td-settings-source").is_none());
    }
}
