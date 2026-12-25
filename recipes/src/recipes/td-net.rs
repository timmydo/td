use crate::types::Recipe;

/// td-net, the control-plane network multicall, built as a TARGET recipe from
/// the checkout's own trees (applications/updates.md#td-mail-and-td-news): the first control-plane
/// program rebuilt on the target toolchain (TRUST.md, "Control plane"), and the
/// target's one network client (applications/packages.md#deliberately-not-built): among others the
/// `td-fetchd` applet the jailed applications reach over a socket, Git's HTTP(S)
/// helpers and `td-curl`. `net/` is the crate; `engine/` is its path
/// dependency. The engine also shares td-calendar date conversion and
/// td-fs helpers, td-inflate decodes gzip and zlib (its heap types through
/// td-std), td-primitives is its TLS and signature cryptography, and
/// td-tls-provider puts that behind rustls, td-h1 and td-h2 are its HTTP/1.1
/// and HTTP/2 codecs, td-fetch-protocol describes the local wire, and
/// td-url reads its URLs; all are staged beside it and the
/// crate's manifest names the main tree. The lock
/// is the crate's own committed one,
/// and the closure is the tier's reviewed vendored set; nothing else enters.
/// Static, as every td-owned program on the image, so the system tree's
/// `/bin/td-fetchd` link needs no loader.
pub fn recipe() -> Recipe {
    Recipe::rust("td-net", "0.1.0")
        .local_source("net")
        .local_source_trees(&[
            "engine",
            "td-alloc",
            "td-inflate",
            "td-std",
            "td-fs",
            "td-calendar",
            "td-primitives",
            "td-tls-provider",
            "td-fetch-protocol",
            "td-h1",
            "td-h2",
            "td-url",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("net")
        .cargo_lock("net/Cargo.lock")
        .static_link()
        .bins(&["td-net"])
}

#[cfg(test)]
mod tests {
    use super::recipe;

    #[test]
    fn td_net_is_built_from_the_checkout_with_its_siblings_staged() {
        let recipe = recipe();
        assert_eq!(recipe.source_input.as_deref(), Some("td-net-source"));
        assert_eq!(recipe.local_source.as_deref(), Some("net"));
        assert_eq!(
            recipe.local_source_trees,
            Some(vec![
                "engine".to_string(),
                "td-alloc".to_string(),
                "td-inflate".to_string(),
                "td-std".to_string(),
                "td-fs".to_string(),
                "td-calendar".to_string(),
                "td-primitives".to_string(),
                "td-tls-provider".to_string(),
                "td-fetch-protocol".to_string(),
                "td-h1".to_string(),
                "td-h2".to_string(),
                "td-url".to_string()
            ])
        );
        assert_eq!(recipe.cargo_subdir.as_deref(), Some("net"));
        assert_eq!(recipe.cargo_lock.as_deref(), Some("net/Cargo.lock"));
        assert_eq!(recipe.bins, Some(vec!["td-net".to_string()]));
        assert_eq!(recipe.static_link, Some(true));
        // No C at all: ring's lock entry is inert, and any object it or anything
        // else compiled would fail the build against this declaration.
        assert_eq!(recipe.c_objects, None);
        // No fetch pin: the bytes are the committed trees, pinned by the
        // compiled seed-digest table.
        assert!(crate::source_pins::by_key("td-net-source").is_none());
    }
}
