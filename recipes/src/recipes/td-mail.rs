use crate::types::Recipe;

/// td-mail, td's JMAP mail client in a td-ui window and the program the
/// `mail` application packages (applications/updates.md#td-mail-and-td-news). Built as td-news
/// and td-taskmgr are: a static Cargo build from the checkout's own
/// `td-mail/` tree with the toolkit, whose editor core is the document
/// pane a message is read in, td-page, which makes, lays out and paints
/// a message's HTML as a page, and td-charset, td-css, td-dom, td-layout,
/// td-svg and td-url, which it does that with, td-picture and its
/// decoders for a message's own pictures (with engine and td-inflate,
/// whose sources td-png names), td's other shared crates it
/// names, and the compositor's shared font and wire sources staged beside
/// it, the `td-mail-source` seed pinned by the compiled seed-digest
/// table, and the crate's committed lock naming itself and those crates.
pub fn recipe() -> Recipe {
    Recipe::rust("td-mail", "0.1.0")
        .local_source("td-mail")
        .local_source_trees(&[
            "td-charset",
            "td-calendar",
            "td-civil",
            "td-civil-std",
            "td-css",
            "td-dom",
            "td-encoding",
            "td-fetch-client",
            "td-fs",
            "td-html",
            "td-json",
            "td-kv",
            "td-kv-format",
            "td-layout",
            "td-math",
            "td-page",
            "td-picture",
            "td-svg",
            "td-svg-paint",
            "td-av1",
            "td-avif",
            "td-gif",
            "td-jpeg",
            "td-png",
            "td-webp",
            "engine",
            "td-inflate",
            "td-regex",
            "td-toml",
            "td-std",
            "td-alloc",
            "td-draw",
            "td-widgets",
            "td-keyboard",
            "td-ui",
            "td-font",
            "td-coverage",
            "td-pixels",
            "td-unicode",
            "td-url",
            "td-compositor",
            "td-test-compositor",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-mail")
        .cargo_lock("td-mail/Cargo.lock")
        .static_link()
        .bins(&["td-mail"])
}

#[cfg(test)]
mod tests {
    use super::recipe;

    #[test]
    fn td_mail_is_a_static_toolkit_program_built_from_the_checkout() {
        let recipe = recipe();
        assert_eq!(recipe.name, "td-mail");
        assert_eq!(recipe.source_input.as_deref(), Some("td-mail-source"));
        assert_eq!(recipe.local_source.as_deref(), Some("td-mail"));
        assert_eq!(
            recipe.local_source_trees,
            Some(vec![
                "td-charset".into(),
                "td-calendar".into(),
                "td-civil".into(),
                "td-civil-std".into(),
                "td-css".into(),
                "td-dom".into(),
                "td-encoding".into(),
                "td-fetch-client".into(),
                "td-fs".into(),
                "td-html".into(),
                "td-json".into(),
                "td-kv".into(),
                "td-kv-format".into(),
                "td-layout".into(),
                "td-math".into(),
                "td-page".into(),
                "td-picture".into(),
                "td-svg".into(),
                "td-svg-paint".into(),
                "td-av1".into(),
                "td-avif".into(),
                "td-gif".into(),
                "td-jpeg".into(),
                "td-png".into(),
                "td-webp".into(),
                "engine".into(),
                "td-inflate".into(),
                "td-regex".into(),
                "td-toml".into(),
                "td-std".into(),
                "td-alloc".into(),
                "td-draw".into(),
                "td-widgets".into(),
                "td-keyboard".into(),
                "td-ui".into(),
                "td-font".into(),
                "td-coverage".into(),
                "td-pixels".into(),
                "td-unicode".into(),
                "td-url".into(),
                "td-compositor".into(),
                "td-test-compositor".into(),
            ])
        );
        assert_eq!(recipe.cargo_subdir.as_deref(), Some("td-mail"));
        assert_eq!(recipe.cargo_lock.as_deref(), Some("td-mail/Cargo.lock"));
        assert_eq!(recipe.static_link, Some(true));
        assert_eq!(recipe.bins, Some(vec!["td-mail".into()]));
        // No fetch pin: the bytes are the committed tree.
        assert!(crate::source_pins::by_key("td-mail-source").is_none());
    }

    /// The lock the recipe names is the crate's own, and it closes over
    /// exactly the crate and its td siblings: a registry or git entry would
    /// be a dependency the gate refuses, and a missing sibling a build that
    /// could not resolve what it names.
    #[test]
    fn td_mail_lock_names_the_crate_and_its_td_siblings() {
        let lock = include_str!("../../../td-mail/Cargo.lock");
        let names: Vec<&str> = lock
            .lines()
            .filter_map(|line| line.strip_prefix("name = \""))
            .filter_map(|rest| rest.strip_suffix('"'))
            .collect();
        assert_eq!(
            names,
            [
                "td-alloc",
                "td-av1",
                "td-avif",
                "td-calendar",
                "td-charset",
                "td-civil",
                "td-civil-std",
                "td-coverage",
                "td-css",
                "td-dom",
                "td-draw",
                "td-encoding",
                "td-fetch-client",
                "td-font",
                "td-fs",
                "td-gif",
                "td-html",
                "td-jpeg",
                "td-json",
                "td-keyboard",
                "td-kv",
                "td-kv-format",
                "td-layout",
                "td-mail",
                "td-math",
                "td-page",
                "td-picture",
                "td-pixels",
                "td-png",
                "td-regex",
                "td-std",
                "td-svg",
                "td-svg-paint",
                "td-test-compositor",
                "td-toml",
                "td-ui",
                "td-unicode",
                "td-url",
                "td-webp",
                "td-widgets",
            ]
        );
        assert!(!lock.contains("source = "));
        let manifest = include_str!("../../../td-mail/Cargo.toml");
        for sibling in [
            "td-civil",
            "td-civil-std",
            "td-encoding",
            "td-fetch-client",
            "td-fs",
            "td-html",
            "td-json",
            "td-kv",
            "td-page",
            "td-picture",
            "td-png",
            "td-regex",
            "td-test-compositor",
            "td-toml",
            "td-ui",
            "td-url",
        ] {
            assert!(manifest.contains(&format!("{sibling} = {{ path = \"../{sibling}\" }}")));
        }
        assert!(!manifest.contains("td-editor"));
    }

    /// The request-body ceiling the client applies before an upload is
    /// the service's own: a change to one line without the other would
    /// have td-mail refuse an attachment the service takes, or upload
    /// one it refuses.
    #[test]
    fn the_client_request_body_ceiling_is_the_service_bound() {
        let bound = |text: &str, prefix: &str| {
            text.lines()
                .find_map(|line| line.trim_start().strip_prefix(prefix))
                .map(|rest| rest.trim_end_matches(';').trim().to_string())
        };
        let client = bound(
            include_str!("../../../td-fetch-client/src/lib.rs"),
            "pub const MAX_REQUEST_BODY: u64 =",
        );
        let service = bound(
            include_str!("../../../net/src/fetchd.rs"),
            "const MAX_REQUEST_BODY: u64 =",
        );
        assert_eq!(client.as_deref(), Some("32 * 1024 * 1024"));
        assert_eq!(client, service);
    }

    /// Likewise the streamed frame's bound: a client holding a smaller one
    /// would refuse the service's full frames as the protocol misread.
    #[test]
    fn the_client_frame_bound_is_the_service_bound() {
        let bound = |text: &str| {
            text.lines()
                .find_map(|line| {
                    line.trim_start()
                        .trim_start_matches("pub ")
                        .strip_prefix("const MAX_CHUNK: usize =")
                })
                .map(|rest| rest.trim_end_matches(';').trim().to_string())
        };
        let client = bound(include_str!("../../../td-fetch-client/src/reply.rs"));
        let service = bound(include_str!("../../../net/src/fetchd.rs"));
        assert_eq!(client.as_deref(), Some("64 * 1024"));
        assert_eq!(client, service);
    }

    /// And the longest `deadline` a client asks for, the service's own
    /// whole-exchange budget, past which it refuses the line.
    #[test]
    fn the_client_deadline_ceiling_is_the_service_budget() {
        let bound = |text: &str, prefix: &str| {
            text.lines()
                .find_map(|line| line.trim_start().strip_prefix(prefix))
                .map(|rest| rest.trim_end_matches(';').trim().to_string())
        };
        let client = bound(
            include_str!("../../../td-fetch-client/src/protocol.rs"),
            "pub const MAX_DEADLINE_MS: u128 =",
        );
        let service = bound(
            include_str!("../../../net/src/fetchd.rs"),
            "const ORIGIN_TIMEOUT: Duration =",
        );
        assert_eq!(client.as_deref(), Some("300_000"));
        assert_eq!(service.as_deref(), Some("Duration::from_secs(300)"));
    }
}
