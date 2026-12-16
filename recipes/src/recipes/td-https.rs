use crate::types::Recipe;

// Install only the gateway from td-mta's already admitted Rustls closure.
pub fn recipe() -> Recipe {
    Recipe::rust("td-https", "0.1.0")
        .local_source("td-mta")
        .local_source_trees(&[
            "td-alloc",
            "td-calendar",
            "td-civil",
            "td-crypto",
            "td-encoding",
            "td-fs",
            "td-header",
            "td-html",
            "td-json",
            "td-mime",
            "td-nfc",
            "td-postgres",
            "td-primitives",
            "td-std",
            "td-tls-provider",
            "td-unicode",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-mta")
        .cargo_lock("td-mta/Cargo.lock")
        .static_link()
        .bins(&["td-https"])
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_gateway_uses_the_mail_lock_without_shipping_mail() {
        let r = super::recipe();
        let names: Vec<_> = include_str!("../../../td-mta/Cargo.lock")
            .split("[[package]]")
            .skip(1)
            .filter(|block| !block.lines().any(|s| s.starts_with("source = ")))
            .map(|block| {
                block
                    .lines()
                    .find_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
                    .unwrap()
            })
            .filter(|name| *name != "td-mta")
            .collect();
        assert_eq!(r.local_source.as_deref(), Some("td-mta"));
        assert_eq!(r.local_source_trees.unwrap(), names);
        assert_eq!(r.cargo_lock.as_deref(), Some("td-mta/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins.unwrap(), ["td-https"]);
    }
}
