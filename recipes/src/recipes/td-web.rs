use crate::types::Recipe;

/// td-web, td's own document browser (td-web/DESIGN.md) and the program the
/// `web` application packages. Built as the other toolkit consumers are: a
/// static Cargo build of its own tree with its path dependencies staged
/// beside it (td-gpu-linux and td-gpu for client text rendering,
/// td-page, which makes, lays out and paints its pages, and
/// td-css, td-dom, td-layout and td-svg, which it does that with;
/// td-picture, the picture path it decodes through, and td-js-web
/// with td-js and td-h1 for script, td-web-content for process
/// confinement, td-primitives and
/// td-encoding for inline source hashes), td-fido for website keys, td-compositor for
/// the font and wire sources td-widgets mounts, engine for td-png's
/// checksums, td-inflate for its decoder and DEFLATE
/// encoder, td-woff for a page's own fonts' containers, td-civil for
/// cookies' expiry dates, td-kv for its profile, td-adblock for the
/// filter lists it blocks requests by, td-fs for bounded socket connects
/// and test scratch, and td-test-compositor its native cases
/// drive the compositor with, the
/// `td-web-source` seed pinned by the compiled local-source roster, and the
/// crate's committed lock naming itself and those crates.
pub fn recipe() -> Recipe {
    Recipe::rust("td-web", "0.1.0")
        .local_source("td-web")
        .local_source_trees(&[
            "td-adblock",
            "td-av1",
            "td-avif",
            "td-busd",
            "td-charset",
            "td-calendar",
            "td-civil",
            "td-css",
            "td-dom",
            "td-ecma-regex",
            "td-fetch-client",
            "td-fs",
            "td-gif",
            "td-gpu",
            "td-gpu-linux",
            "td-h1",
            "td-html",
            "td-jpeg",
            "td-js",
            "td-js-web",
            "td-kv",
            "td-kv-format",
            "td-layout",
            "td-math",
            "td-nfc",
            "td-page",
            "td-picture",
            "td-png",
            "td-primitives",
            "td-std",
            "td-svg",
            "td-svg-paint",
            "td-alloc",
            "td-draw",
            "td-widgets",
            "td-keyboard",
            "td-encoding",
            "td-fido",
            "td-ui",
            "td-font",
            "td-coverage",
            "td-pixels",
            "td-unicode",
            "td-url",
            "td-web-content",
            "td-webp",
            "td-compositor",
            "engine",
            "td-inflate",
            "td-woff",
            "td-test-compositor",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-web")
        .cargo_lock("td-web/Cargo.lock")
        .static_link()
        .bins(&["td-web"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn td_web_is_a_static_toolkit_program_built_from_the_checkout() {
        let r = recipe();
        assert_eq!(r.name, "td-web");
        assert_eq!(r.source_input.as_deref(), Some("td-web-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-web"));
        assert_eq!(
            r.local_source_trees,
            Some(vec![
                "td-adblock".into(),
                "td-av1".into(),
                "td-avif".into(),
                "td-busd".into(),
                "td-charset".into(),
                "td-calendar".into(),
                "td-civil".into(),
                "td-css".into(),
                "td-dom".into(),
                "td-ecma-regex".into(),
                "td-fetch-client".into(),
                "td-fs".into(),
                "td-gif".into(),
                "td-gpu".into(),
                "td-gpu-linux".into(),
                "td-h1".into(),
                "td-html".into(),
                "td-jpeg".into(),
                "td-js".into(),
                "td-js-web".into(),
                "td-kv".into(),
                "td-kv-format".into(),
                "td-layout".into(),
                "td-math".into(),
                "td-nfc".into(),
                "td-page".into(),
                "td-picture".into(),
                "td-png".into(),
                "td-primitives".into(),
                "td-std".into(),
                "td-svg".into(),
                "td-svg-paint".into(),
                "td-alloc".into(),
                "td-draw".into(),
                "td-widgets".into(),
                "td-keyboard".into(),
                "td-encoding".into(),
                "td-fido".into(),
                "td-ui".into(),
                "td-font".into(),
                "td-coverage".into(),
                "td-pixels".into(),
                "td-unicode".into(),
                "td-url".into(),
                "td-web-content".into(),
                "td-webp".into(),
                "td-compositor".into(),
                "engine".into(),
                "td-inflate".into(),
                "td-woff".into(),
                "td-test-compositor".into(),
            ])
        );
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-web"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-web/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins, Some(vec!["td-web".into()]));
        assert_eq!(r.features, None);
        assert_eq!(r.no_default_features, None);
        // No fetch pin: the bytes are the committed tree.
        assert!(crate::source_pins::by_key("td-web-source").is_none());
    }

    /// The lock the recipe names is the crate's own, and it closes over
    /// exactly the crate and its td siblings: a registry or git entry would
    /// be a dependency the gate refuses.
    #[test]
    fn td_web_lock_names_the_crate_and_its_td_siblings() {
        let lock = include_str!("../../../td-web/Cargo.lock");
        let names: Vec<&str> = lock
            .lines()
            .filter_map(|line| line.strip_prefix("name = \""))
            .filter_map(|rest| rest.strip_suffix('"'))
            .collect();
        assert_eq!(
            names,
            [
                "td-adblock",
                "td-alloc",
                "td-av1",
                "td-avif",
                "td-calendar",
                "td-charset",
                "td-civil",
                "td-coverage",
                "td-css",
                "td-dom",
                "td-draw",
                "td-ecma-regex",
                "td-encoding",
                "td-fetch-client",
                "td-fido",
                "td-font",
                "td-fs",
                "td-gif",
                "td-gpu",
                "td-gpu-linux",
                "td-h1",
                "td-html",
                "td-inflate",
                "td-jpeg",
                "td-js",
                "td-js-web",
                "td-keyboard",
                "td-kv",
                "td-kv-format",
                "td-layout",
                "td-math",
                "td-nfc",
                "td-page",
                "td-picture",
                "td-pixels",
                "td-png",
                "td-primitives",
                "td-std",
                "td-svg",
                "td-svg-paint",
                "td-test-compositor",
                "td-ui",
                "td-unicode",
                "td-url",
                "td-web",
                "td-web-content",
                "td-webp",
                "td-widgets",
                "td-woff",
            ]
        );
        assert!(!lock.contains("source = "));
    }

    /// The staged trees are exactly what the build reads: the manifest's
    /// path dependencies, and every tree their files and td-web's name by a
    /// literal `#[path]` or `include` macro, transitively.
    #[test]
    fn the_staged_trees_are_the_closure_its_manifest_and_files_name() {
        let (mut trees, mounts) = crate::source_closure::cargo_trees_named(&["td-web"]);
        assert!(mounts > 0, "{mounts}");
        trees.remove("td-web");
        let staged: std::collections::BTreeSet<String> = recipe()
            .local_source_trees
            .unwrap_or_default()
            .into_iter()
            .collect();
        assert_eq!(trees, staged);
    }
}
