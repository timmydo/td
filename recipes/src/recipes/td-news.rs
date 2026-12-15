use crate::types::Recipe;

/// td-news, td's feed reader in a td-ui window and the program the `news`
/// application packages (applications/updates.md#td-mail-and-td-news). Built as td-taskmgr is: a
/// static Cargo build from the checkout's own `td-news/` tree with the
/// toolkit, whose editor core is the document view that reads an article,
/// td's other shared crates it names, and the compositor's shared font
/// and wire sources staged beside it, the `td-news-source` seed pinned by
/// the compiled seed-digest table, and the crate's committed lock naming
/// itself and those crates.
pub fn recipe() -> Recipe {
    Recipe::rust("td-news", "0.1.0")
        .local_source("td-news")
        .local_source_trees(&[
            "td-calendar",
            "td-civil",
            "td-civil-std",
            "td-fetch-client",
            "td-fs",
            "td-html",
            "td-json",
            "td-kv",
            "td-kv-format",
            "td-toml",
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
        .cargo_subdir("td-news")
        .cargo_lock("td-news/Cargo.lock")
        .static_link()
        .bins(&["td-news"])
}

#[cfg(test)]
mod tests {
    use super::recipe;

    #[test]
    fn td_news_is_a_static_toolkit_program_built_from_the_checkout() {
        let recipe = recipe();
        assert_eq!(recipe.name, "td-news");
        assert_eq!(recipe.source_input.as_deref(), Some("td-news-source"));
        assert_eq!(recipe.local_source.as_deref(), Some("td-news"));
        assert_eq!(
            recipe.local_source_trees,
            Some(vec![
                "td-calendar".into(),
                "td-civil".into(),
                "td-civil-std".into(),
                "td-fetch-client".into(),
                "td-fs".into(),
                "td-html".into(),
                "td-json".into(),
                "td-kv".into(),
                "td-kv-format".into(),
                "td-toml".into(),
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
            ])
        );
        assert_eq!(recipe.cargo_subdir.as_deref(), Some("td-news"));
        assert_eq!(recipe.cargo_lock.as_deref(), Some("td-news/Cargo.lock"));
        assert_eq!(recipe.static_link, Some(true));
        assert_eq!(recipe.bins, Some(vec!["td-news".into()]));
        // No fetch pin: the bytes are the committed tree.
        assert!(crate::source_pins::by_key("td-news-source").is_none());
    }

    /// The lock the recipe names is the crate's own, and it closes over
    /// exactly the crate and its td siblings: a registry or git entry would
    /// be a dependency the gate refuses, and a missing sibling a build that
    /// could not resolve what it names.
    #[test]
    fn td_news_lock_names_the_crate_and_its_td_siblings() {
        let lock = include_str!("../../../td-news/Cargo.lock");
        let names: Vec<&str> = lock
            .lines()
            .filter_map(|line| line.strip_prefix("name = \""))
            .filter_map(|rest| rest.strip_suffix('"'))
            .collect();
        assert_eq!(
            names,
            [
                "td-alloc",
                "td-calendar",
                "td-civil",
                "td-civil-std",
                "td-coverage",
                "td-draw",
                "td-encoding",
                "td-fetch-client",
                "td-font",
                "td-fs",
                "td-html",
                "td-json",
                "td-keyboard",
                "td-kv",
                "td-kv-format",
                "td-math",
                "td-news",
                "td-pixels",
                "td-std",
                "td-toml",
                "td-ui",
                "td-widgets",
            ]
        );
        assert!(!lock.contains("source = "));
        let manifest = include_str!("../../../td-news/Cargo.toml");
        for sibling in [
            "td-civil",
            "td-civil-std",
            "td-fetch-client",
            "td-fs",
            "td-html",
            "td-json",
            "td-kv",
            "td-toml",
            "td-ui",
        ] {
            assert!(manifest.contains(&format!("{sibling} = {{ path = \"../{sibling}\" }}")));
        }
        assert!(!manifest.contains("td-editor"));
    }
}
